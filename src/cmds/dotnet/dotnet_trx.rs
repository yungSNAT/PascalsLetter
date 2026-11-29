//! Parses .trx test result files (Visual Studio XML format) into compact summaries.

use crate::binlog::{FailedTest, TestSummary};
use jiff::Timestamp;
use quick_xml::Reader;
use quick_xml::events::{BytesStart, Event};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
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

pub(super) struct TrxRun {
    started_at: SystemTime,
    previous: Vec<TrxDirectory>,
}

struct TrxDirectory {
    path: PathBuf,
    configured_paths: Vec<TrxRoute>,
    reports: Option<TrxSnapshot>,
}

struct TrxRoute {
    path: PathBuf,
    entries: Vec<TrxRouteEntry>,
}

struct TrxRouteEntry {
    name: PathBuf,
    anchor: PathBuf,
    starting_target: PathBuf,
}

#[derive(Default)]
struct TrxSnapshot {
    targets: HashMap<PathBuf, Option<[u8; 32]>>,
    aliases: HashMap<PathBuf, Option<[u8; 32]>>,
    unavailable: Vec<PathBuf>,
}

struct TrxReport {
    summary: TestSummary,
    bounds: Option<(Timestamp, Timestamp)>,
    modified: Option<SystemTime>,
}

impl TrxRun {
    pub(super) fn start<'a>(directories: impl IntoIterator<Item = &'a Path>) -> Self {
        let mut previous: Vec<TrxDirectory> = Vec::new();
        for dir in directories {
            let configured = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
            let entry = directory_entry_location(&configured);
            let canonical = fs::canonicalize(&configured).ok();
            let mut entries = Vec::new();
            let expected = project_directory(&configured, &mut entries);
            let path = canonical
                .as_ref()
                .or(expected.as_ref())
                .unwrap_or(&entry)
                .clone();
            entries.push(TrxRouteEntry {
                name: entry.clone(),
                anchor: entry,
                starting_target: path.clone(),
            });
            let route = TrxRoute {
                entries,
                path: configured,
            };
            if let Some(record) = previous.iter_mut().find(|record| record.path == path) {
                record.configured_paths.push(route);
                continue;
            }
            let reports = if canonical.is_some() {
                snapshot(&path)
            } else if expected.is_some() {
                snapshot(&route.path).and_then(|reports| {
                    if path == route.path {
                        Some(reports)
                    } else {
                        snapshot(&path)
                    }
                })
            } else {
                None
            };
            previous.push(TrxDirectory {
                path,
                configured_paths: vec![route],
                reports,
            });
        }
        Self {
            started_at: SystemTime::now(),
            previous,
        }
    }

    #[cfg(test)]
    pub(super) fn after(started_at: SystemTime) -> Self {
        Self {
            started_at,
            previous: Vec::new(),
        }
    }

    fn changed(&self, path: &Path, content: &str) -> Option<bool> {
        let Ok(canonical) = fs::canonicalize(path) else {
            return Some(false);
        };
        let parent = canonical.parent()?;
        let reported_dir = path
            .parent()
            .map(|dir| std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf()));
        let mut reported_locations = HashSet::new();
        let mut reported_routes = Vec::new();
        if let Some(dir) = reported_dir.as_deref() {
            for ancestor in dir.ancestors() {
                let entry = directory_entry_location(ancestor);
                if let Ok(suffix) = dir.strip_prefix(ancestor) {
                    reported_routes.push(entry.join(suffix));
                }
                reported_locations.insert(entry);
            }
        }
        let reported_parent = reported_dir
            .as_deref()
            .map(|dir| fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf()));
        let reported_entry = reported_parent
            .as_deref()
            .zip(path.file_name())
            .map(|(dir, name)| dir.join(name));
        let under = |dir: &Path| {
            canonical.starts_with(dir)
                || reported_parent
                    .as_ref()
                    .is_some_and(|path| path.starts_with(dir))
        };
        let mut known_location = false;
        let mut unavailable_location = false;
        let mut recorded_target = false;
        let mut rejected_entry = false;
        let mut retargeted = Vec::new();
        let mut stable_routes = Vec::new();
        let mut current: Option<[u8; 32]> = None;
        let mut rejects = |previous: &Option<[u8; 32]>| {
            previous.as_ref().is_none_or(|old| {
                *old == *current.get_or_insert_with(|| Sha256::digest(content).into())
            })
        };
        for directory in &self.previous {
            let mut through_stable_entry = reported_locations.contains(&directory.path);
            for configured in &directory.configured_paths {
                if configured.entries.iter().any(|entry| {
                    (reported_locations.contains(&entry.anchor)
                        || reported_routes
                            .iter()
                            .any(|name| name.starts_with(&entry.name)))
                        && fs::canonicalize(&entry.anchor)
                            .is_ok_and(|now| now != entry.starting_target)
                }) {
                    return Some(false);
                }
                // Use the snapshot's projection when the configured spelling still has a gap.
                let Some(resolved) = fs::canonicalize(&configured.path)
                    .ok()
                    .or_else(|| project_directory(&configured.path, &mut Vec::new()))
                else {
                    continue;
                };
                let direct_path = reported_dir
                    .as_deref()
                    .is_some_and(|dir| dir.starts_with(&configured.path));
                if resolved == directory.path {
                    through_stable_entry |= direct_path
                        || configured
                            .entries
                            .iter()
                            .any(|entry| reported_locations.contains(&entry.name));
                } else if direct_path {
                    return Some(false);
                } else if under(&resolved) {
                    retargeted.push(resolved);
                }
            }
            let Some(reports) = &directory.reports else {
                unavailable_location |= under(&directory.path);
                continue;
            };
            let stable_route = through_stable_entry && under(&directory.path);
            if stable_route {
                stable_routes.push(directory.path.clone());
            }
            if reports.unavailable.iter().any(|dir| under(dir)) {
                unavailable_location = true;
            } else if is_trx(&canonical) {
                known_location |= parent == directory.path
                    || (stable_route
                        && parent.starts_with(&directory.path)
                        && parent
                            .ancestors()
                            .take_while(|entry| *entry != directory.path)
                            .all(|entry| reported_locations.contains(entry)));
            }
            if let Some(previous) = reports.targets.get(&canonical) {
                if rejects(previous) {
                    return Some(false);
                }
                recorded_target = true;
            }
            rejected_entry |= [reported_entry.as_deref(), Some(path)]
                .into_iter()
                .flatten()
                .filter_map(|entry| {
                    reports
                        .aliases
                        .get(entry)
                        .or_else(|| reports.targets.get(entry))
                })
                .any(&mut rejects);
        }
        // A stable ancestor authorises the entry only if the logger walked every
        // intervening directory entry on its way to the retargeted destination.
        if retargeted.iter().any(|destination| {
            !stable_routes.iter().any(|route| {
                route.starts_with(destination)
                    || (destination.starts_with(route)
                        && destination
                            .ancestors()
                            .take_while(|entry| *entry != route)
                            .all(|entry| reported_locations.contains(entry)))
            })
        }) {
            return Some(false);
        }
        // A recorded physical target supplies the evidence after its alias moves.
        if rejected_entry && !recorded_target {
            return Some(false);
        }
        if unavailable_location && !(known_location || recorded_target) {
            return Some(false);
        }
        (known_location || recorded_target).then_some(true)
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

fn directory_entry_location(path: &Path) -> PathBuf {
    // Resolve the nearest existing parent whilst retaining the directory entry
    // and any unresolved suffix. Those identify the path the logger named.
    path.ancestors()
        .skip(1)
        .find_map(|ancestor| {
            let parent = fs::canonicalize(ancestor).ok()?;
            let suffix = path.strip_prefix(ancestor).ok()?;
            Some(parent.join(suffix))
        })
        .unwrap_or_else(|| path.to_path_buf())
}

fn project_directory(path: &Path, redirects: &mut Vec<TrxRouteEntry>) -> Option<PathBuf> {
    // Record each redirect even if a missing component makes the rest of the
    // configured route unavailable. Resolve a link before applying `..`.
    let mut expected = PathBuf::new();
    let mut parts = path.components();
    while let Some(part) = parts.next() {
        if part == Component::ParentDir {
            expected.pop();
            continue;
        }
        expected.push(part);
        if part == Component::RootDir {
            if let Ok(root) = fs::canonicalize(&expected) {
                expected = root;
            }
            continue;
        }
        if !matches!(part, Component::Normal(_)) {
            continue;
        }
        match fs::canonicalize(&expected) {
            Ok(directory) if directory.is_dir() => {
                if directory != expected {
                    redirects.push(TrxRouteEntry {
                        name: expected.join(parts.as_path()),
                        anchor: expected,
                        starting_target: directory.clone(),
                    });
                }
                expected = directory;
            }
            Err(error)
                if error.kind() == ErrorKind::NotFound
                    && fs::symlink_metadata(&expected)
                        .is_err_and(|entry| entry.kind() == ErrorKind::NotFound) => {}
            _ => return None,
        }
    }
    expected.is_absolute().then_some(expected)
}

fn snapshot(dir: &Path) -> Option<TrxSnapshot> {
    let mut reports = TrxSnapshot::default();
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Some(reports),
        _ => return None,
    }
    // Walk the physical directory only. Configured directory links are handled
    // by the caller before this scan.
    for entry in walkdir::WalkDir::new(dir)
        .follow_root_links(false)
        .min_depth(1)
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                let unavailable = error.path().unwrap_or(dir);
                if unavailable == dir {
                    return None;
                }
                reports.unavailable.push(unavailable.to_path_buf());
                continue;
            }
        };
        let path = entry.into_path();
        if is_trx(&path) {
            if let Ok(canonical) = fs::canonicalize(&path) {
                let alias = path != canonical;
                let previous = *reports
                    .targets
                    .entry(canonical)
                    .or_insert_with_key(|path| fingerprint(path));
                if alias {
                    reports.aliases.insert(path, previous);
                }
            } else {
                reports.aliases.insert(path, None);
            }
        }
    }
    Some(reports)
}

fn fingerprint(path: &Path) -> Option<[u8; 32]> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    const CHUNK_SIZE: usize = 8192;
    let mut file = fs::File::open(path).ok()?;
    let mut hash = Sha256::new();
    let mut buffer = Vec::with_capacity(CHUNK_SIZE);
    while file
        .by_ref()
        .take(CHUNK_SIZE as u64)
        .read_to_end(&mut buffer)
        .ok()?
        > 0
    {
        hash.update(&buffer);
        buffer.clear();
    }
    Some(hash.finalize().into())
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
        let current = if let Some((start, _)) = bounds {
            Timestamp::try_from(run.started_at).is_ok_and(|at| start >= at)
        } else {
            // A logger can announce paths outside the directories known before launch.
            run.changed(path, &content)
                .unwrap_or_else(|| modified.is_some_and(|mtime| mtime >= run.started_at))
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

    #[test]
    fn trx_snapshot_rejects_a_report_removed_after_reading() {
        let directory = crate::core::test_isolation::tempdir();
        let report = directory.path().join("example.trx");
        fs::write(&report, UNTIMED_TRX).unwrap();
        let run = TrxRun::start([directory.path()]);
        let content = fs::read_to_string(&report).unwrap();
        fs::remove_file(&report).unwrap();
        assert_eq!(run.changed(&report, &content), Some(false));
    }

    #[test]
    fn trx_snapshot_unavailable_directory_rejects_only_its_own_untimed_reports() {
        let scratch = crate::core::test_isolation::tempdir();
        let directory = scratch.path().join("TestResults");
        fs::write(&directory, "not a directory").unwrap();
        let run = TrxRun::start([directory.as_path()]);
        fs::remove_file(&directory).unwrap();
        fs::create_dir(&directory).unwrap();
        let report = directory.join("example.trx");
        fs::write(&report, UNTIMED_TRX).unwrap();
        set_mtime(&report, run.started_at + Duration::from_secs(2));
        assert!(run.parse_file(&report).is_none());

        let external = scratch.path().join("external.trx");
        fs::write(&external, UNTIMED_TRX).unwrap();
        set_mtime(&external, run.started_at + Duration::from_secs(2));
        assert_eq!(run.parse_file(&external).unwrap().passed, 1);
    }

    #[test]
    fn trx_snapshot_unavailable_fingerprint_does_not_admit_a_recent_untimed_report() {
        let directory = crate::core::test_isolation::tempdir();
        let report = directory.path().join("example.trx");
        fs::create_dir(&report).unwrap();
        let run = TrxRun::start([directory.path()]);
        fs::remove_dir(&report).unwrap();
        fs::write(&report, UNTIMED_TRX).unwrap();
        set_mtime(&report, run.started_at + Duration::from_secs(2));
        assert!(run.parse_file(&report).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_keeps_distinct_reports_with_the_same_basename() {
        let directory = crate::core::test_isolation::tempdir();
        let external = crate::core::test_isolation::tempdir();
        let report = directory.path().join("report.trx");
        let other = external.path().join("report.trx");
        let padding = " ".repeat(10_000);
        fs::write(&report, format!("{padding}{UNTIMED_TRX}")).unwrap();
        fs::write(directory.path().join("unrelated.xml"), UNTIMED_TRX).unwrap();
        let revised = r#"<TestRun><Counters total="2" passed="2"/></TestRun>"#;
        fs::write(&other, revised).unwrap();
        std::os::unix::fs::symlink(&other, directory.path().join("other.trx")).unwrap();
        let dangling = directory.path().join("dangling.trx");
        std::os::unix::fs::symlink(external.path().join("missing.trx"), &dangling).unwrap();

        let run = TrxRun::start([directory.path()]);
        let snapshot = run.previous[0].reports.as_ref().unwrap();
        assert_eq!(snapshot.targets.len(), 2);
        assert_eq!(snapshot.aliases.len(), 2);
        assert!(run.parse_file(&dangling).is_none());
        assert!(run.parse_file(&report).is_none());

        // The revised counters start beyond the first fingerprint buffer.
        fs::write(&report, format!("{padding}{revised}")).unwrap();
        assert_eq!(run.parse_file(&report).unwrap().passed, 2);
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_uses_recorded_fingerprints_for_linked_reports() {
        let directory = crate::core::test_isolation::tempdir();
        let external = crate::core::test_isolation::tempdir();
        let target = external.path().join("report.trx");
        let alias = directory.path().join("alias.trx");
        fs::write(&target, UNTIMED_TRX).unwrap();
        std::os::unix::fs::symlink(&target, &alias).unwrap();

        let run = TrxRun::start([directory.path()]);
        let passed = |path: &Path| run.parse_file(path).map(|result| result.passed);
        set_mtime(&target, run.started_at + Duration::from_secs(2));
        let unchanged = [passed(&alias), passed(&target)];

        let revised = r#"<TestRun><Counters total="2" passed="2"/></TestRun>"#;
        fs::write(&target, revised).unwrap();
        set_mtime(&target, run.started_at - Duration::from_secs(10));
        let rewritten = [passed(&alias), passed(&target)];
        assert_eq!((unchanged, rewritten), ([None, None], [Some(2), Some(2)]));
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_rejects_an_untimed_link_that_was_unavailable() {
        let directory = crate::core::test_isolation::tempdir();
        let external = crate::core::test_isolation::tempdir();
        let target = external.path().join("new-target.trx");
        let alias = directory.path().join("alias.trx");
        std::os::unix::fs::symlink(&target, &alias).unwrap();

        let run = TrxRun::start([directory.path()]);
        fs::write(&target, UNTIMED_TRX).unwrap();
        set_mtime(&target, run.started_at + Duration::from_secs(2));
        assert!(run.parse_file(&alias).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_rejects_retargeted_untimed_link_with_matching_content() {
        let directory = crate::core::test_isolation::tempdir();
        let external = crate::core::test_isolation::tempdir();
        let original = external.path().join("original.trx");
        let stale = external.path().join("stale.trx");
        let alias = directory.path().join("alias.trx");
        for path in [&original, &stale] {
            fs::write(path, UNTIMED_TRX).unwrap();
        }
        set_mtime(&stale, SystemTime::now() - Duration::from_secs(20));
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        let run = TrxRun::start([directory.path()]);

        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&stale, &alias).unwrap();
        assert!(run.parse_file(&alias).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_rejects_reports_reached_through_a_newly_resolved_directory() {
        let directory = crate::core::test_isolation::tempdir();
        let existing = directory.path().join("existing");
        let target = directory.path().join("target");
        let alias = directory.path().join("TestResults");
        fs::create_dir(&existing).unwrap();
        let report = existing.join("stale.trx");
        fs::write(&report, UNTIMED_TRX).unwrap();
        set_mtime(&report, SystemTime::now() - Duration::from_secs(20));
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        let run = TrxRun::start([alias.as_path()]);

        fs::rename(&existing, &target).unwrap();
        assert!(run.parse_file(&alias.join("stale.trx")).is_none());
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

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_rejects_a_retargeted_results_directory() {
        let original = crate::core::test_isolation::tempdir();
        let replacement = crate::core::test_isolation::tempdir();
        let scratch = crate::core::test_isolation::tempdir();
        let alias = scratch.path().join("TestResults");
        let stale = replacement.path().join("stale.trx");
        fs::write(&stale, UNTIMED_TRX).unwrap();
        std::os::unix::fs::symlink(original.path(), &alias).unwrap();
        let run = TrxRun::start([original.path(), alias.as_path()]);
        let independently_known = TrxRun::start([alias.as_path(), replacement.path()]);
        assert_eq!(run.previous.len(), 1);

        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(replacement.path(), &alias).unwrap();
        set_mtime(&stale, run.started_at + Duration::from_secs(2));
        assert!(run.parse_file(&alias.join("stale.trx")).is_none());
        assert!(run.parse_file(&stale).is_none());

        let current = replacement.path().join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(
            &current,
            independently_known.started_at - Duration::from_secs(2),
        );
        assert!(
            independently_known
                .parse_file(&alias.join("current.trx"))
                .is_none()
        );
        let intermediate = scratch.path().join("nested");
        fs::create_dir(&intermediate).unwrap();
        let alternate_alias = intermediate.join("../TestResults/current.trx");
        assert!(independently_known.parse_file(&alternate_alias).is_none());
        assert_eq!(independently_known.parse_file(&current).unwrap().passed, 1);
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_rejects_nested_results_through_a_retargeted_directory() {
        let scratch = crate::core::test_isolation::tempdir();
        let original = scratch.path().join("original");
        let replacement = scratch.path().join("replacement");
        let alias = scratch.path().join("results");
        fs::create_dir(&original).unwrap();
        fs::create_dir_all(replacement.join("nested")).unwrap();
        let stale = replacement.join("nested/stale.trx");
        fs::write(&stale, UNTIMED_TRX).unwrap();
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        let run = TrxRun::start([alias.as_path()]);

        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&replacement, &alias).unwrap();
        set_mtime(&stale, run.started_at + Duration::from_secs(2));
        assert!(run.parse_file(&alias.join("nested/stale.trx")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_rejects_a_retargeted_route_that_leaves_the_destination() {
        let scratch = crate::core::test_isolation::tempdir();
        let original = scratch.path().join("original");
        let replacement = scratch.path().join("replacement");
        let external = scratch.path().join("external");
        let alias = scratch.path().join("results");
        for dir in [&original, &replacement, &external] {
            fs::create_dir(dir).unwrap();
        }
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        let run = TrxRun::start([alias.as_path()]);

        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&replacement, &alias).unwrap();
        std::os::unix::fs::symlink(&external, replacement.join("nested")).unwrap();
        let current = external.join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at + Duration::from_secs(2));
        assert!(run.parse_file(&alias.join("nested/current.trx")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_requires_freshness_for_new_links_to_external_reports() {
        let scratch = crate::core::test_isolation::tempdir();
        let results = scratch.path().join("results");
        fs::create_dir(&results).unwrap();
        let external = scratch.path().join("external.trx");
        fs::write(&external, UNTIMED_TRX).unwrap();
        let run = TrxRun::start([results.as_path()]);
        set_mtime(&external, run.started_at - Duration::from_secs(2));

        let alias = results.join("alias.trx");
        std::os::unix::fs::symlink(&external, &alias).unwrap();
        assert!(run.parse_file(&alias).is_none());

        set_mtime(&external, run.started_at + Duration::from_secs(2));
        assert_eq!(run.parse_file(&alias).unwrap().passed, 1);
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_checks_the_target_of_an_existing_link_for_freshness() {
        let scratch = crate::core::test_isolation::tempdir();
        let results = scratch.path().join("results");
        fs::create_dir(&results).unwrap();
        let first = scratch.path().join("first.trx");
        let second = scratch.path().join("second.trx");
        fs::write(&first, UNTIMED_TRX).unwrap();
        fs::write(&second, UNTIMED_TRX.replace('1', "2")).unwrap();
        let alias = results.join("alias.trx");
        std::os::unix::fs::symlink(&first, &alias).unwrap();
        let run = TrxRun::start([results.as_path()]);
        set_mtime(&second, run.started_at - Duration::from_secs(2));

        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&second, &alias).unwrap();
        assert!(run.parse_file(&alias).is_none());

        set_mtime(&second, run.started_at + Duration::from_secs(2));
        assert_eq!(run.parse_file(&alias).unwrap().passed, 2);
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_uses_the_independently_recorded_target_after_an_alias_moves() {
        let results = crate::core::test_isolation::tempdir();
        let targets = crate::core::test_isolation::tempdir();
        let original = targets.path().join("original.trx");
        let current = targets.path().join("current.trx");
        let revised = UNTIMED_TRX.replace('1', "2");
        fs::write(&original, UNTIMED_TRX).unwrap();
        fs::write(&current, &revised).unwrap();
        let alias = results.path().join("alias.trx");
        let dangling = results.path().join("dangling.trx");
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        std::os::unix::fs::symlink(targets.path().join("missing.trx"), &dangling).unwrap();
        let run = TrxRun::start([results.path(), targets.path()]);

        for path in [&alias, &dangling] {
            fs::remove_file(path).unwrap();
            std::os::unix::fs::symlink(&current, path).unwrap();
        }
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at - Duration::from_secs(2));
        assert_eq!(run.parse_file(&alias).unwrap().passed, 1);
        assert_eq!(run.parse_file(&dangling).unwrap().passed, 1);

        fs::write(&current, revised).unwrap();
        set_mtime(&current, run.started_at + Duration::from_secs(2));
        assert!(run.parse_file(&alias).is_none());
        assert!(run.parse_file(&dangling).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_requires_freshness_for_unobserved_targets_in_results() {
        let results = crate::core::test_isolation::tempdir();
        let unobserved = results.path().join("old.xml");
        fs::write(&unobserved, UNTIMED_TRX).unwrap();
        let run = TrxRun::start([results.path()]);
        set_mtime(&unobserved, run.started_at - Duration::from_secs(2));

        let alias = results.path().join("alias.trx");
        std::os::unix::fs::symlink(&unobserved, &alias).unwrap();
        assert!(run.parse_file(&alias).is_none());
        set_mtime(&unobserved, run.started_at + Duration::from_secs(2));
        assert_eq!(run.parse_file(&alias).unwrap().passed, 1);
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_rejects_a_missing_directory_replaced_with_a_link() {
        let root = crate::core::test_isolation::tempdir();
        let target = crate::core::test_isolation::tempdir();
        let alias = root.path().join("results");
        let stale = target.path().join("stale.trx");
        fs::write(&stale, UNTIMED_TRX).unwrap();
        let run = TrxRun::start([alias.as_path()]);
        set_mtime(&stale, run.started_at - Duration::from_secs(2));

        std::os::unix::fs::symlink(target.path(), &alias).unwrap();
        assert!(run.parse_file(&alias.join("stale.trx")).is_none());
        assert!(run.parse_file(&stale).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_does_not_let_a_dangling_alias_veto_a_stable_directory() {
        let root = crate::core::test_isolation::tempdir();
        let stable = crate::core::test_isolation::tempdir();
        let alias = root.path().join("results");
        std::os::unix::fs::symlink(root.path().join("missing"), &alias).unwrap();
        let run = TrxRun::start([alias.as_path(), stable.path()]);

        let current = stable.path().join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at - Duration::from_secs(2));
        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(stable.path(), &alias).unwrap();

        assert!(run.parse_file(&alias.join("current.trx")).is_none());
        assert_eq!(run.parse_file(&current).unwrap().passed, 1);
        fs::create_dir(stable.path().join("nested")).unwrap();
        assert_eq!(
            run.parse_file(&stable.path().join("nested/../current.trx"))
                .unwrap()
                .passed,
            1
        );
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_accepts_nested_reports_through_a_stable_results_directory() {
        let scratch = crate::core::test_isolation::tempdir();
        let original = scratch.path().join("original");
        let stable = scratch.path().join("stable");
        let alias = scratch.path().join("results");
        let alternate = scratch.path().join("other");
        fs::create_dir(&original).unwrap();
        fs::create_dir(&stable).unwrap();
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        let run = TrxRun::start([alias.as_path(), stable.as_path(), scratch.path()]);

        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&stable, &alias).unwrap();
        std::os::unix::fs::symlink(&stable, &alternate).unwrap();
        fs::create_dir(stable.join("nested")).unwrap();
        let current = stable.join("nested/current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at - Duration::from_secs(2));

        assert_eq!(run.parse_file(&current).unwrap().passed, 1);
        assert!(run.parse_file(&alias.join("nested/current.trx")).is_none());
        assert!(
            run.parse_file(&alternate.join("nested/current.trx"))
                .is_none()
        );

        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(stable.join("nested"), &alias).unwrap();
        assert_eq!(run.parse_file(&current).unwrap().passed, 1);
        assert!(run.parse_file(&alias.join("current.trx")).is_none());
        assert!(
            run.parse_file(&alternate.join("nested/current.trx"))
                .is_none()
        );
    }

    #[test]
    fn trx_snapshot_rejects_touched_nested_reports() {
        let root = crate::core::test_isolation::tempdir();
        let nested = root.path().join("nested");
        fs::create_dir(&nested).unwrap();
        let stale = nested.join("stale.trx");
        fs::write(&stale, UNTIMED_TRX).unwrap();
        let run = TrxRun::start([root.path()]);

        set_mtime(&stale, run.started_at + Duration::from_secs(2));
        assert!(run.parse_file(&stale).is_none());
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

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_accepts_a_new_nested_report_at_the_projected_directory() {
        let root = crate::core::test_isolation::tempdir();
        let nested = root.path().join("results/nested");
        fs::create_dir_all(&nested).unwrap();
        let configured = root.path().join("missing/../results");
        let run = TrxRun::start([configured.as_path()]);

        let current = nested.join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at - Duration::from_secs(2));
        assert_eq!(run.parse_file(&current).unwrap().passed, 1);
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_keeps_a_projected_route_independent_of_a_moved_alias() {
        let root = crate::core::test_isolation::tempdir();
        let stable = root.path().join("stable");
        let original = root.path().join("original");
        let alias = root.path().join("TestResults");
        let stable_link = root.path().join("stable-link");
        fs::create_dir_all(stable.join("nested")).unwrap();
        fs::create_dir(&original).unwrap();
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        std::os::unix::fs::symlink(&stable, &stable_link).unwrap();
        let configured = root.path().join("missing/../stable");
        let linked = root.path().join("missing/../stable-link");
        let rewritten = stable.join("nested/rewritten.trx");
        fs::write(&rewritten, UNTIMED_TRX).unwrap();
        let direct = TrxRun::start([configured.as_path(), alias.as_path()]);
        let projected = TrxRun::start([linked.as_path(), alias.as_path()]);

        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&stable, &alias).unwrap();
        let current = stable.join("nested/current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        fs::write(
            &rewritten,
            r#"<TestRun><Counters total="2" passed="2"/></TestRun>"#,
        )
        .unwrap();
        for path in [&current, &rewritten] {
            set_mtime(path, direct.started_at - Duration::from_secs(2));
        }

        let passed = |run: &TrxRun, path: &Path| run.parse_file(path).map(|report| report.passed);
        for run in [&direct, &projected] {
            assert_eq!(
                [passed(run, &current), passed(run, &rewritten)],
                [Some(1), Some(2)]
            );
            assert_eq!(passed(run, &alias.join("nested/current.trx")), None);
            assert_eq!(passed(run, &alias.join("nested/rewritten.trx")), None);
        }
        assert_eq!(
            [
                passed(&projected, &stable_link.join("nested/current.trx")),
                passed(&projected, &stable_link.join("nested/rewritten.trx")),
            ],
            [Some(1), Some(2)]
        );
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_rejects_an_unverified_retargeted_projected_destination() {
        let root = crate::core::test_isolation::tempdir();
        let original = root.path().join("original");
        let replacement = root.path().join("replacement");
        let link = root.path().join("link");
        fs::create_dir_all(original.join("results")).unwrap();
        fs::create_dir_all(replacement.join("results")).unwrap();
        std::os::unix::fs::symlink(&original, &link).unwrap();
        let stale = replacement.join("results/stale.trx");
        fs::write(
            &stale,
            r#"<TestRun><Counters total="9" passed="9"/></TestRun>"#,
        )
        .unwrap();
        let configured = link.join("missing/../results");
        let run = TrxRun::start([configured.as_path()]);

        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(&replacement, &link).unwrap();
        set_mtime(&stale, run.started_at + Duration::from_secs(2));

        assert_eq!(run.parse_file(&stale).map(|report| report.passed), None);
        assert!(run.parse_file(&link.join("results/stale.trx")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_accepts_a_new_directory_below_an_unchanged_alias() {
        let root = crate::core::test_isolation::tempdir();
        let target = crate::core::test_isolation::tempdir();
        let alias = root.path().join("linked-root");
        std::os::unix::fs::symlink(target.path(), &alias).unwrap();
        let configured = alias.join("nested/results");
        let run = TrxRun::start([configured.as_path()]);

        fs::create_dir_all(&configured).unwrap();
        let current = configured.join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at - Duration::from_secs(2));
        assert_eq!(run.parse_file(&current).unwrap().passed, 1);
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_keeps_the_baseline_for_paths_through_a_missing_parent_component() {
        let root = crate::core::test_isolation::tempdir();
        let target = crate::core::test_isolation::tempdir();
        let alias = root.path().join("linked-root");
        std::os::unix::fs::symlink(target.path(), &alias).unwrap();
        let results = target.path().join("results");
        fs::create_dir(&results).unwrap();
        let stale = results.join("stale.trx");
        fs::write(&stale, UNTIMED_TRX).unwrap();
        let configured = alias.join("missing/../results");
        let run = TrxRun::start([configured.as_path()]);

        fs::create_dir(alias.join("missing")).unwrap();
        let current = configured.join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at - Duration::from_secs(2));
        assert_eq!(run.parse_file(&current).unwrap().passed, 1);
        set_mtime(&stale, run.started_at + Duration::from_secs(2));
        assert!(run.parse_file(&configured.join("stale.trx")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_keeps_an_independent_route_beside_an_unresolved_alias() {
        let root = crate::core::test_isolation::tempdir();
        let original = root.path().join("original");
        let stable = root.path().join("stable");
        let nested = stable.join("nested");
        let alias = root.path().join("alias");
        fs::create_dir_all(original.join("results")).unwrap();
        fs::create_dir_all(nested.join("results")).unwrap();
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        let configured = alias.join("missing/../results");
        let run = TrxRun::start([configured.as_path(), stable.as_path()]);

        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&nested, &alias).unwrap();
        fs::create_dir(nested.join("missing")).unwrap();
        let report = nested.join("results/current.trx");
        fs::write(&report, UNTIMED_TRX).unwrap();
        set_mtime(&report, run.started_at + Duration::from_secs(2));

        assert_eq!(run.parse_file(&report).unwrap().passed, 1);
        assert!(run.parse_file(&configured.join("current.trx")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_follows_links_before_parent_components_in_the_expected_route() {
        let root = crate::core::test_isolation::tempdir();
        let original = root.path().join("original");
        let physical = root.path().join("physical");
        let unrelated = original.join("results");
        let results = physical.join("results");
        fs::create_dir_all(&unrelated).unwrap();
        fs::create_dir_all(&results).unwrap();
        fs::create_dir(physical.join("nested")).unwrap();
        std::os::unix::fs::symlink(physical.join("nested"), original.join("link")).unwrap();
        let configured = original.join("missing/../link/../results");
        let prior = results.join("prior.trx");
        fs::write(&prior, UNTIMED_TRX).unwrap();
        let run = TrxRun::start([configured.as_path()]);

        fs::create_dir(original.join("missing")).unwrap();
        let alias = root.path().join("alias");
        std::os::unix::fs::symlink(&unrelated, &alias).unwrap();
        let stale = alias.join("stale.trx");
        fs::write(&stale, UNTIMED_TRX).unwrap();
        set_mtime(&stale, run.started_at - Duration::from_secs(2));
        assert!(run.parse_file(&stale).is_none());

        let current = results.join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at - Duration::from_secs(2));
        assert_eq!(
            run.parse_file(&configured.join("current.trx"))
                .unwrap()
                .passed,
            1
        );
        set_mtime(&prior, run.started_at + Duration::from_secs(2));
        assert!(run.parse_file(&configured.join("prior.trx")).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_rejects_an_alternate_spelling_of_a_moved_unresolved_alias() {
        let root = crate::core::test_isolation::tempdir();
        let original = root.path().join("original");
        let replacement = root.path().join("replacement");
        let results = replacement.join("results");
        let alias = root.path().join("alias");
        fs::create_dir_all(original.join("results")).unwrap();
        fs::create_dir_all(&results).unwrap();
        fs::create_dir(root.path().join("detour")).unwrap();
        std::os::unix::fs::symlink(&original, &alias).unwrap();
        let configured = alias.join("missing/../results");
        let run = TrxRun::start([configured.as_path(), results.as_path()]);

        fs::remove_file(&alias).unwrap();
        std::os::unix::fs::symlink(&replacement, &alias).unwrap();
        fs::create_dir(replacement.join("missing")).unwrap();
        let current = results.join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at - Duration::from_secs(2));
        assert_eq!(run.parse_file(&current).unwrap().passed, 1);
        let alternate = root
            .path()
            .join("detour/../alias/missing/../results/current.trx");
        assert!(run.parse_file(&alternate).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_rejects_a_moved_inner_link_after_an_unresolved_component() {
        let root = crate::core::test_isolation::tempdir();
        let original = root.path().join("original");
        let first = root.path().join("first");
        let second = root.path().join("second");
        let replacement = second.join("results");
        fs::create_dir(&original).unwrap();
        for target in [&first, &second] {
            fs::create_dir_all(target.join("nested")).unwrap();
            fs::create_dir(target.join("results")).unwrap();
        }
        let link = original.join("link");
        std::os::unix::fs::symlink(first.join("nested"), &link).unwrap();
        let configured = original.join("missing/../link/../results");
        let stale = replacement.join("stale.trx");
        fs::write(&stale, UNTIMED_TRX).unwrap();
        let run = TrxRun::start([configured.as_path()]);
        let independent = TrxRun::start([configured.as_path(), replacement.as_path()]);

        fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink(second.join("nested"), &link).unwrap();
        set_mtime(&stale, independent.started_at + Duration::from_secs(2));
        let announced = original.join("link/../results/stale.trx");
        assert!(run.parse_file(&announced).is_none());
        assert!(independent.parse_file(&announced).is_none());

        let current = replacement.join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, independent.started_at - Duration::from_secs(2));
        assert_eq!(independent.parse_file(&current).unwrap().passed, 1);
        assert!(
            independent
                .parse_file(&original.join("link/../results/current.trx"))
                .is_none()
        );
    }

    #[cfg(unix)]
    #[test]
    fn trx_snapshot_keeps_the_stable_inner_link_when_an_outer_link_moves() {
        let root = crate::core::test_isolation::tempdir();
        let original = root.path().join("original");
        let replacement = root.path().join("replacement");
        let storage = root.path().join("storage");
        let checkout = root.path().join("checkout");
        let results = original.join("results");
        fs::create_dir(&original).unwrap();
        fs::create_dir_all(replacement.join("results")).unwrap();
        fs::create_dir(&storage).unwrap();
        std::os::unix::fs::symlink(&original, &checkout).unwrap();
        std::os::unix::fs::symlink(&storage, &results).unwrap();
        let configured = checkout.join("results");
        let run = TrxRun::start([configured.as_path(), results.as_path()]);

        fs::remove_file(&checkout).unwrap();
        std::os::unix::fs::symlink(&replacement, &checkout).unwrap();
        let current = results.join("current.trx");
        fs::write(&current, UNTIMED_TRX).unwrap();
        set_mtime(&current, run.started_at - Duration::from_secs(2));
        assert_eq!(run.parse_file(&current).unwrap().passed, 1);

        let redirected = configured.join("current.trx");
        fs::write(&redirected, UNTIMED_TRX).unwrap();
        set_mtime(&redirected, run.started_at + Duration::from_secs(2));
        assert!(run.parse_file(&redirected).is_none());
    }

    #[test]
    fn trx_snapshot_records_a_configured_directory_once() {
        let directory = crate::core::test_isolation::tempdir();
        let canonical = fs::canonicalize(directory.path()).unwrap();
        let run = TrxRun::start([directory.path(), canonical.as_path()]);
        assert_eq!(run.previous.len(), 1);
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
                "2023-11-14T22:13:20.020Z",
                tick + Duration::from_secs(1),
                None,
            ),
        ] {
            std::fs::write(
                &report,
                format!(r#"<TestRun><Times start="{time}" finish="{time}"/><Counters total="3" passed="3"/></TestRun>"#),
            )
            .expect("write TRX fixture");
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
    fn trx_snapshot_keeps_new_and_rewritten_reports_but_ignores_untimed_touches() {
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
        write_report(&rewritten, 3);
        write_report(&new, 2);

        let coarse_tick = run.started_at - Duration::from_secs(2);
        set_mtime(&new, coarse_tick);
        set_mtime(&rewritten, coarse_tick + Duration::from_secs(1));
        set_mtime(&old, run.started_at + Duration::from_secs(1));

        assert!(run.parse_file(&old).is_none());
        assert_eq!(run.parse_file(&new).expect("new report").total, 2);
        assert_eq!(
            run.latest_in_dir(dir).expect("latest current report").total,
            3
        );
        let merged = parse_trx_files_in_dir(dir, Some(&run)).expect("merged current reports");
        assert_eq!((merged.total, merged.project_count), (5, 2));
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
