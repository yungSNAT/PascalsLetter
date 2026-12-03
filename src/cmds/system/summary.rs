//! Runs a command and produces a heuristic summary of its output.

use crate::core::guard::never_worse;
use crate::core::stream::exec_capture_unguarded;
use crate::core::tracking;
use crate::core::truncate::CAP_WARNINGS;
use crate::core::utils::truncate;
use anyhow::{Context, Result};
use regex::Regex;
use std::sync::LazyLock;

const MAX_SUMMARY_LIST: usize = CAP_WARNINGS;
const MAX_SUMMARY_KEYS: usize = CAP_WARNINGS;

/// Run a command and provide a heuristic summary
pub fn run(command: &[String], shell: Option<&str>, verbose: u8) -> Result<i32> {
    let timer = tracking::TimedExecution::start();
    let command_display = crate::core::shell::display_command(command);
    let program = crate::core::shell::program_name(command, shell);

    if verbose > 0 {
        eprintln!("Running and summarizing: {}", command_display);
    }

    // A program that cannot be run is summarized like any other failed run,
    // carrying the code the shell RTK replaced would have returned.
    let report_unrunnable = |outcome: crate::core::shell::Unrunnable| {
        let summary = summarize_output(&outcome.message, &command_display, false);
        let shown = never_worse(&outcome.message, &summary);
        println!("{}", shown);
        timer.track(&command_display, "rtk summary", &outcome.message, shown);
        outcome.code
    };

    let result = match crate::core::shell::command_from_args(command, shell)
        .context("Failed to prepare summary command")?
    {
        crate::core::shell::Launch::Ready(mut cmd) => match exec_capture_unguarded(&mut cmd) {
            Ok(result) => result,
            Err(error) => {
                let error = error.context("Failed to execute command");
                match crate::core::shell::spawn_failure(program, &error) {
                    Some(outcome) => return Ok(report_unrunnable(outcome)),
                    None => return Err(error),
                }
            }
        },
        crate::core::shell::Launch::Unrunnable(outcome) => return Ok(report_unrunnable(outcome)),
    };

    let raw = format!("{}\n{}", result.stdout, result.stderr);

    let summary = summarize_output(&raw, &command_display, result.success());
    let shown = never_worse(&raw, &summary);
    println!("{}", shown);
    timer.track(&command_display, "rtk summary", &raw, shown);
    Ok(result.exit_code)
}

fn summarize_output(output: &str, command: &str, success: bool) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let mut result = Vec::new();

    // Status
    let status_icon = if success { "[ok]" } else { "[FAIL]" };
    result.push(format!(
        "{} Command: {}",
        status_icon,
        truncate(command, 60)
    ));
    result.push(format!("   {} lines of output", lines.len()));
    result.push(String::new());

    // Detect type of output and summarize accordingly
    let output_type = detect_output_type(output, command);

    match output_type {
        OutputType::TestResults => summarize_tests(output, &mut result),
        OutputType::BuildOutput => summarize_build(output, &mut result),
        OutputType::LogOutput => summarize_logs_quick(output, &mut result),
        OutputType::ListOutput => summarize_list(output, &mut result),
        OutputType::JsonOutput => summarize_json(output, &mut result),
        OutputType::Generic => summarize_generic(output, &mut result),
    }

    result.join("\n")
}

#[derive(Debug)]
enum OutputType {
    TestResults,
    BuildOutput,
    LogOutput,
    ListOutput,
    JsonOutput,
    Generic,
}

fn detect_output_type(output: &str, command: &str) -> OutputType {
    let cmd_lower = command.to_lowercase();
    let out_lower = output.to_lowercase();

    if cmd_lower.contains("test") || out_lower.contains("passed") && out_lower.contains("failed") {
        OutputType::TestResults
    } else if cmd_lower.contains("build")
        || cmd_lower.contains("compile")
        || out_lower.contains("compiling")
    {
        OutputType::BuildOutput
    } else if out_lower.contains("error:")
        || out_lower.contains("warn:")
        || out_lower.contains("[info]")
    {
        OutputType::LogOutput
    } else if output.trim_start().starts_with('{') || output.trim_start().starts_with('[') {
        OutputType::JsonOutput
    } else if output.lines().all(|l| {
        l.len() < 200
            && if l.contains('\t') {
                false
            } else {
                l.split_whitespace().count() < 10
            }
    }) {
        OutputType::ListOutput
    } else {
        OutputType::Generic
    }
}

fn summarize_tests(output: &str, result: &mut Vec<String>) {
    result.push("Test Results:".to_string());

    // Pass markers without a count; shown only when no passed count was read.
    let mut pass_markers = 0;
    let mut passed: Option<usize> = None;
    let mut failed = 0;
    let mut skipped = 0;
    let mut failures = Vec::new();
    // Counts from several suites are not summed (a runner may print suite and overall
    // totals), so the largest is shown, and called a floor once 2 non-zero ones were seen.
    let mut passed_counts = 0;
    let mut failed_counts = 0;

    for line in output.lines() {
        let lower = line.to_lowercase();
        if lower.contains("passed") || lower.contains("✓") || lower.contains("ok") {
            if let Some(n) = extract_number(&lower, "passed") {
                passed = passed.max(Some(n));
                passed_counts += usize::from(n > 0);
            } else {
                pass_markers += 1;
            }
        }
        if lower.contains("failed") || lower.contains("[x]") || lower.contains("fail") {
            // A later "0 failed" (another crate, another suite) must not erase a count.
            let count = extract_number(&lower, "failed");
            if let Some(n) = count {
                failed = failed.max(n);
                failed_counts += usize::from(n > 0);
            }
            if count != Some(0) {
                failures.push(line.to_string());
            }
        }
        if (lower.contains("skipped") || lower.contains("ignored"))
            && let Some(n) = extract_number(&lower, "skipped").or(extract_number(&lower, "ignored"))
        {
            skipped = skipped.max(n);
        }
    }

    let floor = |counts: usize| if counts > 1 { "at least " } else { "" };
    result.push(format!(
        "   [ok] {}{} passed",
        floor(passed_counts),
        passed.unwrap_or(pass_markers)
    ));
    if failed > 0 {
        result.push(format!(
            "   [FAIL] {}{} failed",
            floor(failed_counts),
            failed
        ));
    }
    if skipped > 0 {
        result.push(format!("   skip {} skipped", skipped));
    }

    if !failures.is_empty() {
        result.push(String::new());
        result.push("   Failures:".to_string());
        for f in failures.iter().take(5) {
            result.push(format!("   • {}", truncate(f, 70)));
        }
        if failures.len() > 5 {
            result.push(format!("   ... +{} more", failures.len() - 5));
        }
    }
}

fn summarize_build(output: &str, result: &mut Vec<String>) {
    result.push("Build Summary:".to_string());

    let mut errors = 0;
    let mut warnings = 0;
    let mut compiled = 0;
    let mut error_msgs = Vec::new();

    for line in output.lines() {
        let lower = line.to_lowercase();
        if lower.contains("error") && !lower.contains("0 error") {
            errors += 1;
            if error_msgs.len() < 5 {
                error_msgs.push(line.to_string());
            }
        }
        if lower.contains("warning") && !lower.contains("0 warning") {
            warnings += 1;
        }
        if lower.contains("compiling") || lower.contains("compiled") {
            compiled += 1;
        }
    }

    if compiled > 0 {
        result.push(format!("   {} crates/files compiled", compiled));
    }
    if errors > 0 {
        result.push(format!("   [error] {} errors", errors));
    }
    if warnings > 0 {
        result.push(format!("   [warn] {} warnings", warnings));
    }
    if errors == 0 && warnings == 0 {
        result.push("   [ok] Build successful".to_string());
    }

    if !error_msgs.is_empty() {
        result.push(String::new());
        result.push("   Errors:".to_string());
        for e in &error_msgs {
            result.push(format!("   • {}", truncate(e, 70)));
        }
    }
}

fn summarize_logs_quick(output: &str, result: &mut Vec<String>) {
    result.push("Log Summary:".to_string());

    let mut errors = 0;
    let mut warnings = 0;
    let mut info = 0;

    for line in output.lines() {
        let lower = line.to_lowercase();
        if lower.contains("error") || lower.contains("fatal") {
            errors += 1;
        } else if lower.contains("warn") {
            warnings += 1;
        } else if lower.contains("info") {
            info += 1;
        }
    }

    result.push(format!("   [error] {} errors", errors));
    result.push(format!("   [warn] {} warnings", warnings));
    result.push(format!("   [info] {} info", info));
}

fn summarize_list(output: &str, result: &mut Vec<String>) {
    let lines: Vec<&str> = output.lines().filter(|l| !l.trim().is_empty()).collect();
    result.push(format!("List ({} items):", lines.len()));

    for line in lines.iter().take(MAX_SUMMARY_LIST) {
        result.push(format!("   • {}", truncate(line, 70)));
    }
    if lines.len() > MAX_SUMMARY_LIST {
        result.push(format!("   ... +{} more", lines.len() - MAX_SUMMARY_LIST));
    }
}

fn summarize_json(output: &str, result: &mut Vec<String>) {
    result.push("JSON Output:".to_string());

    // Try to parse and show structure
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(output) {
        match &value {
            serde_json::Value::Array(arr) => {
                result.push(format!("   Array with {} items", arr.len()));
            }
            serde_json::Value::Object(obj) => {
                result.push(format!("   Object with {} keys:", obj.len()));
                for key in obj.keys().take(MAX_SUMMARY_KEYS) {
                    result.push(format!("   • {}", key));
                }
                if obj.len() > MAX_SUMMARY_KEYS {
                    result.push(format!(
                        "   ... +{} more keys",
                        obj.len() - MAX_SUMMARY_KEYS
                    ));
                }
            }
            _ => {
                result.push(format!("   {}", truncate(&value.to_string(), 100)));
            }
        }
    } else {
        result.push("   (Invalid JSON)".to_string());
    }
}

fn summarize_generic(output: &str, result: &mut Vec<String>) {
    let lines: Vec<&str> = output.lines().collect();

    result.push("Output:".to_string());

    // First few lines
    for line in lines.iter().take(5) {
        if !line.trim().is_empty() {
            result.push(format!("   {}", truncate(line, 75)));
        }
    }

    if lines.len() > 10 {
        result.push("   ...".to_string());
        // Last few lines
        for line in lines.iter().skip(lines.len() - 3) {
            if !line.trim().is_empty() {
                result.push(format!("   {}", truncate(line, 75)));
            }
        }
    }
}

/// `<count> <word>` for each word `summarize_tests` counts, compiled once rather than per line.
/// `\b` keeps the digits ending a name such as `test_0` from reading as a count.
static COUNT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b([0-9]+)\s*(passed|failed|skipped|ignored)").unwrap());

/// The count before the first `after` in `text`; `after` is one of `COUNT_RE`'s words.
/// A count too large for `usize` saturates rather than vanishing.
fn extract_number(text: &str, after: &str) -> Option<usize> {
    COUNT_RE
        .captures_iter(text)
        .find(|c| &c[2] == after)
        .map(|c| c[1].parse().unwrap_or(usize::MAX))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_number_takes_the_count_before_the_requested_word() {
        let line = "3 failed, 12 passed, 1 skipped";
        assert_eq!(extract_number(line, "passed"), Some(12));
        assert_eq!(extract_number(line, "failed"), Some(3));
        assert_eq!(extract_number(line, "skipped"), Some(1));
        assert_eq!(extract_number(line, "ignored"), None);
        assert_eq!(extract_number("2 passed", "passed"), Some(2));
        assert_eq!(extract_number("1failed 7passed", "passed"), Some(7));
    }

    #[test]
    fn summarize_tests_saturates_a_count_too_large_for_usize() {
        let mut result = Vec::new();
        summarize_tests("99999999999999999999 failed", &mut result);
        assert!(
            result.contains(&format!("   [FAIL] {} failed", usize::MAX)),
            "{result:?}"
        );
    }

    #[test]
    fn summarize_tests_lists_a_failed_test_whose_name_ends_in_a_digit() {
        assert_eq!(extract_number("test_0 failed", "failed"), None);
        let mut result = Vec::new();
        summarize_tests("test_0 failed", &mut result);
        assert!(
            result.contains(&"   • test_0 failed".to_string()),
            "{result:?}"
        );
    }

    #[test]
    fn summarize_tests_keeps_a_skip_count_that_a_later_zero_follows() {
        let mut result = Vec::new();
        summarize_tests(
            "test result: ok. 3 passed; 0 failed; 2 ignored\n\
             test result: ok. 5 passed; 0 failed; 0 ignored",
            &mut result,
        );
        assert!(
            result.contains(&"   skip 2 skipped".to_string()),
            "{result:?}"
        );
    }

    #[test]
    fn summarize_tests_counts_each_kind() {
        let mut result = Vec::new();
        summarize_tests(
            "test result: FAILED. 15 passed; 2 failed; 3 ignored; 0 measured",
            &mut result,
        );
        assert!(
            result.contains(&"   [ok] 15 passed".to_string()),
            "{result:?}"
        );
        assert!(
            result.contains(&"   [FAIL] 2 failed".to_string()),
            "{result:?}"
        );
        assert!(
            result.contains(&"   skip 3 skipped".to_string()),
            "{result:?}"
        );
    }

    #[test]
    fn summarize_tests_keeps_a_failure_count_that_a_later_zero_follows() {
        let mut result = Vec::new();
        summarize_tests(
            "test result: FAILED. 3 passed; 1 failed; 0 ignored\n\
             test result: ok. 5 passed; 0 failed; 0 ignored",
            &mut result,
        );
        assert!(
            result.contains(&"   [FAIL] 1 failed".to_string()),
            "{result:?}"
        );
        // 8 passed across the 2 suites; the largest single count is a floor, not a total.
        assert!(
            result.contains(&"   [ok] at least 5 passed".to_string()),
            "{result:?}"
        );
    }

    #[test]
    fn summarize_tests_marks_counts_from_several_suites_as_a_floor() {
        let mut result = Vec::new();
        summarize_tests(
            "test result: FAILED. 3 passed; 1 failed\n\
             test result: FAILED. 1 passed; 2 failed",
            &mut result,
        );
        assert!(
            result.contains(&"   [ok] at least 3 passed".to_string()),
            "{result:?}"
        );
        assert!(
            result.contains(&"   [FAIL] at least 2 failed".to_string()),
            "{result:?}"
        );
    }

    /// `tokio` contains `ok`, so each FAILED line is also a pass marker.
    const TOKIO_FAILURES: &str = "test tokio_a ... FAILED\n\
                                  test tokio_b ... FAILED\n\
                                  test result: FAILED. 1 passed; 2 failed";

    #[test]
    fn summarize_tests_prints_the_count_read_rather_than_the_marker_tally() {
        let mut result = Vec::new();
        summarize_tests(TOKIO_FAILURES, &mut result);
        assert!(
            result.contains(&"   [ok] 1 passed".to_string()),
            "{result:?}"
        );
    }

    #[test]
    fn summarize_tests_floor_never_exceeds_the_largest_count_read() {
        let mut result = Vec::new();
        summarize_tests(
            &format!("{TOKIO_FAILURES}\ntest result: ok. 1 passed; 0 failed"),
            &mut result,
        );
        assert!(
            result.contains(&"   [ok] at least 1 passed".to_string()),
            "{result:?}"
        );
    }

    #[test]
    fn summarize_tests_lists_a_line_with_ten_failures() {
        let mut result = Vec::new();
        summarize_tests("Tests: 10 failed, 2 passed", &mut result);
        assert!(
            result.contains(&"   • Tests: 10 failed, 2 passed".to_string()),
            "{result:?}"
        );
    }

    #[test]
    fn summarize_tests_says_how_many_failures_it_leaves_out() {
        let mut result = Vec::new();
        let output: Vec<String> = (1..=7).map(|i| format!("FAIL case {i}")).collect();
        summarize_tests(&output.join("\n"), &mut result);
        assert_eq!(
            result.last().map(String::as_str),
            Some("   ... +2 more"),
            "{result:?}"
        );
    }
}

#[cfg(test)]
#[path = "coverage_gen/summary_coverage_gen.rs"]
mod coverage_gen_src_cmds_system_summary;
