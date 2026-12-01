//! Parses .trx test result files (Visual Studio XML format) into compact summaries.

use crate::binlog::{FailedTest, TestSummary};
use jiff::Timestamp;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// A reader for the XML files dotnet tooling and hand edits produce, shared with the
/// MSBuild property scan. A bare `&` in text is read as text: ill-formed, but common enough
/// in third-party TRX writers and edited project files that rejecting it would
/// discard a whole file over one character.
pub(crate) fn xml_reader(content: &str) -> Reader<&[u8]> {
    let mut reader = Reader::from_str(content);
    reader.config_mut().allow_dangling_amp = true;
    reader
}

/// Appends the character data `event` carries. Text and CDATA come with XML 1.0
/// line endings; a reference is resolved, or kept as written when it is not a valid
/// character (`&#0;`) or names an entity declared in a DTD, which this reader does
/// not load. A resolved reference can be any character, controls included: text
/// bound for the terminal goes through [`terminal_text`].
pub(crate) fn push_content(event: &Event<'_>, out: &mut String) {
    match event {
        Event::Text(text) => out.push_str(&text.xml10_content()),
        Event::CData(cdata) => out.push_str(&cdata.xml10_content()),
        Event::GeneralRef(reference) => {
            if let Ok(Some(ch)) = reference.resolve_char_ref() {
                out.push(ch);
            } else if let Some(resolved) = quick_xml::escape::resolve_predefined_entity(reference) {
                out.push_str(resolved);
            } else {
                out.push('&');
                out.push_str(reference);
                out.push(';');
            }
        }
        _ => {}
    }
}

/// Text from the TRX made safe to print. A CR written as `&#xD;` survives XML
/// line-ending normalization, so every CR becomes a line break; any other control
/// character (an `&#x1B;` escape sequence, a backspace) is dropped.
fn terminal_text(text: &str) -> String {
    crate::core::utils::sanitize_for_terminal(&text.replace("\r\n", "\n").replace('\r', "\n"))
}

fn extract_attr_value(start: &BytesStart<'_>, key: &str) -> Option<String> {
    for attr in start.attributes().flatten() {
        if attr.key.local_name().as_ref() != key {
            continue;
        }

        if let Ok(value) = attr.normalized_value(quick_xml::XmlVersion::Implicit1_0) {
            return Some(value.into_owned());
        }
    }

    None
}

fn parse_usize_attr(start: &BytesStart<'_>, key: &str) -> usize {
    extract_attr_value(start, key)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0)
}

fn parse_trx_duration(start: &str, finish: &str) -> Option<String> {
    let start_dt = start.parse().ok()?;
    let finish_dt = finish.parse().ok()?;
    format_duration_between(start_dt, finish_dt)
}

fn format_duration_between(start_dt: Timestamp, finish_dt: Timestamp) -> Option<String> {
    let millis = finish_dt.duration_since(start_dt).as_millis();
    if millis <= 0 {
        return None;
    }

    if millis >= 1_000 {
        let seconds = millis as f64 / 1_000.0;
        return Some(format!("{seconds:.1} s"));
    }

    Some(format!("{millis} ms"))
}

fn parse_trx_time_bounds(content: &str) -> Option<(Timestamp, Timestamp)> {
    let mut reader = xml_reader(content);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) if e.local_name().as_ref() == "Times" => {
                let start = extract_attr_value(&e, "start")?.parse().ok()?;
                let finish = extract_attr_value(&e, "finish")?.parse().ok()?;
                return (finish >= start).then_some((start, finish));
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

/// Reports present before dotnet launched, so a report without `<Times>` can be
/// told from one a previous run left behind.
pub(super) struct TrxRun {
    started_at: SystemTime,
    directories: Vec<PathBuf>,
    previous: HashMap<PathBuf, (u64, Option<SystemTime>)>,
}

impl TrxRun {
    pub(super) fn start<'a>(directories: impl IntoIterator<Item = &'a Path>) -> Self {
        let mut run = Self::after(SystemTime::now());
        for dir in directories.into_iter().filter_map(|dir| {
            fs::canonicalize(dir)
                .or_else(|_| std::path::absolute(dir))
                .ok()
        }) {
            run.previous.extend(
                walkdir::WalkDir::new(&dir)
                    .min_depth(1)
                    .into_iter()
                    .flatten()
                    .filter(|entry| is_trx(entry.path()))
                    .filter_map(|entry| {
                        let canonical = fs::canonicalize(entry.path()).ok()?;
                        let stamp = stamp(&fs::metadata(&canonical).ok()?);
                        Some((canonical, stamp))
                    }),
            );
            run.directories.push(dir);
        }
        run.started_at = SystemTime::now();
        run
    }

    pub(super) fn after(started_at: SystemTime) -> Self {
        Self {
            started_at,
            directories: Vec::new(),
            previous: HashMap::new(),
        }
    }

    /// A timed report counts when it started within the wrapper's second, since
    /// loggers may truncate `start` to whole seconds.
    fn started_since(&self, start: Timestamp) -> bool {
        Timestamp::try_from(self.started_at)
            .ok()
            .and_then(|at| Timestamp::from_second(at.as_second()).ok())
            .is_some_and(|at| start >= at)
    }

    /// An untimed report counts when it is new in a directory known before launch
    /// or its size or mtime changed; anything else falls back to its mtime.
    fn current(&self, canonical: &Path, metadata: &fs::Metadata) -> bool {
        let fresh = metadata
            .modified()
            .is_ok_and(|mtime| mtime >= self.started_at);
        match self.previous.get(canonical) {
            Some(old) => *old != stamp(metadata) || fresh,
            None => {
                fresh
                    || self
                        .directories
                        .iter()
                        .any(|dir| canonical.starts_with(dir))
            }
        }
    }

    #[cfg(test)]
    pub(super) fn parse_file(&self, path: &Path) -> Option<TestSummary> {
        read_trx_report(path, Some(self)).map(|report| report.summary)
    }

    pub(super) fn reported_summaries(
        &self,
        paths: &[PathBuf],
    ) -> impl Iterator<Item = TestSummary> {
        distinct_reports(paths, Some(self)).map(|report| report.summary)
    }

    pub(super) fn latest_in_dir(&self, dir: &Path) -> Option<TestSummary> {
        trx_paths(dir)?
            .filter_map(|path| read_trx_report(&path, Some(self)))
            .max_by_key(|report| report.modified)
            .map(|report| report.summary)
    }
}

fn stamp(metadata: &fs::Metadata) -> (u64, Option<SystemTime>) {
    (metadata.len(), metadata.modified().ok())
}

fn is_trx(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("trx"))
}

fn trx_paths(dir: &Path) -> Option<impl Iterator<Item = PathBuf>> {
    Some(
        fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| is_trx(path)),
    )
}

struct TrxReport {
    summary: TestSummary,
    bounds: Option<(Timestamp, Timestamp)>,
    modified: Option<SystemTime>,
}

fn read_trx_report(path: &Path, run: Option<&TrxRun>) -> Option<TrxReport> {
    let metadata = fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let modified = metadata.modified().ok();
    let content = fs::read_to_string(path).ok()?;
    let bounds = parse_trx_time_bounds(&content);
    if let Some(run) = run {
        // Recorded run times take precedence over filesystem mtime. Some
        // writers omit Times, so compare against the pre-launch directory then.
        let current = match bounds {
            Some((start, _)) => run.started_since(start),
            None => {
                fs::canonicalize(path).is_ok_and(|canonical| run.current(&canonical, &metadata))
            }
        };
        if !current {
            return None;
        }
    }
    Some(TrxReport {
        summary: parse_trx_content(&content)?,
        bounds,
        modified,
    })
}

fn distinct_reports<P: AsRef<Path>>(
    paths: impl IntoIterator<Item = P>,
    run: Option<&TrxRun>,
) -> impl Iterator<Item = TrxReport> {
    let mut seen = HashSet::new();
    paths.into_iter().filter_map(move |path| {
        let path = path.as_ref();
        let report = read_trx_report(path, run)?;
        seen.insert(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
            .then_some(report)
    })
}

pub(super) fn parse_trx_files_in_dir(dir: &Path, run: Option<&TrxRun>) -> Option<TestSummary> {
    let mut merged = None;
    let mut min_start: Option<Timestamp> = None;
    let mut max_finish: Option<Timestamp> = None;
    for report in distinct_reports(trx_paths(dir)?, run) {
        if let Some((start, finish)) = report.bounds {
            min_start = Some(min_start.map_or(start, |prev| prev.min(start)));
            max_finish = Some(max_finish.map_or(finish, |prev| prev.max(finish)));
        }
        add_trx_summary(
            merged.get_or_insert_with(TestSummary::default),
            report.summary,
        );
    }

    let mut merged = merged?;
    if let (Some(start), Some(finish)) = (min_start, max_finish) {
        merged.duration_text = format_duration_between(start, finish);
    }
    Some(merged)
}

pub(super) fn add_trx_summary(merged: &mut TestSummary, report: TestSummary) {
    merged.passed += report.passed;
    merged.failed += report.failed;
    merged.skipped += report.skipped;
    merged.total += report.total;
    merged.failed_tests.extend(report.failed_tests);
    merged.project_count += report.project_count.max(1);
    if merged.duration_text.is_none() {
        merged.duration_text = report.duration_text;
    }
}

fn parse_trx_content(content: &str) -> Option<TestSummary> {
    #[derive(Clone, Copy)]
    enum CaptureField {
        Message,
        StackTrace,
    }

    let mut reader = xml_reader(content);
    let mut summary = TestSummary::default();
    let mut saw_test_run = false;
    let mut in_failed_result = false;
    let mut in_error_info = false;
    let mut failed_test_name = String::new();
    let mut message_buf = String::new();
    let mut stack_buf = String::new();
    let mut capture_field: Option<CaptureField> = None;

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => match e.local_name().as_ref() {
                "TestRun" => saw_test_run = true,
                "Times" => {
                    let start = extract_attr_value(&e, "start");
                    let finish = extract_attr_value(&e, "finish");
                    if let (Some(start), Some(finish)) = (start, finish) {
                        summary.duration_text = parse_trx_duration(&start, &finish);
                    }
                }
                "Counters" => {
                    summary.total = parse_usize_attr(&e, "total");
                    summary.passed = parse_usize_attr(&e, "passed");
                    summary.failed = parse_usize_attr(&e, "failed");
                }
                "UnitTestResult" => {
                    let outcome =
                        extract_attr_value(&e, "outcome").unwrap_or_else(|| "Unknown".to_string());

                    if outcome == "Failed" {
                        in_failed_result = true;
                        in_error_info = false;
                        capture_field = None;
                        message_buf.clear();
                        stack_buf.clear();
                        failed_test_name = extract_attr_value(&e, "testName")
                            .map_or_else(|| "unknown".to_string(), |n| terminal_text(&n));
                    }
                }
                "ErrorInfo" if in_failed_result => {
                    in_error_info = true;
                }
                "Message" if in_failed_result && in_error_info => {
                    capture_field = Some(CaptureField::Message);
                    message_buf.clear();
                }
                "StackTrace" if in_failed_result && in_error_info => {
                    capture_field = Some(CaptureField::StackTrace);
                    stack_buf.clear();
                }
                _ => {}
            },
            Ok(Event::Empty(e)) => match e.local_name().as_ref() {
                "Times" => {
                    let start = extract_attr_value(&e, "start");
                    let finish = extract_attr_value(&e, "finish");
                    if let (Some(start), Some(finish)) = (start, finish) {
                        summary.duration_text = parse_trx_duration(&start, &finish);
                    }
                }
                "Counters" => {
                    summary.total = parse_usize_attr(&e, "total");
                    summary.passed = parse_usize_attr(&e, "passed");
                    summary.failed = parse_usize_attr(&e, "failed");
                }
                "UnitTestResult" => {
                    let outcome =
                        extract_attr_value(&e, "outcome").unwrap_or_else(|| "Unknown".to_string());
                    if outcome == "Failed" {
                        let name = extract_attr_value(&e, "testName")
                            .map_or_else(|| "unknown".to_string(), |n| terminal_text(&n));
                        summary.failed_tests.push(FailedTest {
                            name,
                            details: Vec::new(),
                        });
                    }
                }
                _ => {}
            },
            Ok(event @ (Event::Text(_) | Event::CData(_) | Event::GeneralRef(_))) => {
                match capture_field {
                    Some(CaptureField::Message) => push_content(&event, &mut message_buf),
                    Some(CaptureField::StackTrace) => push_content(&event, &mut stack_buf),
                    None => {}
                }
            }
            Ok(Event::End(e)) => match e.local_name().as_ref() {
                "Message" | "StackTrace" => {
                    capture_field = None;
                }
                "ErrorInfo" => {
                    in_error_info = false;
                }
                "UnitTestResult" if in_failed_result => {
                    let mut details = Vec::new();

                    let message = terminal_text(&message_buf);
                    let message = message.trim();
                    if !message.is_empty() {
                        details.push(message.to_string());
                    }

                    let stack = terminal_text(&stack_buf);
                    let stack = stack.trim();
                    if !stack.is_empty() {
                        let stack_lines: Vec<&str> = stack.lines().take(3).collect();
                        if !stack_lines.is_empty() {
                            details.push(stack_lines.join("\n"));
                        }
                    }

                    summary.failed_tests.push(FailedTest {
                        name: failed_test_name.clone(),
                        details,
                    });

                    in_failed_result = false;
                    in_error_info = false;
                    capture_field = None;
                    message_buf.clear();
                    stack_buf.clear();
                }
                _ => {}
            },
            Ok(Event::Eof) => break,
            Err(_) => return None,
            _ => {}
        }
    }

    if !saw_test_run {
        return None;
    }

    // Calculate skipped from counters if available
    if summary.total > 0 {
        summary.skipped = summary
            .total
            .saturating_sub(summary.passed + summary.failed);
    }

    // Set project count to at least 1 if there were any tests
    if summary.total > 0 {
        summary.project_count = 1;
    }

    Some(summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    const UNTIMED_TRX: &str = r#"<TestRun><Counters total="1" passed="1"/></TestRun>"#;

    /// Force a file's mtime instead of relying on write ordering: filesystem
    /// mtime granularity (1 s on some CI filesystems, 2 s on FAT) can make two
    /// files written microseconds apart indistinguishable.
    fn set_mtime(path: &Path, time: SystemTime) {
        std::fs::File::options()
            .write(true)
            .open(path)
            .expect("open for mtime")
            .set_modified(time)
            .expect("set mtime");
    }

    fn timed_report(start: &str) -> String {
        format!(
            r#"<TestRun><Times start="{start}" finish="{start}"/><Counters total="3" passed="3"/></TestRun>"#
        )
    }

    #[test]
    fn trx_snapshot_rejects_a_report_removed_after_listing() {
        let directory = crate::core::test_isolation::tempdir();
        let report = directory.path().join("example.trx");
        fs::write(&report, UNTIMED_TRX).unwrap();
        let run = TrxRun::start([directory.path()]);
        fs::remove_file(&report).unwrap();
        assert!(run.parse_file(&report).is_none());
    }

    #[test]
    fn trx_snapshot_accepts_new_nested_reports_with_coarse_mtime() {
        let root = crate::core::test_isolation::tempdir();
        let nested = root.path().join("nested");
        fs::create_dir(&nested).unwrap();
        let run = TrxRun::start([root.path()]);

        let current = nested.join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at - Duration::from_secs(2));
        assert_eq!(run.parse_file(&current).unwrap().passed, 1);
    }

    #[test]
    fn trx_snapshot_accepts_a_new_report_in_a_relative_directory() {
        let scratch =
            tempfile::tempdir_in(".").expect("scratch directory in the working directory");
        let relative = Path::new(scratch.path().file_name().unwrap());
        let run = TrxRun::start([relative]);

        let current = relative.join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at - Duration::from_secs(2));
        assert_eq!(run.parse_file(&current).unwrap().passed, 1);
    }

    #[test]
    fn trx_snapshot_accepts_a_report_in_a_directory_created_after_launch() {
        let scratch = crate::core::test_isolation::tempdir();
        let missing = fs::canonicalize(scratch.path())
            .unwrap()
            .join("TestResults");
        let run = TrxRun::start([missing.as_path()]);

        fs::create_dir(&missing).unwrap();
        let current = missing.join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at - Duration::from_secs(2));
        assert_eq!(run.parse_file(&current).unwrap().passed, 1);
    }

    #[test]
    fn trx_snapshot_ignores_an_old_report_and_falls_back_to_mtime_elsewhere() {
        let directory = crate::core::test_isolation::tempdir();
        let elsewhere = crate::core::test_isolation::tempdir();
        let old = directory.path().join("old.trx");
        fs::write(&old, UNTIMED_TRX).unwrap();
        let run = TrxRun::start([directory.path()]);
        assert!(run.parse_file(&old).is_none());

        let outside = elsewhere.path().join("outside.trx");
        fs::write(&outside, UNTIMED_TRX).unwrap();
        set_mtime(&outside, run.started_at - Duration::from_secs(2));
        assert!(run.parse_file(&outside).is_none());
        set_mtime(&outside, run.started_at + Duration::from_secs(2));
        assert_eq!(run.parse_file(&outside).unwrap().passed, 1);
    }

    #[test]
    fn trx_snapshot_keeps_new_and_rewritten_reports() {
        let scratch = tempfile::tempdir().expect("create scratch directory");
        let dir = scratch.path();
        let old = dir.join("old.trx");
        let rewritten = dir.join("rewritten.trx");
        let new = dir.join("new.TRX");
        let write_report = |path: &Path, count| {
            fs::write(
                path,
                format!(r#"<TestRun><Counters total="{count}" /></TestRun>"#),
            )
            .expect("write untimed report");
        };
        write_report(&old, 9);
        write_report(&rewritten, 8);
        let run = TrxRun::start([dir]);
        write_report(&rewritten, 33);
        write_report(&new, 2);

        let coarse_tick = run.started_at - Duration::from_secs(2);
        set_mtime(&new, coarse_tick);
        set_mtime(&rewritten, coarse_tick + Duration::from_secs(1));

        assert!(run.parse_file(&old).is_none());
        assert_eq!(run.parse_file(&new).expect("new report").total, 2);
        assert_eq!(
            run.latest_in_dir(dir).expect("latest current report").total,
            33
        );
        let merged = parse_trx_files_in_dir(dir, Some(&run)).expect("merged current reports");
        assert_eq!((merged.total, merged.project_count), (35, 2));
    }

    #[cfg(unix)]
    #[test]
    fn trx_directory_aggregates_a_report_only_once_through_file_aliases() {
        let directory = crate::core::test_isolation::tempdir();
        let report = directory.path().join("report.trx");
        let alias = directory.path().join("alias.trx");
        let run = TrxRun::start([directory.path()]);
        fs::write(&report, UNTIMED_TRX).unwrap();
        std::os::unix::fs::symlink(&report, &alias).unwrap();

        let result = parse_trx_files_in_dir(directory.path(), Some(&run)).unwrap();
        assert_eq!(
            (result.total, result.passed, result.project_count),
            (1, 1, 1)
        );
    }

    #[test]
    fn trx_snapshot_accepts_a_new_report_with_inverted_times() {
        let directory = crate::core::test_isolation::tempdir();
        let report = directory.path().join("example.trx");
        let run = TrxRun::start([directory.path()]);
        fs::write(
            &report,
            r#"<TestRun><Times start="2023-11-14T22:13:21Z" finish="2023-11-14T22:13:20Z"/><Counters total="1" passed="1"/></TestRun>"#,
        )
        .unwrap();
        set_mtime(&report, run.started_at - Duration::from_secs(2));
        let summary = run
            .parse_file(&report)
            .expect("new TRX with unusable times");
        assert_eq!(summary.passed, 1);
        assert!(summary.duration_text.is_none());
    }

    #[test]
    fn trx_file_since_uses_recorded_run_time_on_both_sides_of_the_mtime_cutoff() {
        let dir = crate::core::test_isolation::tempdir();
        let report = dir.path().join("report.trx");
        let tick = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let started = tick + Duration::from_millis(100);
        for (time, mtime, expected) in [
            ("2023-11-14T22:13:20.200Z", tick, Some(3)),
            (
                "2023-11-14T22:13:19.900Z",
                tick + Duration::from_secs(1),
                None,
            ),
        ] {
            fs::write(&report, timed_report(time)).expect("write TRX fixture");
            set_mtime(&report, mtime);
            assert_eq!(
                TrxRun::after(started)
                    .parse_file(&report)
                    .map(|result| result.total),
                expected,
                "recorded start {time}"
            );
        }
    }

    #[test]
    fn trx_start_truncated_to_the_second_counts_in_the_wrappers_second() {
        let dir = crate::core::test_isolation::tempdir();
        let report = dir.path().join("report.trx");
        let tick = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::write(&report, timed_report("2023-11-14T22:13:20Z")).expect("write TRX fixture");
        let run = TrxRun::after(tick + Duration::from_millis(400));
        assert_eq!(run.parse_file(&report).map(|result| result.total), Some(3));

        let earlier = TrxRun::after(tick + Duration::from_millis(1_400));
        assert!(earlier.parse_file(&report).is_none());
    }

    #[test]
    fn test_parse_trx_content_extracts_passed_counts() {
        let trx = r#"<?xml version="1.0" encoding="utf-8"?>
<TestRun xmlns="http://microsoft.com/schemas/VisualStudio/TeamTest/2010">
  <Times creation="2026-02-21T12:57:28.3323710+01:00" queuing="2026-02-21T12:57:28.3323710+01:00" start="2026-02-21T12:57:27.7149650+01:00" finish="2026-02-21T12:57:30.2214710+01:00" />
  <ResultSummary outcome="Completed">
    <Counters total="42" executed="42" passed="40" failed="2" error="0" timeout="0" aborted="0" inconclusive="0" />
  </ResultSummary>
</TestRun>"#;

        let summary = parse_trx_content(trx).expect("valid TRX");
        assert_eq!(summary.total, 42);
        assert_eq!(summary.passed, 40);
        assert_eq!(summary.failed, 2);
        assert_eq!(summary.skipped, 0);
        assert_eq!(summary.duration_text.as_deref(), Some("2.5 s"));
    }

    #[test]
    fn test_parse_trx_content_keeps_counts_without_a_finish_time() {
        let summary = parse_trx_content(
            r#"<TestRun><Times start="2026-02-21T12:57:27Z"/><Counters total="1" passed="1"/></TestRun>"#,
        )
        .expect("valid TRX with an incomplete time range");
        assert_eq!((summary.total, summary.passed), (1, 1));
        assert!(summary.duration_text.is_none());
    }

    #[test]
    fn test_parse_trx_content_extracts_failed_tests_with_details() {
        let trx = r#"<?xml version="1.0" encoding="utf-8"?>
<TestRun>
  <Results>
    <UnitTestResult testName="MyTests.Calculator.Add&amp;Subtract_ShouldFail" outcome="Failed">
      <Output>
        <ErrorInfo>
          <Message>Expected: &lt;5&gt; &amp; got 4</Message>
          <StackTrace>at MyTests.Calculator.Add_ShouldFail()\nat line 42</StackTrace>
        </ErrorInfo>
      </Output>
    </UnitTestResult>
  </Results>
  <ResultSummary><Counters total="1" executed="1" passed="0" failed="1" /></ResultSummary>
</TestRun>"#;

        let summary = parse_trx_content(trx).expect("valid TRX");
        assert_eq!(summary.failed_tests.len(), 1);
        assert_eq!(
            summary.failed_tests[0].name,
            "MyTests.Calculator.Add&Subtract_ShouldFail"
        );
        assert_eq!(summary.failed_tests[0].details[0], "Expected: <5> & got 4");
    }

    #[test]
    fn test_parse_trx_content_keeps_cdata_normalizes_crlf_and_unknown_entities() {
        let trx = "<?xml version=\"1.0\" encoding=\"utf-8\"?>\r\n\
<TestRun><Results>\r\n\
<UnitTestResult testName=\"T\" outcome=\"Failed\"><Output><ErrorInfo>\r\n\
<Message>Assert failed\r\n  at <![CDATA[a<b && c]]> &custom; &#x41;</Message>\r\n\
</ErrorInfo></Output></UnitTestResult>\r\n\
</Results></TestRun>";

        let summary = parse_trx_content(trx).expect("valid TRX");
        assert_eq!(
            summary.failed_tests[0].details,
            vec!["Assert failed\n  at a<b && c &custom; A".to_string()]
        );
    }

    #[test]
    fn test_parse_trx_content_reads_bare_ampersands_and_control_references() {
        let trx = r#"<TestRun><Results>
<UnitTestResult testName="Parse(&#x1B;[2Ja&#x8;)" outcome="Failed"><Output><ErrorInfo>
<Message>&#x1B;[2J&#x1B;[HExpected a & b&#xD;got c&#x7; &#0;</Message>
<StackTrace>at A()&#xD;&#xA;at B()</StackTrace>
</ErrorInfo></Output></UnitTestResult>
<UnitTestResult testName="Bare(&#x1B;[Hb)" outcome="Failed"/>
</Results></TestRun>"#;

        let summary = parse_trx_content(trx).expect("a bare & must not discard the file");
        assert_eq!(summary.failed_tests[0].name, "Parse(a)");
        assert_eq!(summary.failed_tests[1].name, "Bare(b)");
        assert_eq!(
            summary.failed_tests[0].details,
            vec![
                "Expected a & b\ngot c &#0;".to_string(),
                "at A()\nat B()".to_string()
            ]
        );
    }

    #[test]
    fn test_parse_trx_time_bounds_reads_past_a_bare_ampersand() {
        let trx = r#"<TestRun name="Tom & Jerry"><Description>A & B</Description>
<Times start="2026-01-01T10:00:00+00:00" finish="2026-01-01T10:00:02+00:00" />
</TestRun>"#;

        let (start, finish) = parse_trx_time_bounds(trx).expect("time bounds");
        assert_eq!(finish.duration_since(start).as_secs(), 2);
    }

    #[test]
    fn test_parse_trx_content_extracts_counters_when_attribute_order_varies() {
        let trx = r#"<?xml version="1.0" encoding="utf-8"?>
<TestRun>
  <ResultSummary outcome="Completed">
    <Counters failed="3" passed="7" executed="10" total="10" />
  </ResultSummary>
</TestRun>"#;

        let summary = parse_trx_content(trx).expect("valid TRX");
        assert_eq!(summary.total, 10);
        assert_eq!(summary.passed, 7);
        assert_eq!(summary.failed, 3);
    }

    #[test]
    fn test_parse_trx_content_extracts_failed_tests_when_attribute_order_varies() {
        let trx = r#"<?xml version="1.0" encoding="utf-8"?>
<TestRun>
  <Results>
    <UnitTestResult outcome="Failed" testName="MyTests.Ordering.ShouldStillParse">
      <Output>
        <ErrorInfo>
          <Message>Boom</Message>
          <StackTrace>at MyTests.Ordering.ShouldStillParse()</StackTrace>
        </ErrorInfo>
      </Output>
    </UnitTestResult>
  </Results>
  <ResultSummary><Counters failed="1" passed="0" executed="1" total="1" /></ResultSummary>
</TestRun>"#;

        let summary = parse_trx_content(trx).expect("valid TRX");
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.failed_tests.len(), 1);
        assert_eq!(
            summary.failed_tests[0].name,
            "MyTests.Ordering.ShouldStillParse"
        );
    }

    #[test]
    fn test_parse_trx_content_returns_none_for_invalid_xml() {
        let not_trx = "This is not a TRX file";
        assert!(parse_trx_content(not_trx).is_none());
    }

    #[test]
    fn test_find_recent_trx_in_dir_returns_none_when_missing() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let missing_dir = temp_dir.path().join("TestResults");

        let found = TrxRun::after(SystemTime::UNIX_EPOCH).latest_in_dir(&missing_dir);
        assert!(found.is_none());
    }

    #[test]
    fn test_find_recent_trx_in_dir_picks_newest_trx() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let testresults_dir = temp_dir.path().join("TestResults");
        std::fs::create_dir_all(&testresults_dir).expect("create TestResults");

        let old_trx = testresults_dir.join("old.trx");
        let new_trx = testresults_dir.join("new.trx");
        std::fs::write(&old_trx, r#"<TestRun><Counters total="1" /></TestRun>"#)
            .expect("write old");
        set_mtime(&old_trx, SystemTime::now() - Duration::from_secs(10));
        std::fs::write(&new_trx, r#"<TestRun><Counters total="2" /></TestRun>"#)
            .expect("write new");
        set_mtime(&new_trx, SystemTime::now() + Duration::from_secs(10));

        let found = TrxRun::after(SystemTime::UNIX_EPOCH)
            .latest_in_dir(&testresults_dir)
            .expect("should find newest trx");
        assert_eq!(found.total, 2);
    }

    #[test]
    fn test_find_recent_trx_in_dir_ignores_non_trx_files() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let testresults_dir = temp_dir.path().join("TestResults");
        std::fs::create_dir_all(&testresults_dir).expect("create TestResults");

        let txt = testresults_dir.join("notes.txt");
        std::fs::write(&txt, "noop").expect("write txt");

        let found = TrxRun::after(SystemTime::UNIX_EPOCH).latest_in_dir(&testresults_dir);
        assert!(found.is_none());
    }

    #[test]
    fn test_report_discovery_ignores_a_directory_with_a_trx_extension() {
        let parent = crate::core::test_isolation::tempdir();
        let report = parent.path().join("directory.trx");
        let run = TrxRun::start([parent.path()]);
        fs::create_dir(&report).unwrap();

        assert!(run.parse_file(&report).is_none());
        assert!(run.latest_in_dir(parent.path()).is_none());
    }

    #[test]
    fn test_parse_trx_files_in_dir_aggregates_counts_and_wall_clock_duration() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let trx_dir = temp_dir.path().join("TestResults");
        std::fs::create_dir_all(&trx_dir).expect("create TestResults");

        let trx_one = r#"<?xml version="1.0" encoding="utf-8"?>
<TestRun>
  <Times start="2026-02-21T12:57:27.0000000+01:00" finish="2026-02-21T12:57:30.0000000+01:00" />
  <ResultSummary outcome="Completed">
    <Counters total="10" executed="10" passed="9" failed="1" />
  </ResultSummary>
</TestRun>"#;

        let trx_two = r#"<?xml version="1.0" encoding="utf-8"?>
<TestRun>
  <Times start="2026-02-21T12:57:28.0000000+01:00" finish="2026-02-21T12:57:29.0000000+01:00" />
  <ResultSummary outcome="Completed">
    <Counters total="20" executed="20" passed="20" failed="0" />
  </ResultSummary>
</TestRun>"#;

        std::fs::write(trx_dir.join("a.trx"), trx_one).expect("write first trx");
        std::fs::write(trx_dir.join("b.trx"), trx_two).expect("write second trx");

        let summary = parse_trx_files_in_dir(&trx_dir, None).expect("merged summary");
        assert_eq!(summary.total, 30);
        assert_eq!(summary.passed, 29);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.duration_text.as_deref(), Some("3.0 s"));
    }

    #[test]
    fn test_parse_trx_files_in_dir_since_ignores_older_files() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let trx_dir = temp_dir.path().join("TestResults");
        std::fs::create_dir_all(&trx_dir).expect("create TestResults");

        let trx_old = r#"<?xml version="1.0" encoding="utf-8"?>
<TestRun><ResultSummary><Counters total="2" executed="2" passed="2" failed="0" /></ResultSummary></TestRun>"#;
        let old_path = trx_dir.join("old.trx");
        std::fs::write(&old_path, trx_old).expect("write old trx");
        set_mtime(&old_path, SystemTime::now() - Duration::from_secs(10));

        let since = SystemTime::now();

        let trx_new = r#"<?xml version="1.0" encoding="utf-8"?>
<TestRun><ResultSummary><Counters total="3" executed="3" passed="2" failed="1" /></ResultSummary></TestRun>"#;
        let new_path = trx_dir.join("new.trx");
        std::fs::write(&new_path, trx_new).expect("write new trx");
        set_mtime(&new_path, SystemTime::now() + Duration::from_secs(10));

        let summary =
            parse_trx_files_in_dir(&trx_dir, Some(&TrxRun::after(since))).expect("merged summary");
        assert_eq!(summary.total, 3);
        assert_eq!(summary.failed, 1);
    }

    #[test]
    fn test_parse_trx_files_in_dir_since_handles_uppercase_extension() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let trx_dir = temp_dir.path().join("TestResults");
        std::fs::create_dir_all(&trx_dir).expect("create TestResults");

        let trx = r#"<?xml version="1.0" encoding="utf-8"?>
<TestRun><ResultSummary><Counters total="3" executed="3" passed="2" failed="1" /></ResultSummary></TestRun>"#;
        std::fs::write(trx_dir.join("UPPER.TRX"), trx).expect("write trx");

        let summary = parse_trx_files_in_dir(&trx_dir, None).expect("summary");
        assert_eq!(summary.total, 3);
        assert_eq!(summary.failed, 1);
    }

    #[test]
    fn test_parse_trx_duration_across_offsets_and_bad_bounds() {
        let start = "2026-01-01T10:00:00+01:00";
        for (finish, expected) in [
            ("2026-01-01T09:00:00.250+00:00", Some("250 ms")),
            ("2026-01-01T09:00:00.0009+00:00", None),
            ("2026-01-01T09:00:01.5+00:00", Some("1.5 s")),
            ("2026-01-01T10:00:00+01:00", None),
            ("2026-01-01T08:59:59+00:00", None),
            ("2026-01-01T10:00:01", None),
            ("not a time", None),
        ] {
            assert_eq!(
                parse_trx_duration(start, finish).as_deref(),
                expected,
                "{finish}"
            );
        }
    }
}

#[cfg(test)]
#[path = "coverage_gen/dotnet_trx_coverage_gen.rs"]
mod coverage_gen_src_cmds_dotnet_dotnet_trx;
