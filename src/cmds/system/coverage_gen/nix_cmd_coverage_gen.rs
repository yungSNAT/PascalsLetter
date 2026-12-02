use super::*;
use crate::core::{test_isolation, user_env};

fn args(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| w.to_string()).collect()
}

fn fill_near_cap(lines: &[&str], margin: usize) -> String {
    let mut out = String::new();
    'fill: loop {
        for line in lines.iter().copied().chain(std::iter::once("")) {
            if out.len() + line.len() + 1 + margin > RAW_CAP {
                break 'fill;
            }
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push('\n');
    out
}

fn push_bounded(buf: &mut String, lines: &[&str]) {
    for line in lines {
        if buf.len() + line.len() < RAW_CAP {
            buf.push_str(line);
            buf.push('\n');
        }
    }
}

fn check_split_entry_cap_cut() {
    let colour = include_str!("../../../../tests/fixtures/nix/search_jq_color_stdout.txt");
    let stdout: Vec<&str> = colour.lines().collect();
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
    let mut capped = fill_near_cap(&stdout, 4096);
    while RAW_CAP - capped.len() > e1.len() + 1 + d2.len() + 2 {
        capped.push('\n');
    }
    push_bounded(&mut capped, &[e1, d1, "", e2, d2, ""]);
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
    let e1_name = normalize_entry_name(strip_ansi(e1).strip_prefix("* ").expect("entry"));
    assert_eq!(stored.borrow().lines().last(), Some(e1_name.as_str()));
}

fn check_long_description_cap_cut() {
    let ripgrep = include_str!("../../../../tests/fixtures/nix/search_ripgrep_stdout.txt");
    let lines_rg: Vec<&str> = ripgrep.lines().collect();
    let long = lines_rg
        .iter()
        .position(|l| l.len() > 250)
        .expect("long line");
    let (entry, description) = (lines_rg[long - 1], lines_rg[long]);
    let mut short = fill_near_cap(&lines_rg, 4096);
    while RAW_CAP - short.len() > entry.len() + 1 + description.len() {
        short.push('\n');
    }
    push_bounded(&mut short, &[entry, description, ""]);
    assert_eq!(RAW_CAP - short.len(), description.len() - 1);
    assert!(render_search(&short, false, |_, _| None).starts_with("Nix: at least "));
    let block = include_str!("../../../../tests/fixtures/nix/search_jq_stdout.txt");
    assert!(render_search(block, false, |_, _| None).starts_with("Nix: 24 results"));
}

/// `render_search` reports `"at least "` conservatively once stdout reaches
/// `RAW_CAP - CAPTURE_MARGIN` (`run_search` captures uncapped via
/// `exec_capture_stdin_with_relay`, while `render_search` still handles
/// `CaptureOnly`-style line skips at `RAW_CAP` defensively).
#[test]
fn count_is_a_lower_bound_at_the_capture_cap() {
    check_split_entry_cap_cut();
    check_long_description_cap_cut();
}

const FIXTURE_COUNTS: &[(&str, Option<usize>)] = &[
    ("search_cr_and_blank_descriptions_stdout.txt", Some(3)),
    ("search_desc_shapes_stdout.txt", Some(10)),
    ("search_dirty_flake_stdout.txt", Some(2)),
    ("search_hello_stdout.txt", Some(6)),
    ("search_jq_broad_stdout.txt", Some(64)),
    ("search_jq_color_stdout.txt", Some(24)),
    ("search_jq_stdout.txt", Some(24)),
    ("search_newline_and_cr_names_stdout.txt", Some(3)),
    ("search_newline_star_name_stdout.txt", None),
    ("search_nix235_ripgrep_stdout.txt", Some(9)),
    ("search_nodesc_last_stdout.txt", Some(1)),
    ("search_only_tests_stdout.txt", Some(1)),
    ("search_ripgrep_stdout.txt", Some(9)),
    // `--json` fails on this flake: counted from its stdout capture.
    ("search_warn_then_throw_stdout.txt", Some(1)),
];

/// Every result is either shown or counted, for every captured stdout.
#[test]
fn every_printed_result_is_shown_or_counted() {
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
        let expected = FIXTURE_COUNTS
            .iter()
            .find(|(f, _)| *f == name)
            .map(|(_, c)| *c)
            .expect(&missing);
        let filtered = render_search(&raw, false, |_, _| None);
        checked += 1;
        match expected {
            Some(printed) => {
                let noun = if printed == 1 { "result" } else { "results" };
                assert!(
                    filtered.starts_with(&format!("Nix: {printed} {noun} ")),
                    "{name}: {filtered}"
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
            None => assert_eq!(filtered, raw, "{name}: ambiguous output must stay raw"),
        }
    }
    assert_eq!(checked, FIXTURE_COUNTS.len(), "a listed fixture is missing");
}

fn count_tokens(text: &str) -> usize {
    text.split_whitespace().count()
}

/// Savings on a broad search (`nix search nixpkgs jq`, 64 results) including
/// the recall hint emitted by `filter_nix_search`. Narrow ones gain little or
/// nothing: there the runner prints nix's own output when the summary would
/// not be smaller.
#[test]
fn broad_search_meets_the_savings_floor() {
    let raw = include_str!("../../../../tests/fixtures/nix/search_jq_broad_stdout.txt");
    let root = test_isolation::tempdir();
    let filtered = test_isolation::with_root(root.path(), || {
        user_env::with_vars(
            &[
                ("RTK_RECALL", None),
                ("RTK_TEE", None),
                ("RTK_RECALL_DB", None),
            ],
            || filter_nix_search(raw, 0),
        )
    });
    assert!(filtered.contains("rtk recall "), "{filtered}");
    let savings = 100.0 - count_tokens(&filtered) as f64 / count_tokens(raw) as f64 * 100.0;
    assert!(savings >= 20.0, "expected >=20% savings, got {savings:.1}%");
}

#[test]
fn colour_codes_are_ignored() {
    let colour = include_str!("../../../../tests/fixtures/nix/search_jq_color_stdout.txt");
    let plain = include_str!("../../../../tests/fixtures/nix/search_jq_stdout.txt");
    assert!(colour.contains('\x1b'));
    assert_eq!(
        render_search(colour, false, |_, _| None),
        render_search(plain, false, |_, _| None)
    );
}

#[test]
fn nix_2_35_coloured_stdout() {
    let raw = include_str!("../../../../tests/fixtures/nix/search_nix235_ripgrep_stdout.txt");
    let filtered = render_search(raw, false, |_, _| None);
    assert!(
        filtered.starts_with("Nix: 9 results (showing 9)\nbat-extras.batgrep ("),
        "{filtered}"
    );
    assert_eq!(filtered.lines().count(), 10, "{filtered}");
    assert!(!filtered.contains('\x1b'));
}

#[test]
fn untruncated_search_has_no_more_hint() {
    let raw = include_str!("../../../../tests/fixtures/nix/search_ripgrep_stdout.txt");
    let filtered = render_search(raw, false, |_, _| panic!("nothing to recall"));
    let lines: Vec<&str> = filtered.lines().collect();
    assert_eq!(lines[0], "Nix: 9 results (showing 9)");
    assert_eq!(lines.len(), 10, "{filtered}");
    assert!(lines.contains(&"vimPlugins.blink-ripgrep-nvim (2.2.7)"));
}

#[test]
fn empty_stdout_shows_nothing() {
    assert_eq!(filter_nix_search("", 0), "");
}

const PASSTHROUGH_TRUE: &[&[&str]] = &[
    &["--debug", "search", "nixpkgs", "jq"],
    &["--debug", "--", "search", "nixpkgs", "jq"],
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
    &[
        "search",
        "--override-input",
        "nixpkgs",
        "path:/tmp",
        "--json",
    ],
    &[
        "search",
        "--eval-store",
        "daemon",
        "--json",
        "nixpkgs",
        "jq",
    ],
    &["search", "-f", "flake.nix", "--json", "jq"],
    &["search", "-I", "nixpkgs=/p", "--json", "jq"],
    &[
        "search",
        "--option",
        "extra-substituters",
        "https://cache",
        "--json",
    ],
    &["search", "--option", "a", "--", "-v", "nixpkgs", "jq"],
    &["search", "--option=foo", "--json", "nixpkgs", "jq"],
    &[
        "search",
        "--argstr",
        "a",
        "--log-format",
        "--verbose",
        "nixpkgs",
        "jq",
    ],
];

const PASSTHROUGH_FALSE: &[&[&str]] = &[
    &["-L", "search", "nixpkgs", "jq"],
    &["--offline", "--", "search", "nixpkgs", "--json"],
    &["search", "--exclude", "--json", "nixpkgs"],
    &["search", "--no-trace-function-calls", "nixpkgs", "jq"],
    &["search", "-e", "--json", "nixpkgs", "jq"],
    &["search", "-e", "-v", "nixpkgs", "jq"],
    &["search", "-e", "--", "nixpkgs", "jq"],
    &["search", "-f", "--json", "nixpkgs", "jq"],
    &["search", "-I", "--json", "nixpkgs", "jq"],
    &["search", "--eval-store", "--json", "nixpkgs", "jq"],
    &[
        "search",
        "--override-input",
        "nixpkgs",
        "--json",
        "nixpkgs",
        "jq",
    ],
    &[
        "search",
        "--override-input",
        "nixpkgs",
        "-v",
        "nixpkgs",
        "jq",
    ],
    &[
        "search",
        "--override-flake",
        "nixpkgs",
        "--debug",
        "nixpkgs",
        "jq",
    ],
    &["search", "--arg", "x", "--json", "nixpkgs", "jq"],
    &["search", "--argstr", "x", "-v", "nixpkgs", "jq"],
    &[
        "search",
        "--arg-from-file",
        "x",
        "--debugger",
        "nixpkgs",
        "jq",
    ],
    &[
        "search",
        "--option",
        "extra-substituters",
        "--json",
        "nixpkgs",
        "jq",
    ],
    &[
        "search",
        "--option",
        "extra-substituters",
        "-v",
        "nixpkgs",
        "jq",
    ],
    &[
        "search",
        "--option",
        "extra-substituters",
        "--log-format",
        "nixpkgs",
        "jq",
    ],
    &["search", "--option", "--", "--json", "nixpkgs", "jq"],
    &["search", "--option"],
    &["search", "--option", "extra-substituters"],
    &["search", "nixpkgs", "--", "--json"],
    &["search", "nixpkgs", "jsonnet"],
];

#[test]
fn pass_through_flags_are_read_from_tokens() {
    for words in PASSTHROUGH_TRUE {
        assert!(passes_through(&args(words)), "{words:?}");
    }
    for words in PASSTHROUGH_FALSE {
        assert!(!passes_through(&args(words)), "{words:?}");
    }
}

#[test]
fn usage_flags_follow_nix_grammar_and_dashdash() {
    for words in [
        &["--help"][..],
        &["search", "--help"],
        &["search", "-h"],
        &["search", "-Lh"],
        &["search", "--version"],
    ] {
        assert!(requests_usage(&args(words)), "{words:?}");
    }
    for words in [
        &["search", "nixpkgs", "jq"][..],
        &["search", "-e", "--help", "nixpkgs", "jq"],
        &["search", "--option", "a", "--help", "nixpkgs", "jq"],
        &["search", "nixpkgs", "--", "--help"],
        &["search", "nixpkgs", "--", "-h"],
    ] {
        assert!(!requests_usage(&args(words)), "{words:?}");
    }
}

const OPERATION_CASES: &[(&[&str], Option<&str>)] = &[
    (&["search", "nixpkgs", "hello"], Some("search")),
    (
        &["--offline", "search", "nixpkgs", "ripgrep"],
        Some("search"),
    ),
    (
        &["--log-format", "bar", "search", "nixpkgs", "hello"],
        Some("search"),
    ),
    (&["-f", "flake.nix", "search", "jq"], Some("search")),
    (&["-I", "nixpkgs=/p", "search", "jq"], Some("search")),
    (&["--eval-store", "daemon", "search", "jq"], Some("search")),
    (&["-j", "4", "search", "jq"], Some("search")),
    (&["--store", "/nix", "search", "jq"], Some("search")),
    (
        &["--override-input", "nixpkgs", "path:/tmp", "search", "jq"],
        Some("search"),
    ),
    (
        &["--option", "sandbox", "false", "search", "jq"],
        Some("search"),
    ),
    (&["build", "nixpkgs#hello"], Some("build")),
    (
        &["shell", "nixpkgs#cargo", "-c", "cargo", "build"],
        Some("shell"),
    ),
    (
        &["--option", "sandbox", "false", "eval", "--expr", "foo"],
        Some("eval"),
    ),
    (&["-f", "search", "build"], Some("build")),
    (&["-e", "search", "build"], Some("build")),
    (&["-I", "search", "build"], Some("build")),
    (&["--eval-store", "search", "build"], Some("build")),
    (
        &["--option", "extra-substituters", "search", "build"],
        Some("build"),
    ),
    (
        &["--override-input", "nixpkgs", "search", "build"],
        Some("build"),
    ),
    (
        &["--override-flake", "nixpkgs", "search", "build"],
        Some("build"),
    ),
    (&["--arg", "x", "search", "build"], Some("build")),
    (&["--argstr", "x", "search", "build"], Some("build")),
    (&["--arg-from-file", "x", "search", "build"], Some("build")),
    (&["-", "search"], Some("-")),
];

#[test]
fn search_is_the_only_filtered_operation() {
    for (words, expected) in OPERATION_CASES {
        assert_eq!(nix_operation(&args(words)), *expected, "{words:?}");
    }
}

/// Flags and `--` in front of the subcommand: nix 2.36 accepts `-L` and `--`.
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
    assert_eq!(
        nix_operation(&args(&["--offline", "--", "search", "nixpkgs", "jq"])),
        Some("search")
    );
    assert_eq!(
        nix_operation(&args(&["-f", "flake.nix", "--", "search", "jq"])),
        Some("search")
    );
    assert_eq!(
        nix_operation(&args(&["-f", "-", "search", "jq"])),
        Some("search")
    );
    assert_eq!(
        nix_operation(&args(&["-f", "--", "search", "jq"])),
        Some("search")
    );
    assert_eq!(
        nix_operation(&args(&["--", "--offline", "search", "jq"])),
        Some("--offline")
    );
    assert_eq!(nix_operation(&args(&["--offline"])), None);
    assert_eq!(nix_operation(&args(&["--"])), None);
}
