//! Parses .trx test result files (Visual Studio XML format) into compact summaries.

use crate::binlog::{FailedTest, TestSummary};
use jiff::Timestamp;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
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

fn parse_trx_times(content: &str) -> Option<(Timestamp, Option<Timestamp>)> {
    let mut reader = xml_reader(content);
    loop {
        match reader.read_event() {
            Ok(Event::Start(e) | Event::Empty(e)) if e.local_name().as_ref() == "Times" => {
                let start = extract_attr_value(&e, "start")?.parse().ok()?;
                let finish = extract_attr_value(&e, "finish")
                    .map(|value| value.parse())
                    .transpose()
                    .ok()?;
                return (!finish.is_some_and(|finish| finish < start)).then_some((start, finish));
            }
            Ok(Event::Eof) | Err(_) => return None,
            _ => {}
        }
    }
}

struct ReportStamp {
    len: u64,
    modified: Option<SystemTime>,
    digest: Option<[u8; 32]>,
}

/// Reports present before dotnet launched, so a report without `<Times>` can be
/// told from one a previous run left behind.
pub(super) struct TrxRun {
    started_at: SystemTime,
    directories: Vec<PathBuf>,
    previous: HashMap<PathBuf, ReportStamp>,
}

impl TrxRun {
    pub(super) fn start<'a>(directories: impl IntoIterator<Item = &'a Path>) -> Self {
        let mut run = Self::after(SystemTime::now());
        for dir in directories.into_iter().filter_map(snapshot_directory) {
            let reports = trx_paths(&dir).filter_map(|path| {
                let canonical = fs::canonicalize(path).ok()?;
                fs::metadata(&canonical)
                    .ok()
                    .filter(fs::Metadata::is_file)
                    .map(|metadata| (canonical, metadata))
            });
            for (canonical, metadata) in reports {
                let stamp = run
                    .previous
                    .entry(canonical.clone())
                    .or_insert(ReportStamp {
                        len: metadata.len(),
                        modified: metadata.modified().ok(),
                        digest: None,
                    });
                if stamp.digest.is_none() {
                    stamp.digest = report_file_digest(&dir, &canonical);
                }
            }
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

    /// A start in the launch second can be rounded down by the logger.
    /// Let the file snapshot decide when the recorded start is ambiguous.
    fn start_is_current(&self, start: Timestamp) -> Option<bool> {
        let Ok(launched) = Timestamp::try_from(self.started_at) else {
            return Some(false);
        };
        if start >= launched {
            Some(true)
        } else if start.as_second() < launched.as_second() {
            Some(false)
        } else {
            None
        }
    }

    /// A snapshot detects rewrites even when the filesystem preserves the
    /// same size and mtime. New files outside known directories use mtime.
    fn current(
        &self,
        path: &Path,
        metadata: &fs::Metadata,
        content: &str,
        recorded_start: Option<Timestamp>,
    ) -> bool {
        let recorded = recorded_start.and_then(|start| self.start_is_current(start));
        if recorded == Some(false) {
            return false;
        }
        let Ok(canonical) = fs::canonicalize(path) else {
            return false;
        };
        let modified = metadata.modified().ok();
        match self.previous.get(&canonical) {
            Some(old) => {
                old.len != metadata.len()
                    || old.modified != modified
                    || old.digest.is_some_and(|digest| {
                        Sha256::digest(content.as_bytes()).as_slice() != digest
                    })
            }
            None => {
                modified.is_some_and(|mtime| mtime >= self.started_at)
                    || (is_trx(&canonical)
                        && self
                            .directories
                            .iter()
                            .any(|dir| canonical.starts_with(dir)))
                    || (recorded == Some(true) && path_has_no_links(path))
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
        trx_paths(dir)
            .filter_map(|path| read_trx_report(&path, Some(self)))
            .max_by_key(|report| report.modified)
            .map(|report| report.summary)
    }
}

fn snapshot_directory(dir: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = fs::canonicalize(dir) {
        return Some(canonical);
    }
    // Anchor missing components before launch so a new symlink cannot move the snapshot.
    let absolute = std::path::absolute(dir).ok()?;
    absolute.ancestors().skip(1).find_map(|ancestor| {
        let parent = fs::canonicalize(ancestor).ok()?;
        Some(parent.join(absolute.strip_prefix(ancestor).ok()?))
    })
}

// Timestamp-only evidence requires a direct path. A link can redirect to a
// report from an earlier run even when its own timestamps predate launch.
fn path_has_no_links(path: &Path) -> bool {
    std::path::absolute(path).is_ok_and(|path| {
        path.ancestors()
            .all(|entry| fs::symlink_metadata(entry).is_ok_and(|metadata| !metadata.is_symlink()))
    })
}

fn report_file_digest(directory: &Path, path: &Path) -> Option<[u8; 32]> {
    // An alias may resolve outside the results directory or to a different file type.
    if !path.starts_with(directory) || !is_trx(path) {
        return None;
    }
    let mut file = fs::File::open(path).ok()?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 8192];
    loop {
        let count = file.read(&mut buffer).ok()?;
        if count == 0 {
            return Some(digest.finalize().into());
        }
        digest.update(&buffer[..count]);
    }
}

fn is_trx(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("trx"))
}

/// Repository and build output never holds the results of the run.
fn is_build_or_vcs_dir(name: &std::ffi::OsStr) -> bool {
    [".git", "bin", "obj"]
        .iter()
        .any(|skipped| name == *skipped)
}

fn trx_paths(dir: &Path) -> impl Iterator<Item = PathBuf> {
    walkdir::WalkDir::new(dir)
        .min_depth(1)
        .into_iter()
        .filter_entry(|entry| {
            !(entry.file_type().is_dir() && is_build_or_vcs_dir(entry.file_name()))
        })
        .flatten()
        .filter(|entry| is_trx(entry.path()))
        .map(walkdir::DirEntry::into_path)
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
    let times = parse_trx_times(&content);
    if run.is_some_and(|run| !run.current(path, &metadata, &content, times.map(|(start, _)| start)))
    {
        return None;
    }
    Some(TrxReport {
        summary: parse_trx_content(&content)?,
        bounds: times.and_then(|(start, finish)| finish.map(|finish| (start, finish))),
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
    for report in distinct_reports(trx_paths(dir), run) {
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
        let metadata = fs::metadata(&report).unwrap();
        fs::remove_file(&report).unwrap();
        assert!(!run.current(&report, &metadata, UNTIMED_TRX, None));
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
        assert_eq!(
            parse_trx_files_in_dir(root.path(), Some(&run))
                .expect("nested report is discovered without a reported path")
                .passed,
            1
        );
        assert_eq!(run.latest_in_dir(root.path()).unwrap().passed, 1);
    }

    #[test]
    fn trx_walk_skips_build_and_repository_directories() {
        let root = crate::core::test_isolation::tempdir();
        for skipped in [".git", "bin", "obj"] {
            for parent in [root.path().to_path_buf(), root.path().join("nested")] {
                let dir = parent.join(skipped);
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("stale.trx"), UNTIMED_TRX).unwrap();
            }
        }
        let kept = root.path().join("nested").join("kept.trx");
        fs::write(&kept, UNTIMED_TRX).unwrap();
        let found: Vec<PathBuf> = trx_paths(root.path()).collect();
        assert_eq!(found, [kept]);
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
        let scratch = tempfile::tempdir_in(".").expect("scratch directory in working directory");
        let missing = Path::new(scratch.path().file_name().unwrap())
            .join("nested")
            .join("TestResults");
        let run = TrxRun::start([missing.as_path()]);

        fs::create_dir_all(&missing).unwrap();
        let current = missing.join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at - Duration::from_secs(2));
        assert_eq!(run.parse_file(&current).unwrap().passed, 1);
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_rejects_old_reports_through_a_new_directory_symlink() {
        let scratch = crate::core::test_isolation::tempdir();
        let separate = scratch.path().join("separate");
        let missing = scratch.path().join("TestResults");
        fs::create_dir(&separate).unwrap();
        let old = separate.join("old.trx");
        let clock_skewed = separate.join("clock-skewed.trx");
        let tick = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::write(&old, UNTIMED_TRX).unwrap();
        fs::write(&clock_skewed, timed_report("2023-11-14T22:13:20.500Z")).unwrap();
        set_mtime(&old, tick);
        set_mtime(&clock_skewed, tick);
        let mut run = TrxRun::start([missing.as_path()]);
        run.started_at = tick + Duration::from_millis(400);

        std::os::unix::fs::symlink(&separate, &missing).unwrap();
        assert!(run.parse_file(&missing.join("old.trx")).is_none());
        assert!(run.parse_file(&missing.join("clock-skewed.trx")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_rejects_an_old_report_through_a_new_link_behind_an_existing_link() {
        let dir = crate::core::test_isolation::tempdir();
        let separate = dir.path().join("separate");
        let watched = dir.path().join("TestResults");
        let missing_target = dir.path().join("pending");
        fs::create_dir(&separate).unwrap();
        let report = separate.join("old.trx");
        let future = Timestamp::try_from(SystemTime::now() + Duration::from_secs(60)).unwrap();
        fs::write(&report, timed_report(&future.to_string())).unwrap();
        std::os::unix::fs::symlink(&missing_target, &watched).unwrap();
        let mut run = TrxRun::start([watched.as_path()]);
        set_mtime(&report, run.started_at - Duration::from_secs(2));
        std::os::unix::fs::symlink(&separate, &missing_target).unwrap();
        // Inode timestamps can lag the wall clock used to record launch.
        let metadata = fs::symlink_metadata(&missing_target).unwrap();
        run.started_at = [metadata.created(), metadata.modified()]
            .into_iter()
            .flatten()
            .max()
            .unwrap()
            + Duration::from_nanos(1);

        assert!(run.parse_file(&watched.join("old.trx")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_accepts_a_current_report_through_a_watched_directory_alias() {
        let dir = crate::core::test_isolation::tempdir();
        let results = dir.path().join("results");
        let alias = dir.path().join("TestResults");
        fs::create_dir(&results).unwrap();
        std::os::unix::fs::symlink(&results, &alias).unwrap();
        let run = TrxRun::start([alias.as_path()]);
        let report = results.join("current.trx");
        fs::write(&report, UNTIMED_TRX).unwrap();
        set_mtime(&report, run.started_at - Duration::from_secs(2));

        assert_eq!(
            run.parse_file(&alias.join("current.trx")).unwrap().passed,
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_requires_freshness_for_a_new_alias_to_a_non_trx_file() {
        let dir = crate::core::test_isolation::tempdir();
        let target = dir.path().join("old.xml");
        let alias = dir.path().join("alias.trx");
        let tick = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::write(&target, UNTIMED_TRX).unwrap();
        set_mtime(&target, tick);
        let run = TrxRun::start([dir.path()]);

        std::os::unix::fs::symlink(&target, &alias).unwrap();
        assert!(run.parse_file(&alias).is_none());
        set_mtime(&target, run.started_at + Duration::from_secs(2));
        assert_eq!(run.parse_file(&alias).unwrap().passed, 1);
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

    #[test]
    fn trx_snapshot_counts_a_rewritten_report_with_unchanged_size_and_mtime() {
        let dir = crate::core::test_isolation::tempdir();
        let report = dir.path().join("report.trx");
        let tick = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::write(&report, UNTIMED_TRX).unwrap();
        set_mtime(&report, tick);
        let old = fs::metadata(&report).unwrap();
        let run = TrxRun::start([dir.path()]);

        fs::write(&report, UNTIMED_TRX.replace("\"1\"", "\"9\"")).unwrap();
        set_mtime(&report, tick);
        let updated = fs::metadata(&report).unwrap();
        assert_eq!(old.len(), updated.len());
        assert_eq!(old.modified().unwrap(), updated.modified().unwrap());
        assert_eq!(run.parse_file(&report).unwrap().passed, 9);
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_keeps_the_digest_when_another_directory_contains_an_alias() {
        let first = crate::core::test_isolation::tempdir();
        let second = crate::core::test_isolation::tempdir();
        let target = first.path().join("report.trx");
        let alias = second.path().join("alias.trx");
        let tick = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::write(&target, UNTIMED_TRX).unwrap();
        set_mtime(&target, tick);
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        let first_then_second = TrxRun::start([first.path(), second.path()]);
        let second_then_first = TrxRun::start([second.path(), first.path()]);

        fs::write(&target, UNTIMED_TRX.replace("\"1\"", "\"9\"")).unwrap();
        set_mtime(&target, tick);
        for run in [first_then_second, second_then_first] {
            assert_eq!(run.parse_file(&alias).unwrap().passed, 9);
        }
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
        let report = fs::canonicalize(dir.path()).unwrap().join("report.trx");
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
    fn trx_freshness_uses_start_time_without_finish() {
        let dir = crate::core::test_isolation::tempdir();
        let report = fs::canonicalize(dir.path()).unwrap().join("report.trx");
        let tick = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let run = TrxRun::after(tick + Duration::from_millis(100));
        for (start, mtime, expected) in [
            ("2023-11-14T22:13:20.200Z", tick, Some(1)),
            (
                "2023-11-14T22:13:19.900Z",
                tick + Duration::from_secs(1),
                None,
            ),
        ] {
            let trx = format!(
                r#"<TestRun><Times start="{start}"/><Counters total="1" passed="1"/></TestRun>"#
            );
            fs::write(&report, trx).unwrap();
            set_mtime(&report, mtime);
            let summary = run.parse_file(&report);
            assert_eq!(summary.as_ref().map(|result| result.total), expected);
            assert!(summary.and_then(|result| result.duration_text).is_none());
        }
    }

    #[test]
    fn trx_freshness_rejects_a_launch_outside_the_timestamp_range() {
        let start = Timestamp::MAX;
        let started_at = SystemTime::UNIX_EPOCH
            + Duration::from_secs(u64::try_from(start.as_second()).unwrap() + 1);
        assert_eq!(
            TrxRun::after(started_at).start_is_current(start),
            Some(false)
        );
    }

    #[test]
    fn trx_start_in_the_launch_second_uses_snapshot_freshness() {
        let dir = crate::core::test_isolation::tempdir();
        let report = dir.path().join("report.trx");
        let previous = dir.path().join("previous.trx");
        let clock_skewed = dir.path().join("clock-skewed.trx");
        let tick = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        fs::write(&previous, timed_report("2023-11-14T22:13:20.250Z")).unwrap();
        fs::write(&clock_skewed, timed_report("2023-11-14T22:13:20.500Z")).unwrap();
        set_mtime(&previous, tick + Duration::from_secs(1));
        set_mtime(&clock_skewed, tick + Duration::from_secs(1));
        let mut run = TrxRun::start([dir.path()]);
        run.started_at = tick + Duration::from_millis(400);

        fs::write(&report, timed_report("2023-11-14T22:13:20Z")).expect("write TRX fixture");
        set_mtime(&report, tick);
        assert_eq!(run.parse_file(&report).map(|result| result.total), Some(3));
        assert!(run.parse_file(&previous).is_none());
        assert!(run.parse_file(&clock_skewed).is_none());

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
    fn test_parse_trx_content_keeps_counts_with_an_invalid_finish_time() {
        let trx = r#"<TestRun><Times start="2026-02-21T12:57:27Z" finish="invalid"/><Counters total="1" passed="1"/></TestRun>"#;
        assert!(parse_trx_times(trx).is_none());
        let summary = parse_trx_content(trx).expect("valid counters");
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
    fn test_parse_trx_times_reads_past_a_bare_ampersand() {
        let trx = r#"<TestRun name="Tom & Jerry"><Description>A & B</Description>
<Times start="2026-01-01T10:00:00+00:00" finish="2026-01-01T10:00:02+00:00" />
</TestRun>"#;

        let (start, finish) = parse_trx_times(trx).expect("recorded times");
        assert_eq!(finish.unwrap().duration_since(start).as_secs(), 2);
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
        fs::create_dir(&report).unwrap();
        let run = TrxRun::start([parent.path()]);

        assert!(run.previous.is_empty());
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
