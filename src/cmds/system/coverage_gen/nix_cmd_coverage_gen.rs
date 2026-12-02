use super::*;
use crate::core::arg_tokenizer::{TokenKind, ValueSpec};

fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| w.to_string()).collect()
}

/// The capture the runner hands over when stdout passes the cap: it skips
/// each line that no longer fits and keeps shorter ones after it
/// (src/core/stream.rs, CaptureOnly).
#[test]
fn count_is_a_lower_bound_at_the_capture_cap() {
    let colour = include_str!("../../../../tests/fixtures/nix/search_jq_color_stdout.txt");
    let stdout: Vec<&str> = colour.lines().collect();
    // The cut from real lines: entry E1 still fits but its long
    // description D1 does not, the blank after it does, the next entry E2
    // does not, its short description D2 does and arrives with no entry
    // before it. Whole lines up to a few KiB short of the cap, then the
    // blank lines the runner keeps while it skips longer ones, leave
    // exactly the room this cut needs.
    let pairs: Vec<(&str, &str)> = stdout
        .windows(2)
        .filter(|w| strip_ansi(w[0]).starts_with("* ") && strip_ansi(w[1]).starts_with("  "))
        .map(|w| (w[0], w[1]))
        .collect();
    let (e1, d1) = *pairs.iter().max_by_key(|(_, d)| d.len()).expect("pair");
    let (e2, d2) = *pairs
        .iter()
        .filter(|(e, d)| e.len() > d.len() + 1)
        .min_by_key(|(_, d)| d.len())
        .expect("pair");
    assert!(d1.len() >= d2.len() + 2);
    let mut capped = String::new();
    'fill: loop {
        for line in &stdout {
            if capped.len() + line.len() + 1 + 4096 > RAW_CAP {
                break 'fill;
            }
            capped.push_str(line);
            capped.push('\n');
        }
    }
    capped.push('\n');
    while RAW_CAP - capped.len() > e1.len() + 1 + d2.len() + 2 {
        capped.push('\n');
    }
    for line in [e1, d1, "", e2, d2, ""] {
        if capped.len() + line.len() < RAW_CAP {
            capped.push_str(line);
            capped.push('\n');
        }
    }
    assert!(capped.ends_with(&format!("\n{e1}\n\n{d2}\n")), "the cut");
    let stored = std::cell::RefCell::new(String::new());
    let filtered = render_search(&capped, false, |entries, _| {
        *stored.borrow_mut() = entries.to_string();
        None
    });
    let lines: Vec<&str> = filtered.lines().collect();
    let total = capped
        .lines()
        .filter(|l| strip_ansi(l).starts_with("* "))
        .count();
    assert_eq!(
        lines[0],
        format!("Nix: at least {total} results (showing 20)")
    );
    assert_eq!(
        lines[21],
        format!("… at least +{} more, refine the query", total - 20)
    );
    assert_eq!(lines.len(), 22, "the orphan description is not shown");
    // E1 lost its description and D2 its entry: D2 belongs to nothing.
    let e1_name = normalize_entry_name(strip_ansi(e1).strip_prefix("* ").expect("entry"));
    assert_eq!(stored.borrow().lines().last(), Some(e1_name.as_str()));

    // A long line skipped at the cut leaves stdout short of the cap:
    // ripwire's 256-byte description, the longest in the ripgrep capture.
    // Its entry fits, it does not, the blank after it does, and stdout
    // ends 255 bytes short of the cap: still a floor. (This pins the
    // margin from below, at 256 bytes, not its 64 KiB.)
    let ripgrep = include_str!("../../../../tests/fixtures/nix/search_ripgrep_stdout.txt");
    let lines_rg: Vec<&str> = ripgrep.lines().collect();
    let long = lines_rg
        .iter()
        .position(|l| l.len() > 250)
        .expect("long line");
    let (entry, description) = (lines_rg[long - 1], lines_rg[long]);
    let mut short = String::new();
    'fill: loop {
        for line in &lines_rg {
            if short.len() + line.len() + 1 + 4096 > RAW_CAP {
                break 'fill;
            }
            short.push_str(line);
            short.push('\n');
        }
    }
    short.push('\n');
    while RAW_CAP - short.len() > entry.len() + 1 + description.len() {
        short.push('\n');
    }
    for line in [entry, description, ""] {
        if short.len() + line.len() < RAW_CAP {
            short.push_str(line);
            short.push('\n');
        }
    }
    assert_eq!(RAW_CAP - short.len(), description.len() - 1);
    assert!(render_search(&short, false, |_, _| None).starts_with("Nix: at least "));

    let block = include_str!("../../../../tests/fixtures/nix/search_jq_stdout.txt");
    assert!(render_search(block, false, |_, _| None).starts_with("Nix: 24 results"));
}

/// Every result is either shown or counted, for every captured stdout. The
/// expected count comes from the same search run with `--json` on the nix
/// that printed the fixture, not from the parser under test; a fixture
/// added without its count fails here.
#[test]
fn every_printed_result_is_shown_or_counted() {
    const JSON_COUNTS: &[(&str, usize)] = &[
        ("search_cr_and_blank_descriptions_stdout.txt", 3),
        ("search_desc_shapes_stdout.txt", 10),
        ("search_dirty_flake_stdout.txt", 2),
        ("search_hello_stdout.txt", 6),
        ("search_jq_broad_stdout.txt", 64),
        ("search_jq_color_stdout.txt", 24),
        ("search_jq_stdout.txt", 24),
        ("search_newline_and_cr_names_stdout.txt", 3),
        ("search_nix235_ripgrep_stdout.txt", 9),
        ("search_nodesc_last_stdout.txt", 1),
        ("search_only_tests_stdout.txt", 1),
        ("search_ripgrep_stdout.txt", 9),
        // `--json` fails on this flake: counted from its stdout capture.
        ("search_warn_then_throw_stdout.txt", 1),
    ];
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/nix");
    let mut checked = 0;
    for entry in std::fs::read_dir(&dir).expect("fixture dir") {
        let path = entry.expect("dir entry").path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if !(name.starts_with("search_") && name.ends_with("_stdout.txt")) {
            continue;
        }
        let raw = std::fs::read_to_string(&path).expect("read fixture");
        let missing = format!("{name}: add its `nix search --json` count");
        let printed = JSON_COUNTS
            .iter()
            .find(|(fixture, _)| *fixture == name)
            .map(|(_, count)| *count)
            .expect(&missing);
        let filtered = render_search(&raw, false, |_, _| None);
        checked += 1;
        let noun = if printed == 1 { "result" } else { "results" };
        assert!(
            filtered.starts_with(&format!("Nix: {printed} {noun} ")),
            "{name}: header\n{filtered}"
        );
        let shown = filtered
            .lines()
            .skip(1)
            .take_while(|l| !l.starts_with('…'))
            .count();
        let hidden: usize = filtered
            .lines()
            .find_map(|l| l.strip_prefix("… +")?.split(' ').next()?.parse().ok())
            .unwrap_or(0);
        assert_eq!(shown + hidden, printed, "{name}:\n{filtered}");
    }
    assert_eq!(checked, JSON_COUNTS.len(), "a listed fixture is missing");
}

fn count_tokens(text: &str) -> usize {
    text.split_whitespace().count()
}

/// Savings on a broad search (`nix search nixpkgs jq`, 64 results). Narrow
/// ones gain little or nothing: there the runner prints nix's own output
/// when the summary would not be smaller.
#[test]
fn broad_search_meets_the_savings_floor() {
    let raw = include_str!("../../../../tests/fixtures/nix/search_jq_broad_stdout.txt");
    let filtered = render_search(raw, false, |_, _| None);
    let savings = 100.0 - count_tokens(&filtered) as f64 / count_tokens(raw) as f64 * 100.0;
    assert!(savings >= 20.0, "expected >=20% savings, got {savings:.1}%");
}

#[test]
fn pass_through_flags_are_read_from_tokens() {
    for words in [
        &["--debug", "search", "nixpkgs", "jq"][..],
        &["--log-format", "raw", "search", "nixpkgs", "jq"],
        &["--offline", "search", "--json", "nixpkgs", "jq"],
        &["--trace-function-calls", "search", "nixpkgs", "jq"],
        &["--verbose", "search", "nixpkgs", "jq"],
        &["-v", "search", "nixpkgs", "jq"],
        &["-vv", "search", "nixpkgs", "jq"],
        &["search", "--debugger", "nixpkgs", "jq"],
        &["search", "-Lv", "nixpkgs", "jq"],
        &["search", "nixpkgs", "jq", "--json"],
        &["search", "nixpkgs", "jq", "--log-format=internal-json"],
        &["search", "nixpkgs", "jq", "--trace-function-calls"],
    ] {
        assert!(passes_through(&args(words)), "{words:?}");
    }
    for words in [
        &["-L", "search", "nixpkgs", "jq"][..],
        &["search", "--exclude", "--json", "nixpkgs"],
        &["search", "--no-trace-function-calls", "nixpkgs", "jq"],
        &["search", "-e", "--json", "nixpkgs", "jq"],
        &["search", "-e", "-v", "nixpkgs", "jq"],
        &["search", "nixpkgs", "--", "--json"],
        &["search", "nixpkgs", "jsonnet"],
    ] {
        assert!(!passes_through(&args(words)), "{words:?}");
    }
}

#[test]
fn search_grammar_matches_its_table() {
    let cases: &[(TokenKind, &[&str], Option<ValueSpec>)] = &[
        (
            TokenKind::Long,
            &[
                "arg",
                "arg-from-file",
                "arg-from-stdin",
                "argstr",
                "eval-store",
                "exclude",
                "expr",
                "file",
                "include",
                "inputs-from",
                "log-format",
                "option",
                "output-lock-file",
                "override-flake",
                "override-input",
                "reference-lock-file",
                "update-input",
            ],
            Some(ValueSpec::value()),
        ),
        (
            TokenKind::Long,
            &[
                "debug",
                "debugger",
                "json",
                "trace-function-calls",
                "verbose",
            ],
            None,
        ),
        (TokenKind::Short, &["e", "f", "I"], Some(ValueSpec::value())),
        (TokenKind::Short, &["v"], None),
        (TokenKind::Positional, &["search"], None),
        (TokenKind::DashDash, &[""], None),
    ];
    for &(kind, names, expected) in cases {
        for &name in names {
            assert_eq!(search_takes_value(kind, name), expected, "{kind:?} {name}");
        }
    }
}

#[test]
fn search_is_the_only_filtered_operation() {
    assert_eq!(
        nix_operation(&["search".into(), "nixpkgs".into(), "hello".into()]),
        Some("search")
    );
    assert_eq!(
        nix_operation(&[
            "--offline".into(),
            "search".into(),
            "nixpkgs".into(),
            "ripgrep".into()
        ]),
        Some("search")
    );
    assert_eq!(
        nix_operation(&[
            "--log-format".into(),
            "bar".into(),
            "search".into(),
            "nixpkgs".into(),
            "hello".into()
        ]),
        Some("search")
    );
    assert_eq!(
        nix_operation(&["build".into(), "nixpkgs#hello".into()]),
        Some("build")
    );
    assert_eq!(
        nix_operation(&[
            "shell".into(),
            "nixpkgs#cargo".into(),
            "-c".into(),
            "cargo".into(),
            "build".into()
        ]),
        Some("shell")
    );
    assert_eq!(
        nix_operation(&[
            "--option".into(),
            "sandbox".into(),
            "false".into(),
            "eval".into(),
            "--expr".into(),
            "foo".into()
        ]),
        Some("eval")
    );
}

/// Flags in front of the subcommand: nix 2.36 accepts `-L` and `--`.
#[test]
fn operation_after_short_flag_attached_value_and_double_dash() {
    assert_eq!(
        nix_operation(&args(&["-L", "search", "nixpkgs", "jq"])),
        Some("search")
    );
    assert_eq!(
        nix_operation(&args(&["--log-format=raw", "search", "nixpkgs", "jq"])),
        Some("search")
    );
    assert_eq!(
        nix_operation(&args(&["--", "search", "nixpkgs", "jq"])),
        Some("search")
    );
    assert_eq!(nix_operation(&args(&["--offline"])), None);
}
