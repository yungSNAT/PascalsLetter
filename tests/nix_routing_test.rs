//! `rtk nix` filters the stdout of `nix search`, forwards its stderr, and
//! passes everything else through: other subcommands, `--json` and `-v`. Stubs
//! `nix` on PATH with a script that replays real nix output (2.36; the
//! progress lines are nix 2.35's). One test, so the stubs are never written
//! while another thread of this binary forks (an executable open for writing
//! cannot be run).

#![cfg(unix)]

mod common;

use std::fs::{File, OpenOptions};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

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

fn write_nix_stub(dir: &Path, argv_file: &Path) -> std::path::PathBuf {
    let stub = dir.join("nix");
    std::fs::write(
        &stub,
        format!(
            "#!/bin/sh\n\
             printf '%s\\n' \"$@\" > {argv}\n\
             if [ -n \"$RTK_NIX_READY\" ]; then\n\
             \x20 trap 'cat \"$RTK_NIX_FIXTURE\"; if [ -n \"$RTK_NIX_STDERR\" ]; then cat \"$RTK_NIX_STDERR\" >&2; fi; exit \"${{RTK_NIX_EXIT:-0}}\"' TERM\n\
             \x20 sleep 0.05\n\
             \x20 printf '' > \"$RTK_NIX_READY\"\n\
             \x20 while :; do sleep 0.02; done\n\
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

    // `nix search nixpkgs ^ --json` is structured JSON for a program (and can
    // exceed 10 MiB on a single line), so `--json` passes through unbuffered.
    let out = rtk_nix(&["search", "nixpkgs", "everything", "--json"], "");
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(out.stdout.len(), 11_534_336 + "{\"a\":\"\"}\n".len());

    // `-v` prints live per-attribute progress on stderr (14-24 MB on nixpkgs),
    // so `-v` passes through directly rather than buffering or capping stderr.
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
        "{}\n\n{}\n\n{}",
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

    assert_grammar_attached_and_quoted_cases();
    assert_stderr_to_dev_full();
    assert_signal_termination_flushes_both_streams();
    assert_over_10mib_filtered_capture_and_recall();
}

fn assert_grammar_attached_and_quoted_cases() {
    let run = rtk_nix_captured(
        &["--log-format=raw", "search", "nixpkgs", "^jq"],
        None,
        Stdio::piped(),
    );
    assert_eq!(run.output.status.code(), Some(0));
    assert_eq!(
        String::from_utf8_lossy(&run.output.stdout),
        read("search_jq_stdout.txt")
    );

    let run = rtk_nix_captured(
        &["--option=foo", "search", "nixpkgs", "^jq"],
        None,
        Stdio::piped(),
    );
    assert_eq!(run.output.status.code(), Some(0));
    assert!(
        String::from_utf8_lossy(&run.output.stdout).starts_with("Nix: 24 results (showing 20)\n")
    );

    let run = rtk_nix_captured(
        &[
            "--max-jobs",
            "4",
            "--eval-store",
            "daemon",
            "search",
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

    let star_name = read("search_newline_star_name_stdout.txt");
    let run = rtk_nix_captured(
        &["search", "nixpkgs", "a"],
        Some(&star_name),
        Stdio::piped(),
    );
    assert_eq!(run.output.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&run.output.stdout), star_name);

    for cmd in [
        "nix 'search build'",
        "nix \"search build\"",
        "nix 'search;build'",
        "nix -- 'search build'",
    ] {
        let (code, rewritten) = rewrite(cmd);
        assert_eq!(code, Some(1), "{cmd}");
        assert_eq!(rewritten, "", "{cmd}");
    }

    for cmd in [
        "nix --max-jobs 4 --eval-store daemon search nixpkgs jq",
        "nix 'search' build",
    ] {
        let (code, rewritten) = rewrite(cmd);
        assert!(matches!(code, Some(0) | Some(3)), "{cmd}: {code:?}");
        assert_eq!(rewritten, format!("rtk {cmd}"), "{cmd}");
    }
}

fn open_dev_full() -> File {
    OpenOptions::new()
        .write(true)
        .open("/dev/full")
        .expect("open /dev/full")
}

fn wait_for_file(path: &Path, limit: Duration) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    false
}

fn assert_stderr_to_dev_full() {
    let jq = read("search_jq_stdout.txt");

    // Child exiting 7 with non-empty stderr while rtk's stderr goes to /dev/full
    // must still exit 7 (not panic with 101).
    let dir = common::tempdir();
    let argv = dir.path().join("argv.txt");
    let mut cmd = prepared_rtk_cmd(
        None,
        dir.path(),
        &argv,
        Some(&jq),
        Some("error: failed 7\n"),
    );
    let out = cmd
        .args(["nix", "search", "nixpkgs", "^jq"])
        .env("RTK_NIX_EXIT", "7")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(open_dev_full()))
        .output()
        .expect("run rtk exit 7 with /dev/full stderr");
    assert_eq!(out.status.code(), Some(7));
    assert!(
        String::from_utf8_lossy(&out.stdout).starts_with("Nix: at least 24 results (showing 20)\n")
    );

    // Self-signalled stub with stderr redirected to /dev/full must also avoid panic.
    let dir = common::tempdir();
    let argv = dir.path().join("argv.txt");
    let mut cmd = prepared_rtk_cmd(None, dir.path(), &argv, Some(&jq), Some("error: term\n"));
    let out = cmd
        .args(["nix", "search", "nixpkgs", "^jq"])
        .env("RTK_NIX_SIGNAL", "TERM")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(open_dev_full()))
        .output()
        .expect("run rtk self-SIGTERM with /dev/full stderr");
    assert_eq!(out.status.code(), Some(128 + libc::SIGTERM));

    // Relayed SIGTERM to rtk with stderr redirected to /dev/full must still reach
    // `die_by_relayed_signal` instead of panicking on `eprint!`.
    let dir = common::tempdir();
    let argv = dir.path().join("argv.txt");
    let ready = dir.path().join("ready");
    let mut cmd = prepared_rtk_cmd(None, dir.path(), &argv, Some(&jq), Some("error: relayed\n"));
    let child = cmd
        .args(["nix", "search", "nixpkgs", "^jq"])
        .env("RTK_NIX_READY", &ready)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::from(open_dev_full()))
        .spawn()
        .expect("spawn rtk for relayed signal with /dev/full stderr");
    assert!(
        wait_for_file(&ready, Duration::from_secs(10)),
        "stub never became ready"
    );
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("send SIGTERM");
    assert!(killed.success());
    let out = child.wait_with_output().expect("wait rtk");
    assert_eq!(out.status.signal(), Some(libc::SIGTERM));
}

fn assert_signal_termination_flushes_both_streams() {
    let jq = read("search_jq_stdout.txt");
    let sig_err = "signal stderr line 1\nsignal stderr line 2\n";

    for (sig_name, sig_num) in [("TERM", libc::SIGTERM), ("KILL", libc::SIGKILL)] {
        let dir = common::tempdir();
        let argv = dir.path().join("argv.txt");
        let mut cmd = prepared_rtk_cmd(None, dir.path(), &argv, Some(&jq), Some(sig_err));
        let out = cmd
            .args(["nix", "search", "nixpkgs", "^jq"])
            .env("RTK_NIX_SIGNAL", sig_name)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("run signalled nix stub");
        assert_eq!(out.status.code(), Some(128 + sig_num));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.starts_with("Nix: at least 24 results (showing 20)\n"),
            "{sig_name}: {stdout}"
        );
        assert!(
            stdout.contains("\n… at least +4 more, refine the query\n"),
            "{sig_name}: {stdout}"
        );
        assert_eq!(String::from_utf8_lossy(&out.stderr), sig_err);
    }

    let dir = common::tempdir();
    let argv = dir.path().join("argv.txt");
    let ready = dir.path().join("ready");
    let relayed_err = "relayed stderr line 1\nrelayed stderr line 2\n";
    let mut cmd = prepared_rtk_cmd(None, dir.path(), &argv, Some(&jq), Some(relayed_err));
    let child = cmd
        .args(["nix", "search", "nixpkgs", "^jq"])
        .env("RTK_NIX_READY", &ready)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rtk for relayed signal");
    assert!(
        wait_for_file(&ready, Duration::from_secs(10)),
        "stub never became ready"
    );
    let killed = Command::new("kill")
        .args(["-TERM", &child.id().to_string()])
        .status()
        .expect("send SIGTERM");
    assert!(killed.success());
    let out = child.wait_with_output().expect("wait rtk");
    assert_eq!(out.status.signal(), Some(libc::SIGTERM));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with("Nix: 24 results (showing 20)\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\n… +4 more, refine the query\n"),
        "{stdout}"
    );
    assert_eq!(String::from_utf8_lossy(&out.stderr), relayed_err);
}

fn assert_over_10mib_filtered_capture_and_recall() {
    const RAW_CAP: usize = 10_485_760;
    const TOTAL_ENTRIES: usize = 5_500;
    let desc = "d".repeat(2_050);
    let mut big_raw = String::with_capacity(11_600_000);
    for i in 0..TOTAL_ENTRIES {
        use std::fmt::Write;
        let _ = writeln!(
            big_raw,
            "* packages.x86_64-linux.pkg-{i:04} (1.0)\n  {desc}"
        );
        if i + 1 < TOTAL_ENTRIES {
            big_raw.push('\n');
        }
    }
    assert!(big_raw.len() > RAW_CAP);

    let root = common::tempdir();
    let dir = common::tempdir();
    let argv = dir.path().join("argv.txt");
    let mut cmd = prepared_rtk_cmd(Some(root.path()), dir.path(), &argv, Some(&big_raw), None);
    let out = cmd
        .args(["nix", "search", "nixpkgs", "pkg"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run >10 MiB nix search");
    assert_eq!(out.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.starts_with("Nix: at least 5500 results (showing 20)\n"),
        "{}",
        &stdout[..stdout.len().min(300)]
    );
    assert!(stdout.contains("packages.x86_64-linux.pkg-0000 (1.0) - "));
    assert!(stdout.contains("packages.x86_64-linux.pkg-0019 (1.0) - "));
    assert!(!stdout.contains("packages.x86_64-linux.pkg-0020 "));
    assert!(stdout.contains("\n… at least +5480 more, refine the query\n"));
    assert!(stdout.contains("(storage limit): rtk recall "));

    let hash = stdout
        .split("rtk recall ")
        .nth(1)
        .and_then(|tail| tail.split(']').next())
        .expect("recall hash in hint")
        .to_string();

    let recall_out = common::rtk_command_in(root.path())
        .args(["recall", &hash])
        .output()
        .expect("run rtk recall");
    assert_eq!(recall_out.status.code(), Some(0));
    assert!(recall_out.stdout.len() <= RAW_CAP);
    let recalled = String::from_utf8_lossy(&recall_out.stdout);
    assert!(recalled.contains("packages.x86_64-linux.pkg-0020 (1.0) - "));
    assert!(!recalled.contains("packages.x86_64-linux.pkg-0000 "));
    assert!(!recalled.contains("packages.x86_64-linux.pkg-5499 "));
    let recall_err = String::from_utf8_lossy(&recall_out.stderr);
    assert!(recall_err.contains("stored truncated"), "{recall_err}");

    let conn = rusqlite::Connection::open(root.path().join("rtk").join("recall.db"))
        .expect("open recall.db");
    let (byte_size, truncated, blob_len): (i64, i64, i64) = conn
        .query_row(
            "SELECT byte_size, truncated, LENGTH(blob) FROM recall WHERE hash = ?1",
            [&hash],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .expect("recall row");
    assert!(byte_size > RAW_CAP as i64);
    assert_eq!(truncated, 1);
    assert!(blob_len <= RAW_CAP as i64);
}
