//! `rtk nix` filters the stdout of `nix search`, forwards its stderr, and
//! passes everything else through: other subcommands, `--json` and `-v`. Stubs
//! `nix` on PATH with a script that replays real nix output (2.36; the
//! progress lines are nix 2.35's). One test, so the stubs are never written
//! while another thread of this binary forks (an executable open for writing
//! cannot be run).

#![cfg(unix)]

mod common;
#[path = "nix_routing/signal_recall.rs"]
mod signal_recall;

use std::fs::File;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use signal_recall::ChildGuard;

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

fn write_nix_stub(dir: &Path, argv_file: &Path) -> PathBuf {
    let stub = dir.join("nix");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > {argv}\n\
             if [ -n \"$RTK_NIX_READY\" ]; then\n\
             \x20 spid=''\n\
             \x20 reap_sleep() {{\n\
             \x20   t=\"${{spid:-$!}}\"\n\
             \x20   if [ -n \"$t\" ]; then kill \"$t\" 2>/dev/null || true; wait \"$t\" 2>/dev/null || true; fi\n\
             \x20 }}\n\
             \x20 trap 'reap_sleep; cat \"$RTK_NIX_FIXTURE\"; if [ -n \"$RTK_NIX_STDERR\" ]; then cat \"$RTK_NIX_STDERR\" >&2; fi; exit \"${{RTK_NIX_EXIT:-0}}\"' TERM\n\
             \x20 trap 'reap_sleep' EXIT\n\
             \x20 sleep 0.05\n\
             \x20 if [ -n \"$RTK_NIX_PID\" ]; then printf '%s' \"$$\" > \"$RTK_NIX_PID\"; fi\n\
             \x20 printf '' > \"$RTK_NIX_READY\"\n\
             \x20 sleep 10 </dev/null >/dev/null 2>&1 &\n\
             \x20 spid=$!\n\
             \x20 wait \"$spid\" || true\n\
             \x20 exit \"${{RTK_NIX_EXIT:-0}}\"\n\
             fi\n\
             if [ -n \"$RTK_NIX_FIXTURE\" ]; then\n\
             \x20 cat \"$RTK_NIX_FIXTURE\"\n\
             \x20 if [ -n \"$RTK_NIX_STDERR\" ]; then cat \"$RTK_NIX_STDERR\" >&2; fi\n\
             \x20 if [ -n \"$RTK_NIX_SIGNAL\" ]; then kill -\"$RTK_NIX_SIGNAL\" $$; fi\n\
             \x20 exit \"${{RTK_NIX_EXIT:-0}}\"\n\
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
    stub
}

fn prepared_rtk_cmd(
    root: Option<&Path>,
    dir: &Path,
    argv_file: &Path,
    raw_stdout: Option<&str>,
    raw_stderr: Option<&str>,
) -> Command {
    write_nix_stub(dir, argv_file);
    let path = format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = match root {
        Some(r) => common::rtk_command_in(r),
        None => common::rtk_command(),
    };
    cmd.env("PATH", path).current_dir(dir);
    if let Some(raw) = raw_stdout {
        let raw_file = dir.join("raw_stdout.txt");
        std::fs::write(&raw_file, raw).expect("write raw stdout fixture");
        cmd.env("RTK_NIX_FIXTURE", raw_file);
    }
    if let Some(err) = raw_stderr {
        let err_file = dir.join("raw_stderr.txt");
        std::fs::write(&err_file, err).expect("write raw stderr fixture");
        cmd.env("RTK_NIX_STDERR", err_file);
    }
    cmd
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
    let argv_file = dir.path().join("argv.txt");
    let mut cmd = prepared_rtk_cmd(None, dir.path(), &argv_file, raw_stdout, raw_stderr);
    let child = cmd
        .args(root_flags)
        .arg("nix")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(stdout_mode)
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rtk");
    let mut guard = ChildGuard::new(child, None);
    std::io::Write::write_all(&mut guard.take_stdin().expect("stdin"), stdin.as_bytes())
        .expect("write stdin");
    let output = guard.wait_with_output().expect("wait rtk");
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

fn assert_streams(out: &Output, code: i32, stdout: &str, stderr: &str) {
    assert_eq!(out.status.code(), Some(code));
    assert_eq!(String::from_utf8_lossy(&out.stdout), stdout);
    assert_eq!(String::from_utf8_lossy(&out.stderr), stderr);
}

fn assert_jq_summary(args: &[&str], expected_argv: Option<&[&str]>) {
    let run = rtk_nix_captured(args, None, Stdio::piped());
    assert_eq!(run.output.status.code(), Some(0), "{args:?}");
    if let Some(argv) = expected_argv {
        assert_eq!(run.argv, argv);
    }
    assert!(
        String::from_utf8_lossy(&run.output.stdout).starts_with("Nix: 24 results (showing 20)\n"),
        "{args:?}"
    );
}

fn assert_build_fail(args: &[&str], expected_argv: &[&str]) {
    let run = rtk_nix_captured(args, None, Stdio::piped());
    assert_eq!(run.output.status.code(), Some(1), "{args:?}");
    assert_eq!(run.argv, expected_argv);
    assert_eq!(
        String::from_utf8_lossy(&run.output.stderr),
        read("build_fail_stderr.txt")
    );
}

#[test]
fn search_is_filtered_everything_else_passes_through() {
    let jq = read("search_jq_stdout.txt");
    let no_match = read("search_nix235_no_match_stderr.txt");
    let dirty = read("search_dirty_flake_stderr.txt");
    let build_err = read("build_fail_stderr.txt");

    assert_streams(
        &rtk_nix(&["build", "--no-link", "-f", "."], ""),
        1,
        "",
        &build_err,
    );
    assert_streams(
        &rtk_nix(&["search", "git+file:///repo", "demo", "--json"], ""),
        0,
        &read("search_dirty_flake_json_stdout.json"),
        &read("search_dirty_flake_json_stderr.txt"),
    );

    // `nix search nixpkgs ^ --json` is structured JSON (and can exceed 10 MiB
    // on a single line), so `--json` passes through unbuffered.
    let out = rtk_nix(&["search", "nixpkgs", "everything", "--json"], "");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stdout.len(), 11_534_336 + "{\"a\":\"\"}\n".len());

    // `-v` prints live per-attribute progress on stderr (14-24 MB on nixpkgs),
    // so `-v` passes through directly rather than buffering or capping stderr.
    assert_streams(
        &rtk_nix(&["-v", "search", "nixpkgs", "^jq"], ""),
        1,
        &jq,
        &no_match,
    );

    // A search: stdout compacted, stderr forwarded on stderr.
    let out = rtk_nix(&["search", "nixpkgs", "^jq"], "");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0));
    assert!(stdout.starts_with("Nix: 24 results (showing 20)\n"));
    assert!(stdout.contains("\n… +4 more, refine the query\n"));
    assert_eq!(String::from_utf8_lossy(&out.stderr), dirty);

    // A failed search: its stderr, the error included, reaches the agent whole.
    assert_streams(
        &rtk_nix(&["search", "nixpkgs", "nomatch"], ""),
        1,
        "",
        &no_match,
    );

    // `nix search -f - …` reads its expression from the agent's stdin.
    let out = rtk_nix(&["search", "-f", "-", "", "jq"], &jq);
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stdout).starts_with("Nix: 24 results (showing 20)\n"));

    // Root `-v` logs the nix command on stderr before filtering stdout.
    let out = rtk_nix_with(&["-v"], &["search", "nixpkgs", "^jq"], "");
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Running: nix search nixpkgs '^jq'"));

    // Leading `--`, global `--`, value-taking flags and 2-value flags route accurately.
    let dd_search = ["--", "search", "nixpkgs", "^jq"];
    let offline_dd = ["--offline", "--", "search", "nixpkgs", "--json"];
    let dd_build = ["--", "build", "nixpkgs#hello"];
    let f_build = ["-f", "search", "build"];
    let opt_json = [
        "search",
        "--option",
        "extra-substituters",
        "--json",
        "nixpkgs",
        "^jq",
    ];
    assert_jq_summary(&dd_search, Some(&dd_search));
    assert_jq_summary(&offline_dd, Some(&offline_dd));
    assert_build_fail(&dd_build, &dd_build);
    assert_build_fail(&f_build, &f_build);
    assert_jq_summary(&opt_json, None);

    // Help flags pass through verbatim with native output and exit status.
    let usage = "Usage: nix [OPTIONS] COMMAND\n";
    for (args, code, expected_out, expected_err) in [
        (&["--help"][..], 0, usage, ""),
        (&["search", "--help"], 0, usage, ""),
        (&["search", "-h"], 1, "", "error: unrecognised flag -h\n"),
    ] {
        let run = rtk_nix_captured(args, None, Stdio::piped());
        assert_eq!(run.argv, args);
        assert_streams(&run.output, code, expected_out, expected_err);
    }

    // End-to-end raw capture preserves literal `\r` in names and descriptions.
    let cr_combined = format!(
        "{}\n\n{}\n\n{jq}",
        read("search_cr_and_blank_descriptions_stdout.txt"),
        read("search_newline_and_cr_names_stdout.txt"),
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
    assert!(cr_stdout.contains("\n… +10 more, refine the query\n"));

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
        jq
    );

    // `rtk rewrite` routes `nix search` forms and leaves other `nix` commands alone.
    for cmd in [
        "nix search nixpkgs jq",
        "nix --offline search nixpkgs jq",
        "nix -- search nixpkgs jq",
        "nix --offline -- search nixpkgs jq",
        "nix -f flake.nix search jq",
        "nix --option sandbox false search nixpkgs jq",
        "nix --max-jobs 4 --eval-store daemon search nixpkgs jq",
        "nix 'search' build",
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
        "nix 'search build'",
        "nix \"search build\"",
        "nix 'search;build'",
        "nix -- 'search build'",
    ] {
        let (code, rewritten) = rewrite(cmd);
        assert_eq!(code, Some(1), "{cmd}");
        assert_eq!(rewritten, "", "{cmd}");
    }

    assert_grammar_attached_and_quoted_cases(&jq, &dirty);
    signal_recall::run_all();
}

fn assert_grammar_attached_and_quoted_cases(jq: &str, dirty: &str) {
    let raw_log = ["--log-format=raw", "search", "nixpkgs", "^jq"];
    let multi_opt = [
        "--max-jobs",
        "4",
        "--eval-store",
        "daemon",
        "search",
        "nixpkgs",
        "^jq",
    ];
    assert_streams(
        &rtk_nix_captured(&raw_log, None, Stdio::piped()).output,
        0,
        jq,
        dirty,
    );
    assert_jq_summary(&["--option=foo", "search", "nixpkgs", "^jq"], None);
    assert_jq_summary(&multi_opt, None);
    let star_name = read("search_newline_star_name_stdout.txt");
    let run = rtk_nix_captured(
        &["search", "nixpkgs", "a"],
        Some(&star_name),
        Stdio::piped(),
    );
    assert_streams(&run.output, 0, &star_name, "");
}
