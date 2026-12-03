use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Output, Stdio};
use std::time::{Duration, Instant};

use super::{common, prepared_rtk_cmd, read, rtk_nix_run};

pub(super) struct ChildGuard {
    child: Option<Child>,
    stub_pid_file: Option<PathBuf>,
}

impl ChildGuard {
    pub(super) fn new(child: Child, stub_pid_file: Option<PathBuf>) -> Self {
        Self {
            child: Some(child),
            stub_pid_file,
        }
    }

    pub(super) fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.as_mut().and_then(|c| c.stdin.take())
    }

    pub(super) fn wait_with_output(mut self) -> std::io::Result<Output> {
        let child = self.child.take().expect("child");
        self.stub_pid_file = None;
        child.wait_with_output()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = Command::new("kill")
                .args(["-TERM", &child.id().to_string()])
                .status();
            let mut reaped = false;
            for _ in 0..25 {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    reaped = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            if !reaped {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        if let Some(pid_path) = self.stub_pid_file.take()
            && let Ok(pid) = std::fs::read_to_string(pid_path)
            && !pid.trim().is_empty()
        {
            let _ = Command::new("kill").args(["-KILL", pid.trim()]).status();
        }
    }
}

pub(super) fn run_all() {
    assert_long_stderr_is_capped_with_recall_hint();
    #[cfg(target_os = "linux")]
    assert_stderr_to_dev_full();
    assert_signal_termination_flushes_both_streams();
    assert_over_10mib_filtered_capture_and_recall();
}

fn assert_long_stderr_is_capped_with_recall_hint() {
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
}

#[cfg(target_os = "linux")]
fn open_dev_full() -> std::fs::File {
    std::fs::OpenOptions::new()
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

fn spawn_and_relayed_sigterm(raw_stdout: &str, raw_stderr: &str, stderr_mode: Stdio) -> Output {
    let dir = common::tempdir();
    let argv = dir.path().join("argv.txt");
    let ready = dir.path().join("ready");
    let stub_pid = dir.path().join("stub.pid");
    let mut cmd = prepared_rtk_cmd(None, dir.path(), &argv, Some(raw_stdout), Some(raw_stderr));
    let child = cmd
        .args(["nix", "search", "nixpkgs", "^jq"])
        .env("RTK_NIX_READY", &ready)
        .env("RTK_NIX_PID", &stub_pid)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(stderr_mode)
        .spawn()
        .expect("spawn rtk for relayed signal");
    let child_pid = child.id().to_string();
    let guard = ChildGuard::new(child, Some(stub_pid));
    assert!(
        wait_for_file(&ready, Duration::from_secs(10)),
        "stub never became ready"
    );
    let killed = Command::new("kill")
        .args(["-TERM", &child_pid])
        .status()
        .expect("send SIGTERM");
    assert!(killed.success());
    let out = guard.wait_with_output().expect("wait rtk");
    assert_eq!(out.status.signal(), Some(libc::SIGTERM));
    out
}

#[cfg(target_os = "linux")]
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
    let _ = spawn_and_relayed_sigterm(&jq, "error: relayed\n", Stdio::from(open_dev_full()));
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

    let relayed_err = "relayed stderr line 1\nrelayed stderr line 2\n";
    let out = spawn_and_relayed_sigterm(&jq, relayed_err, Stdio::piped());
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
