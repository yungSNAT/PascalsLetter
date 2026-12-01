#![cfg(windows)]
//! rtk-ai/rtk#5073: an MSYS/Cygwin program killed by a signal (Git for Windows' GNU grep 3.0
//! aborts on `grep -Fi`) reaches a native parent with exit code `signal << 8`, e.g.
//! 1536 for SIGABRT. rtk passed that through, and a POSIX shell keeps only the low
//! byte, so the agent saw exit 0 and an empty result: "no matches". It must come
//! back as `128 + signal`, the code bash itself reports, with the reason on stderr.

mod common;

use std::path::Path;

fn rtk_exit(code: i32) -> std::process::Output {
    let mut cmd = common::rtk_command();
    cmd.args(["cmd", "/d", "/c", &format!("exit {code}")]);
    cmd.output().expect("run rtk")
}

fn git_bash() -> Option<std::path::PathBuf> {
    let git = which::which("git").ok();
    let installed = std::env::var_os("ProgramFiles").map(|path| Path::new(&path).join("Git"));
    let bash = git
        .iter()
        .flat_map(|git| git.ancestors().skip(2).take(2))
        .chain(installed.as_deref())
        .map(|root| root.join("usr/bin/bash.exe"))
        .find(|path| path.is_file());
    if bash.is_none() {
        assert!(
            std::env::var_os("CI").is_none(),
            "Git for Windows bash.exe not found; CI must run the MSYS signal tests"
        );
        eprintln!(
            "SKIPPED: Git for Windows bash.exe not found next to git or in %ProgramFiles%/Git"
        );
    }
    bash
}

const KILL_SELF: [&str; 4] = ["--noprofile", "--norc", "-c", "kill -s TERM $$"];

#[test]
fn an_msys_signal_exit_comes_back_as_128_plus_the_signal() {
    let Some(bash) = git_bash() else {
        return;
    };
    let args = KILL_SELF;
    let child = std::process::Command::new(&bash)
        .args(args)
        .status()
        .unwrap();
    assert_eq!(child.code(), Some(15 << 8));

    let current_path = std::env::var_os("PATH").unwrap_or_default();
    let path = std::env::join_paths(
        std::iter::once(bash.parent().unwrap().to_path_buf())
            .chain(std::env::split_paths(&current_path)),
    )
    .unwrap();
    for program in [&bash, &bash.with_extension(""), Path::new("bash")] {
        let out = common::rtk_command()
            .env("PATH", &path)
            .arg(program)
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(143), "{program:?}: {stderr}");
        assert!(stderr.contains("signal 15"), "{stderr}");
    }
}

#[test]
fn bypass_and_direct_run_decode_the_msys_signal_too() {
    let Some(bash) = git_bash() else {
        return;
    };
    for subcommand in ["bypass", "run"] {
        let out = common::rtk_command()
            .arg(subcommand)
            .arg(&bash)
            .args(KILL_SELF)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(143), "{subcommand}: {stderr}");
        assert!(stderr.contains("signal 15"), "{subcommand}: {stderr}");
    }
}

#[test]
fn ordinary_exit_codes_pass_through_unchanged() {
    for code in [0, 1, 2, 255, 256, 1536, 1537, 3840] {
        let out = rtk_exit(code);
        assert_eq!(out.status.code(), Some(code), "exit {code}");
        assert!(
            !String::from_utf8_lossy(&out.stderr).contains("signal"),
            "exit {code}"
        );
    }
}

#[test]
fn streamed_native_exit_keeps_all_bits() {
    let out = common::rtk_command()
        .args(["err", "--", "cmd", "/d", "/c", "exit 3840"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3840));
}
