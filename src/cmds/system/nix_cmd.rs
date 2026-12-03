//! Compact `nix search` output. Every other nix command, and a search with
//! `--json`, `-v`/`--verbose`, `--debug`, `--debugger`, `--log-format` or
//! `--trace-function-calls`, is passed through.
//!
//! A broad `nix search` lists tens of thousands of packages over three lines
//! each. `run_search` captures both streams uncapped via
//! `stream::exec_capture_stdin_with_relay` so `\r` is preserved; the filter
//! reads nix's stdout only and keeps one line per package: the first 20, with
//! a count of the rest (conservatively marked `"at least "` when nix failed or
//! stdout reaches within 64 KiB of `RAW_CAP`, 10 MiB) and a recall hint (up to
//! the recovery store's `max_entry_bytes` limit). stderr (errors, warnings,
//! traces, nix 2.35's per-attribute progress) is forwarded on stderr: whole
//! when the search fails or stderr is short, its last lines and a recall hint
//! otherwise.

use crate::core::arg_tokenizer::{Dialect, TokenKind, ValueSpec, tokenize_grammar};
use crate::core::args_utils::restore_double_dash;
use crate::core::runner;
use crate::core::shell::{display_args, with_args};
use crate::core::stream::{self, RAW_CAP};
use crate::core::tracking::TimedExecution;
use crate::core::truncate::CAP_LIST;
use crate::core::utils::{ChildArgExt, resolved_command, strip_ansi};
use anyhow::{Context, Result};
use std::borrow::Cow;
use std::ffi::OsString;
use std::io::Write;

const MAX_SEARCH_RESULTS: usize = CAP_LIST;
/// Conservative threshold margin below [`RAW_CAP`] (10 MiB) where
/// `render_search` prefixes the count with `"at least "`.
/// `run_search` uses [`stream::exec_capture_stdin_with_relay`] without capping
/// stdout or stderr at `RAW_CAP`, while the recall store bounds retained
/// entries at `max_entry_bytes`.
const CAPTURE_MARGIN: usize = 64 * 1024;

pub fn run(args: &[String], verbose: u8) -> Result<i32> {
    let args = restore_double_dash(args);
    if nix_operation(&args) != Some("search") || passes_through(&args) || requests_usage(&args) {
        let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
        return runner::run_passthrough("nix", &os_args, verbose);
    }

    let mut cmd = resolved_command("nix");
    cmd.child_args(&args);
    let display = display_args(&args);
    if verbose > 0 {
        eprintln!("Running: nix {display}");
    }

    // Raw capture without `collapse_terminal_control` so literal `\r` in
    // package names/descriptions is normalized inside `filter_nix_search`
    // rather than overwriting `* ` or leading indentation.
    let result = run_search(&mut cmd, &display);
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    stream::die_by_relayed_signal();
    result
}

fn run_search(cmd: &mut std::process::Command, display: &str) -> Result<i32> {
    let timer = TimedExecution::start();
    let result = stream::exec_capture_stdin_with_relay(cmd).context("Failed to run nix")?;
    let raw = result.combined();
    let filtered = filter_nix_search(&result.stdout, result.exit_code);
    let shown = runner::print_with_hint(&filtered, &raw, &result.stdout, "nix", result.exit_code);
    let forwarded = (!result.stderr.trim().is_empty()).then(|| {
        runner::forwarded_stderr(&result.stderr, result.exit_code, &shown, |stderr| {
            crate::core::tee::force_tee_hint(stderr, "nix-stderr")
        })
    });
    if let Some(text) = &forwarded {
        let mut stderr = std::io::stderr().lock();
        let _ = stderr.write_all(text.as_bytes());
        let _ = stderr.flush();
    }
    let emitted = match &forwarded {
        Some(text) => Cow::Owned(format!("{shown}{text}")),
        None => Cow::Borrowed(shown.as_str()),
    };
    let cmd_label = with_args("nix", display);
    timer.track(&cmd_label, &format!("rtk {cmd_label}"), &raw, &emitted);
    Ok(result.exit_code)
}

#[derive(Clone, Copy)]
enum NixToken<'a> {
    Flag { kind: TokenKind, text: &'a str },
    Positional { text: &'a str, source_index: usize },
}

fn is_two_value_flag(name: &str) -> bool {
    matches!(
        name,
        "arg" | "arg-from-file" | "argstr" | "option" | "override-flake" | "override-input"
    )
}

/// Options of `nix` and `nix search --help` (nix 2.36) that take values.
/// Real Nix's `Args::processFlag` consumes flag arguments without checking
/// `--`, so every value-taking option uses `.claiming_dash_dash()`.
fn nix_takes_value(kind: TokenKind, name: &str) -> Option<ValueSpec> {
    let takes = match (kind, name) {
        (TokenKind::Long, n) => {
            is_two_value_flag(n)
                || matches!(
                    n,
                    "arg-from-stdin"
                        | "eval-store"
                        | "exclude"
                        | "expr"
                        | "file"
                        | "include"
                        | "inputs-from"
                        | "log-format"
                        | "max-jobs"
                        | "output-lock-file"
                        | "reference-lock-file"
                        | "store"
                        | "update-input"
                )
        }
        (TokenKind::Short, "e" | "f" | "I" | "j") => true,
        _ => false,
    };
    takes.then(|| ValueSpec::value().claiming_dash_dash())
}

/// Tokenize `args` up to the `--` boundary via `arg_tokenizer`, skipping the
/// second value slot of Nix's two-value flags so values like
/// `--option extra-substituters --json` are never read as flags or subcommands.
fn scan_nix_args(args: &[String]) -> (Vec<NixToken<'_>>, Option<usize>) {
    let (mut out, mut offset) = (Vec::new(), 0);
    while offset < args.len() {
        let tokens = tokenize_grammar(&args[offset..], &nix_takes_value, Dialect::Posix);
        let mut jump_to = None;
        for t in &tokens {
            if t.kind == TokenKind::DashDash {
                return (out, Some(offset + t.source_index));
            }
            if t.is_free_positional() {
                out.push(NixToken::Positional {
                    text: t.text,
                    source_index: offset + t.source_index,
                });
            } else if matches!(t.kind, TokenKind::Long | TokenKind::Short) {
                out.push(NixToken::Flag {
                    kind: t.kind,
                    text: t.text,
                });
                if t.kind == TokenKind::Long
                    && is_two_value_flag(t.text)
                    && t.attached.is_none()
                    && let Some(linked) = t.linked
                {
                    jump_to = Some(offset + tokens[linked].source_index + 2);
                    break;
                }
            }
        }
        let Some(next) = jump_to else { break };
        offset = next;
    }
    (out, None)
}

/// The nix subcommand and its index in `args`, skipping option values.
/// Real Nix treats the first argument after `--` before any subcommand as
/// the subcommand (`nix -- search ...`), and rejects a bare `-` as a flag.
pub(crate) fn nix_operation_with_index(args: &[String]) -> Option<(&str, usize)> {
    let (tokens, dashdash) = scan_nix_args(args);
    tokens
        .iter()
        .find_map(|t| match t {
            NixToken::Positional { text, source_index } => Some((*text, *source_index)),
            NixToken::Flag { .. } => None,
        })
        .or_else(|| dashdash.and_then(|dd| args.get(dd + 1).map(|s| (s.as_str(), dd + 1))))
}

fn nix_operation(args: &[String]) -> Option<&str> {
    nix_operation_with_index(args).map(|(op, _)| op)
}

fn has_flag(args: &[String], pred: impl Fn(TokenKind, &str) -> bool) -> bool {
    scan_nix_args(args)
        .0
        .iter()
        .any(|t| matches!(t, NixToken::Flag { kind, text } if pred(*kind, text)))
}

/// Whether the search is left as nix prints it. `--json` is output for a
/// program; `--debugger` is interactive. `-v`, `--debug`, `--log-format`
/// (e.g. `internal-json`) and `--trace-function-calls` request live diagnostics
/// or per-attribute/per-call traces on stderr (14 to 24 MB on nixpkgs, nix
/// 2.36) that should stream directly rather than being buffered, capped on
/// stderr, or truncated past the recall store's 10 MiB entry limit.
fn passes_through(args: &[String]) -> bool {
    has_flag(args, |kind, text| {
        matches!(
            (kind, text),
            (
                TokenKind::Long,
                "debug" | "debugger" | "json" | "log-format" | "trace-function-calls" | "verbose"
            ) | (TokenKind::Short, "v")
        )
    })
}

fn requests_usage(args: &[String]) -> bool {
    has_flag(args, |kind, text| {
        matches!(
            (kind, text),
            (TokenKind::Long, "help" | "version" | "?" | "h") | (TokenKind::Short, "h" | "?")
        )
    })
}

fn filter_nix_search(stdout: &str, exit_code: i32) -> String {
    render_search(stdout, exit_code != 0, |entries, first_hidden| {
        crate::core::tee::force_tee_tail_hint(entries, "nix-search", first_hidden)
    })
}

fn parse_search_entries(stdout: &str) -> Vec<String> {
    enum State {
        Ready,
        InName(String),
        AfterDesc,
    }
    let (mut entries, mut state) = (Vec::new(), State::Ready);
    for raw_line in stdout.lines() {
        // nix 2.35 colours its output even outside a terminal.
        let line = strip_ansi(raw_line);
        let trimmed = line.trim();
        if let Some(name) = line.strip_prefix("* ") {
            state = match state {
                State::Ready => State::InName(normalize_entry_name(name)),
                State::InName(_) | State::AfterDesc => return Vec::new(),
            };
            continue;
        }
        state = match state {
            State::Ready | State::AfterDesc if trimmed.is_empty() => State::Ready,
            State::Ready | State::AfterDesc => state,
            State::InName(entry) if trimmed.is_empty() => {
                entries.push(entry);
                State::Ready
            }
            State::InName(entry) if line.starts_with(' ') => {
                entries.push(format!("{entry} - {}", trimmed.replace('\r', " ")));
                State::AfterDesc
            }
            State::InName(entry) => {
                // The rest of a name holding a newline: nix prints it as is.
                State::InName(format!("{entry} {}", trimmed.replace('\r', " ")))
            }
        };
    }
    if let State::InName(entry) = state {
        entries.push(entry);
    }
    entries
}

/// Renders the stdout of `nix search`: per result, `* name (version)` at
/// column 0 and its description indented on the next line, with a blank line
/// before each later result.
fn render_search(
    stdout: &str,
    failed: bool,
    recovery: impl Fn(&str, usize) -> Option<String>,
) -> String {
    let entries = parse_search_entries(stdout);
    if entries.is_empty() {
        return stdout.to_string();
    }
    let total = entries.len();
    let shown = total.min(MAX_SEARCH_RESULTS);
    // Conservative floor when nix failed partway or stdout reaches within
    // CAPTURE_MARGIN of RAW_CAP (`exec_capture_stdin_with_relay` captures
    // uncapped, whereas the recall store bounds entries at `max_entry_bytes`).
    let at_least = if failed || stdout.len() + CAPTURE_MARGIN >= RAW_CAP {
        "at least "
    } else {
        ""
    };
    let noun = if total == 1 { "result" } else { "results" };
    let mut out = vec![format!("Nix: {at_least}{total} {noun} (showing {shown})")];
    out.extend(entries.iter().take(shown).cloned());
    if total > shown {
        out.push(format!(
            "… {at_least}+{} more, refine the query",
            total - shown
        ));
        if let Some(hint) = recovery(&entries.join("\n"), MAX_SEARCH_RESULTS + 1) {
            out.push(hint);
        }
    }
    out.join("\n")
}

fn normalize_entry_name(entry: &str) -> String {
    let entry = entry.replace('\r', " ");
    if let Some(rest) = entry.strip_prefix("legacyPackages.")
        && let Some(dot_idx) = rest.find('.')
    {
        return rest[dot_idx + 1..].to_string();
    }
    entry
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fixtures are the stdout of real nix 2.36 runs (2.35 where named).

    /// `tests.*` attributes are results like any other: shown and counted.
    #[test]
    fn test_attributes_are_shown_and_counted() {
        let raw = include_str!("../../../tests/fixtures/nix/search_hello_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 0),
            "Nix: 6 results (showing 6)\n\
             haskellPackages.hello (1.0.0.2) - Hello World, an example package\n\
             hello (2.12.3) - Program that produces a familiar, friendly greeting\n\
             tests.arrayUtilities.getRunpathEntries.hello\n\
             tests.config.allowPkgsInPermittedInsecurePackages (2.12.3) - Program that produces a familiar, friendly greeting\n\
             tests.haskell.cabalSdist.helloFromCabalSdist (1.0.0.2) - Hello World, an example package\n\
             vdrPlugins.hello (2.8.4)"
        );
    }

    /// A search whose only match is a test attribute keeps the name with its
    /// description.
    #[test]
    fn only_match_under_tests_keeps_its_name() {
        let raw = include_str!("../../../tests/fixtures/nix/search_only_tests_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 0),
            "Nix: 1 result (showing 1)\ntests.gamma-test (3.0) - gamma only a test"
        );
    }

    /// Descriptions are read by position, whatever they start with.
    #[test]
    fn descriptions_shaped_like_entries_or_diagnostics_stay_descriptions() {
        let raw = include_str!("../../../tests/fixtures/nix/search_desc_shapes_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 0),
            "Nix: 10 results (showing 10)\n\
             packages.x86_64-linux.errlike (1.0) - error: looks like an error\n\
             packages.x86_64-linux.evallike (1.0) - evaluating 'something'\n\
             packages.x86_64-linux.last (9.9)\n\
             packages.x86_64-linux.locish (1.0) - at default.nix:3: odd\n\
             packages.x86_64-linux.nodesc (1.0)\n\
             packages.x86_64-linux.noversion (0) - has no version\n\
             packages.x86_64-linux.padded (1.0) - padded description\n\
             packages.x86_64-linux.starred (1.0) - * starred description\n\
             packages.x86_64-linux.unicode (1.0) - Ünïcödé — 日本語 description\n\
             packages.x86_64-linux.warnlike (1.0) - warning: looks like a warning"
        );
    }

    /// A description holding a `\r` (text read from a CRLF file) shows it as
    /// a space; a whitespace-only one gives a bare entry.
    #[test]
    fn carriage_return_and_blank_descriptions() {
        let raw =
            include_str!("../../../tests/fixtures/nix/search_cr_and_blank_descriptions_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 0),
            "Nix: 3 results (showing 3)\n\
             packages.x86_64-linux.a-cr (1) - first part second part\n\
             packages.x86_64-linux.b-ws (1)\n\
             packages.x86_64-linux.c-plain (1) - plain"
        );
    }

    /// Attribute names holding a newline or a `\r`, which nix prints as is.
    #[test]
    fn newline_and_carriage_return_in_names() {
        let raw =
            include_str!("../../../tests/fixtures/nix/search_newline_and_cr_names_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 0),
            "Nix: 3 results (showing 3)\n\
             packages.x86_64-linux.a b (1) - newline attr\n\
             packages.x86_64-linux.c d (1) - cr attr\n\
             packages.x86_64-linux.zz (1) - after"
        );
    }

    /// Past the cap: the count of the rest, then the hint that recalls exactly
    /// the hidden entry lines, as displayed.
    #[test]
    fn truncated_search_counts_the_rest_and_can_recall_it() {
        let raw = include_str!("../../../tests/fixtures/nix/search_jq_stdout.txt");
        let stored = std::cell::RefCell::new(None);
        let filtered = render_search(raw, false, |entries, first_hidden| {
            *stored.borrow_mut() = Some((entries.to_string(), first_hidden));
            Some("[recall hint]".to_string())
        });
        let lines: Vec<&str> = filtered.lines().collect();
        assert_eq!(lines[0], "Nix: 24 results (showing 20)");
        assert_eq!(lines[1], "fq (0.18.0) - jq for binary formats");
        assert_eq!(lines.len(), 23, "{filtered}");
        assert_eq!(lines[21], "… +4 more, refine the query");
        assert_eq!(lines[22], "[recall hint]");

        let (entries, first_hidden) = stored.into_inner().expect("recovery called");
        assert_eq!(first_hidden, 21);
        let stored_lines: Vec<&str> = entries.lines().collect();
        assert_eq!(stored_lines.len(), 24);
        assert_eq!(stored_lines[..20], lines[1..21]);
        assert_eq!(
            stored_lines[23],
            "python314Packages.xstatic-jquery-ui (1.13.0.2) - jquery-ui packaged static files for python"
        );
    }

    /// nix prints a blank line before every later result and no blank line after
    /// the last result.
    #[test]
    fn last_entry_without_description_is_kept() {
        let raw = include_str!("../../../tests/fixtures/nix/search_nodesc_last_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 0),
            "Nix: 1 result (showing 1)\nvimPlugins.blink-ripgrep-nvim (2.2.7)"
        );
        assert_eq!(
            filter_nix_search("* a (1)\n\n* b (2)\n", 0),
            "Nix: 2 results (showing 2)\na (1)\nb (2)"
        );
    }

    /// Ambiguous adjacent `* ` headers (such as an attribute named `"a\n* b"`
    /// or an unseparated `* ` after a description) reject summarization and
    /// fall back to raw output without fabricating or inflating counts.
    #[test]
    fn ambiguous_adjacent_star_headers_fall_back_to_raw() {
        let raw = include_str!("../../../tests/fixtures/nix/search_newline_star_name_stdout.txt");
        assert_eq!(filter_nix_search(raw, 0), raw);
        assert_eq!(
            filter_nix_search("* a (1)\n* b (2)\n", 0),
            "* a (1)\n* b (2)\n"
        );
        assert_eq!(
            filter_nix_search("* a (1)\n  desc\n* b (2)\n", 0),
            "* a (1)\n  desc\n* b (2)\n"
        );
    }

    /// When recovery returns `None` (or `RTK_RECALL=0` disables recovery),
    /// `render_search` and `filter_nix_search` omit the recall hint cleanly.
    #[test]
    fn truncated_search_without_recovery_omits_hint() {
        let raw = include_str!("../../../tests/fixtures/nix/search_jq_stdout.txt");
        let filtered = render_search(raw, false, |_, _| None);
        let lines: Vec<&str> = filtered.lines().collect();
        assert_eq!(lines[0], "Nix: 24 results (showing 20)");
        assert_eq!(lines.len(), 22, "{filtered}");
        assert_eq!(lines[21], "… +4 more, refine the query");
        assert!(!filtered.contains("rtk recall"), "{filtered}");

        let disabled = crate::core::user_env::with_vars(&[("RTK_RECALL", Some("0"))], || {
            filter_nix_search(raw, 0)
        });
        assert_eq!(disabled, filtered);
    }

    /// nix stops at the first evaluation error, after printing the results
    /// found so far (here one, then the throw): a failed search's count is a
    /// floor.
    #[test]
    fn failed_search_count_is_a_floor() {
        let raw = include_str!("../../../tests/fixtures/nix/search_warn_then_throw_stdout.txt");
        assert_eq!(
            filter_nix_search(raw, 1),
            "Nix: at least 1 result (showing 1)\npackages.x86_64-linux.a-warned (1) - warned"
        );
        assert!(filter_nix_search(raw, 0).starts_with("Nix: 1 result "));
    }
}

#[cfg(test)]
#[path = "coverage_gen/nix_cmd_coverage_gen.rs"]
mod coverage_gen_src_cmds_system_nix_cmd;
