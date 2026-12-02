//! `rtk nix` filters the stdout of `nix search`, forwards its stderr, and
//! passes everything else through: other subcommands, `--json` and `-v`. Stubs
//! `nix` on PATH with a script that replays real nix output (2.36; the
//! progress lines are nix 2.35's). One test, so the stubs are never written
//! while another thread of this binary forks (an executable open for writing
//! cannot be run).

#![cfg(unix)]

mod common;

use std::fs::File;
use std::process::{Output, Stdio};

fn fixture(name: &str) -> String {
    format!("{}/tests/fixtures/nix/{name}", env!("CARGO_MANIFEST_DIR"))
}

fn read(name: &str) -> String {
    std::fs::read_to_string(fixture(name)).expect("read fixture")
}

fn shell_quote(path: &str) -> String {
    format!("'{}'", path.replace('\'', "'\\''"))
}

struct StubRun {
    output: Output,
    argv: Vec<String>,
}

/// Runs `rtk nix <args>` against a stub that records its received argv and
/// replays real nix output (via `RTK_NIX_FIXTURE`, or by matching arguments).
fn rtk_nix(args: &[&str], stdin: &str) -> Output {
    rtk_nix_run(&[], args, stdin, None, None, Stdio::piped()).output
}

fn rtk_nix_with(root_flags: &[&str], args: &[&str], stdin: &str) -> Output {
    rtk_nix_run(root_flags, args, stdin, None, None, Stdio::piped()).output
}

fn rtk_nix_captured(args: &[&str], raw_stdout: Option<&str>, stdout_mode: Stdio) -> StubRun {
    rtk_nix_run(&[], args, "", raw_stdout, None, stdout_mode)
}

fn rtk_nix_run(
    root_flags: &[&str],
    args: &[&str],
    stdin: &str,
    raw_stdout: Option<&str>,
    raw_stderr: Option<&str>,
    stdout_mode: Stdio,
) -> StubRun {
    let dir = common::tempdir();
    let stub = dir.path().join("nix");
    let argv_file = dir.path().join("argv.txt");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > {argv}\n\
             if [ -n \"$RTK_NIX_FIXTURE\" ]; then\n\
             \x20 cat \"$RTK_NIX_FIXTURE\"\n\
             \x20 if [ -n \"$RTK_NIX_STDERR\" ]; then cat \"$RTK_NIX_STDERR\" >&2; fi\n\
             \x20 exit 0\n\
             fi\n\
             for a in \"$@\"; do\n\
             \x20 if [ \"$a\" = build ]; then cat {build} >&2; exit 1; fi\n\
             \x20 if [ \"$a\" = --help ]; then printf 'Usage: nix [OPTIONS] COMMAND\\n'; exit 0; fi\n\
             \x20 if [ \"$a\" = -h ]; then printf 'error: unrecognised flag -h\\n' >&2; exit 1; fi\n\
             done\n\
             if [ \"$1\" = -v ]; then cat {jq}; cat {progress} >&2; exit 1; fi\n\
             if [ \"$3\" = nomatch ]; then cat {progress} >&2; exit 1; fi\n\
             if [ \"$3\" = everything ]; then printf '{{\"a\":\"'; head -c 11534336 /dev/zero | tr '\\0' x; printf '\"}}\\n'; exit 0; fi\n\
             if [ \"$2\" = -f ] && [ \"$3\" = - ]; then cat; exit 0; fi\n\
             seen_dd=0\n\
             prev=''\n\
             skip=0\n\
             for a in \"$@\"; do\n\
             \x20 if [ \"$skip\" -gt 0 ]; then skip=$((skip - 1)); continue; fi\n\
             \x20 if [ \"$seen_dd\" -eq 0 ] && [ \"$a\" = -- ]; then seen_dd=1; continue; fi\n\
             \x20 if [ \"$seen_dd\" -eq 0 ]; then\n\
             \x20   case \"$a\" in\n\
             \x20     --option|--override-input) skip=2; continue ;;\n\
             \x20     --json) cat {json}; cat {warning} >&2; exit 0 ;;\n\
             \x20   esac\n\
             \x20 fi\n\
             done\n\
             cat {jq}; cat {warning} >&2\n",
            argv = shell_quote(&argv_file.display().to_string()),
            build = shell_quote(&fixture("build_fail_stderr.txt")),
            jq = shell_quote(&fixture("search_jq_stdout.txt")),
            json = shell_quote(&fixture("search_dirty_flake_json_stdout.json")),
            progress = shell_quote(&fixture("search_nix235_no_match_stderr.txt")),
            warning = shell_quote(&fixture("search_dirty_flake_stderr.txt")),
        ),
    )
    .expect("write stub");
    let mut perms = std::fs::metadata(&stub).expect("stat stub").permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&stub, perms).expect("chmod stub");

    let path = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = common::rtk_command();
    cmd.env("PATH", path).current_dir(dir.path());
    if let Some(raw) = raw_stdout {
        let raw_file = dir.path().join("raw_stdout.txt");
        std::fs::write(&raw_file, raw).expect("write raw stdout fixture");
        cmd.env("RTK_NIX_FIXTURE", raw_file);
    }
    if let Some(err) = raw_stderr {
        let err_file = dir.path().join("raw_stderr.txt");
        std::fs::write(&err_file, err).expect("write raw stderr fixture");
        cmd.env("RTK_NIX_STDERR", err_file);
    }
    let mut child = cmd
        .args(root_flags)
        .arg("nix")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(stdout_mode)
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rtk");
    std::io::Write::write_all(&mut child.stdin.take().expect("stdin"), stdin.as_bytes())
        .expect("write stdin");
    let output = child.wait_with_output().expect("wait rtk");
    let argv = std::fs::read_to_string(&argv_file)
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default();
    StubRun { output, argv }
}

fn rewrite(cmd: &str) -> (Option<i32>, String) {
    let out = common::rtk_command()
        .env("LC_ALL", "C")
        .args(["rewrite", cmd])
        .output()
        .expect("rtk rewrite");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).trim().to_string(),
    )
}

#[test]
fn search_is_filtered_everything_else_passes_through() {
    let out = rtk_nix(&["build", "--no-link", "-f", "."], "");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        read("build_fail_stderr.txt"),
        "builder log and `nix log` hint must pass through"
    );

    let out = rtk_nix(&["search", "git+file:///repo", "demo", "--json"], "");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        read("search_dirty_flake_json_stdout.json")
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        read("search_dirty_flake_json_stderr.txt")
    );

    // `nix search nixpkgs ^ --json` is one line of 19 MB: past the runner's
    // 10 MiB capture it would be dropped whole, so `--json` passes through.
    let out = rtk_nix(&["search", "nixpkgs", "everything", "--json"], "");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stdout.len(), 11_534_336 + "{\"a\":\"\"}\n".len());

    // `-v` prints a progress line per attribute that can push the error nix
    // prints last past the runner's capture: such a search is left as printed.
    let out = rtk_nix(&["-v", "search", "nixpkgs", "^jq"], "");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        read("search_jq_stdout.txt")
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        read("search_nix235_no_match_stderr.txt")
    );

    // A search: stdout compacted, stderr forwarded on stderr.
    let out = rtk_nix(&["search", "nixpkgs", "^jq"], "");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        stdout.starts_with("Nix: 24 results (showing 20)\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\n… +4 more, refine the query\n"),
        "{stdout}"
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        read("search_dirty_flake_stderr.txt")
    );

    // A failed search: its stderr, the error included, reaches the agent whole.
    let out = rtk_nix(&["search", "nixpkgs", "nomatch"], "");
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&out.stdout), "");
    assert_eq!(
        String::from_utf8_lossy(&out.stderr),
        read("search_nix235_no_match_stderr.txt")
    );

    // `nix search -f - …` reads its expression from the agent's stdin.
    let out = rtk_nix(
        &["search", "-f", "-", "", "jq"],
        &read("search_jq_stdout.txt"),
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        stdout.starts_with("Nix: 24 results (showing 20)\n"),
        "{stdout}"
    );

    // Root `-v` logs the nix command on stderr before filtering stdout.
    let out = rtk_nix_with(&["-v"], &["search", "nixpkgs", "^jq"], "");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        stderr.contains("Running: nix search nixpkgs '^jq'"),
        "{stderr}"
    );

    // Leading `--` and global `--` are restored for nix, and `--json` past `--`
    // is a search term rather than a pass-through flag.
    let run = rtk_nix_captured(&["--", "search", "nixpkgs", "^jq"], None, Stdio::piped());
    assert_eq!(run.output.status.code(), Some(0));
    assert_eq!(run.argv, vec!["--", "search", "nixpkgs", "^jq"]);
    assert!(
        String::from_utf8_lossy(&run.output.stdout).starts_with("Nix: 24 results (showing 20)\n")
    );

    let run = rtk_nix_captured(
        &["--offline", "--", "search", "nixpkgs", "--json"],
        None,
        Stdio::piped(),
    );
    assert_eq!(run.output.status.code(), Some(0));
    assert_eq!(
        run.argv,
        vec!["--offline", "--", "search", "nixpkgs", "--json"]
    );
    assert!(
        String::from_utf8_lossy(&run.output.stdout).starts_with("Nix: 24 results (showing 20)\n")
    );

    let run = rtk_nix_captured(&["--", "build", "nixpkgs#hello"], None, Stdio::piped());
    assert_eq!(run.output.status.code(), Some(1));
    assert_eq!(run.argv, vec!["--", "build", "nixpkgs#hello"]);
    assert_eq!(
        String::from_utf8_lossy(&run.output.stderr),
        read("build_fail_stderr.txt")
    );

    // Value-taking flags before subcommand and 2-value flags with `--json` in
    // the second slot route accurately.
    let run = rtk_nix_captured(&["-f", "search", "build"], None, Stdio::piped());
    assert_eq!(run.output.status.code(), Some(1));
    assert_eq!(run.argv, vec!["-f", "search", "build"]);
    assert_eq!(
        String::from_utf8_lossy(&run.output.stderr),
        read("build_fail_stderr.txt")
    );

    let run = rtk_nix_captured(
        &[
            "search",
            "--option",
            "extra-substituters",
            "--json",
            "nixpkgs",
            "^jq",
        ],
        None,
        Stdio::piped(),
    );
    assert_eq!(run.output.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&run.output.stdout).starts_with("Nix: 24 results (showing 20)\n")
    );

    // Help flags pass through verbatim with native output and exit status.
    let run = rtk_nix_captured(&["--help"], None, Stdio::piped());
    assert_eq!(run.output.status.code(), Some(0));
    assert_eq!(run.argv, vec!["--help"]);
    assert_eq!(
        String::from_utf8_lossy(&run.output.stdout),
        "Usage: nix [OPTIONS] COMMAND\n"
    );

    let run = rtk_nix_captured(&["search", "--help"], None, Stdio::piped());
    assert_eq!(run.output.status.code(), Some(0));
    assert_eq!(run.argv, vec!["search", "--help"]);
    assert_eq!(
        String::from_utf8_lossy(&run.output.stdout),
        "Usage: nix [OPTIONS] COMMAND\n"
    );

    let run = rtk_nix_captured(&["search", "-h"], None, Stdio::piped());
    assert_eq!(run.output.status.code(), Some(1));
    assert_eq!(run.argv, vec!["search", "-h"]);
    assert_eq!(
        String::from_utf8_lossy(&run.output.stderr),
        "error: unrecognised flag -h\n"
    );

    // End-to-end raw capture preserves literal `\r` in names and descriptions
    // when compacted (combined with jq entries so the savings guard keeps the
    // filtered view instead of falling back to short raw output).
    let cr_combined = format!(
        "{}\n{}\n{}",
        read("search_cr_and_blank_descriptions_stdout.txt"),
        read("search_newline_and_cr_names_stdout.txt"),
        read("search_jq_stdout.txt"),
    );
    let run = rtk_nix_captured(
        &["search", "nixpkgs", "cr"],
        Some(&cr_combined),
        Stdio::piped(),
    );
    assert_eq!(run.output.status.code(), Some(0));
    let cr_stdout = String::from_utf8_lossy(&run.output.stdout);
    assert!(
        cr_stdout.starts_with(
            "Nix: 30 results (showing 20)\n\
             packages.x86_64-linux.a-cr (1) - first part second part\n\
             packages.x86_64-linux.b-ws (1)\n\
             packages.x86_64-linux.c-plain (1) - plain\n\
             packages.x86_64-linux.a b (1) - newline attr\n\
             packages.x86_64-linux.c d (1) - cr attr\n\
             packages.x86_64-linux.zz (1) - after\n"
        ),
        "{cr_stdout}"
    );
    assert!(
        cr_stdout.contains("\n… +10 more, refine the query\n"),
        "{cr_stdout}"
    );

    // Long stderr on a successful search is capped with a nix-stderr recall hint.
    let long_stderr: String = (0..40)
        .map(|i| format!("warning: noisy evaluation trace line {i:02} padding text\n"))
        .collect();
    let run = rtk_nix_run(
        &[],
        &["search", "nixpkgs", "^jq"],
        "",
        Some(&read("search_jq_stdout.txt")),
        Some(&long_stderr),
        Stdio::piped(),
    );
    assert_eq!(run.output.status.code(), Some(0));
    let capped_err = String::from_utf8_lossy(&run.output.stderr);
    assert!(
        capped_err.contains("earlier stderr lines not shown)"),
        "{capped_err}"
    );
    assert!(capped_err.contains("rtk recall "), "{capped_err}");

    // Redirecting stdout to a file writes nix's raw output, uncut (`runs_its_namesake`).
    let out_dir = common::tempdir();
    let target = out_dir.path().join("packages.txt");
    let run = rtk_nix_captured(
        &["search", "nixpkgs", "^jq"],
        None,
        Stdio::from(File::create(&target).expect("create target file")),
    );
    assert_eq!(run.output.status.code(), Some(0));
    assert_eq!(
        std::fs::read_to_string(&target).expect("read packages.txt"),
        read("search_jq_stdout.txt")
    );

    // `rtk rewrite` routes `nix search` forms and leaves other `nix` commands alone.
    for cmd in [
        "nix search nixpkgs jq",
        "nix --offline search nixpkgs jq",
        "nix -- search nixpkgs jq",
        "nix --offline -- search nixpkgs jq",
        "nix -f flake.nix search jq",
        "nix --option sandbox false search nixpkgs jq",
    ] {
        let (code, rewritten) = rewrite(cmd);
        assert!(matches!(code, Some(0) | Some(3)), "{cmd}: {code:?}");
        assert_eq!(rewritten, format!("rtk {cmd}"), "{cmd}");
    }
    for cmd in [
        "nix build nixpkgs#hello",
        "nix eval --expr 1",
        "nix -f search build",
        "nix -- --offline search nixpkgs jq",
        "nix --option sandbox search build",
    ] {
        let (code, rewritten) = rewrite(cmd);
        assert_eq!(code, Some(1), "{cmd}");
        assert_eq!(rewritten, "", "{cmd}");
    }
}
