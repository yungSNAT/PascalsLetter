// Copyright 2026 Ryan Duguid
// SPDX-License-Identifier: Apache-2.0

//! Copilot CLI on Windows hands its PowerShell commands to the same rewriter
//! as Bash ones. A quoted Windows path with spaces must come back as the agent
//! wrote it: the quotes, the spaces and every backslash, including a trailing
//! one, which PowerShell reads literally where Bash would read an escape.

mod common;

use std::io::Write;
use std::process::Stdio;

/// Commands that are rewritten, with the path text each must keep.
const CASES: &[(&str, &str)] = &[
    (
        r#"git log -- "C:\Program Files\app\file.txt""#,
        r#"rtk git log -- "C:\Program Files\app\file.txt""#,
    ),
    (
        r#"cat "C:\My Folder\notes.txt""#,
        r#"rtk read "C:\My Folder\notes.txt""#,
    ),
    (
        r#"cat 'C:\My Folder\notes.txt'"#,
        r#"rtk read 'C:\My Folder\notes.txt'"#,
    ),
    (r#"ls "C:\My Folder\""#, r#"rtk ls "C:\My Folder\""#),
    (
        r#"git diff "C:\My Repo\a b.txt" "C:\My Repo\c d.txt""#,
        r#"rtk git diff "C:\My Repo\a b.txt" "C:\My Repo\c d.txt""#,
    ),
    (
        r#"cargo test --manifest-path "C:\My Repo\Cargo.toml""#,
        r#"rtk cargo test --manifest-path "C:\My Repo\Cargo.toml""#,
    ),
    (
        r#"cat C:\Users\me\notes.txt"#,
        r#"rtk read C:\Users\me\notes.txt"#,
    ),
    (
        r#"git log -- C:\repo\a.txt"#,
        r#"rtk git log -- C:\repo\a.txt"#,
    ),
    (
        r#"git status; cat "C:\My Folder\a.txt""#,
        r#"rtk git status; rtk read "C:\My Folder\a.txt""#,
    ),
];

/// Commands the rewriter leaves alone: `rewrite` exits 1 and the hook answers
/// nothing, so they run unchanged and unfiltered, never as a different command.
const UNCHANGED: &[&str] = &[
    r#"head -n 5 "C:\My Folder\a.txt""#,
    r#"tail -n 5 "C:\My Folder\a.txt""#,
    r#"git -C "C:\My Repo" status"#,
    r#"& "C:\Program Files\app\tool.exe" --version"#,
];

fn rewrite(command: &str) -> std::process::Output {
    common::rtk_command()
        .args(["rewrite", "--", command])
        .output()
        .expect("run rtk rewrite")
}

#[test]
fn rewrite_keeps_a_windows_path() {
    for (command, expected) in CASES {
        let out = rewrite(command);
        // 0 for an allowed rewrite, 3 for one the host still asks about.
        assert!(
            matches!(out.status.code(), Some(0 | 3)),
            "{command}: {out:?}"
        );
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim_end(),
            *expected,
            "{command}: {out:?}"
        );
    }
}

#[test]
fn rewrite_leaves_head_tail_git_dash_c_and_call_operator_alone() {
    for command in UNCHANGED {
        let out = rewrite(command);
        assert_eq!(out.status.code(), Some(1), "{command}: {out:?}");
        assert!(out.stdout.is_empty(), "{command}: {out:?}");
    }
}

/// Run `rtk hook copilot` on one payload; it must exit 0.
fn copilot_hook(payload: &str) -> std::process::Output {
    let root = tempfile::tempdir().expect("tempdir");
    let mut child = common::rtk_command_in(root.path())
        .args(["hook", "copilot"])
        .env("COPILOT_HOME", root.path().join(".copilot"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn rtk");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(payload.as_bytes())
        .expect("write payload");
    let out = child.wait_with_output().expect("wait rtk");
    assert_eq!(out.status.code(), Some(0), "{payload}: {out:?}");
    out
}

/// Run `rtk hook copilot` on one payload and parse its JSON answer.
fn copilot_hook_answer(payload: &str) -> serde_json::Value {
    let out = copilot_hook(payload);
    serde_json::from_slice(&out.stdout).unwrap_or_else(|err| panic!("{payload}: {err}: {out:?}"))
}

/// Both Copilot payload shapes for one command.
fn copilot_payloads(command: &str) -> [String; 2] {
    [
        serde_json::json!({
            "tool_name": "Bash",
            "tool_input": { "command": command },
        })
        .to_string(),
        serde_json::json!({
            "toolName": "powershell",
            "toolArgs": serde_json::json!({ "command": command }).to_string(),
        })
        .to_string(),
    ]
}

/// The hook gives no answer, so neither `updatedInput` nor `modifiedArgs`.
#[test]
fn copilot_hook_leaves_head_tail_git_dash_c_and_call_operator_alone() {
    for command in UNCHANGED {
        for payload in copilot_payloads(command) {
            let out = copilot_hook(&payload);
            assert!(out.stdout.is_empty(), "{payload}: {out:?}");
        }
    }
}

/// The same commands through Copilot CLI's current hook payload, which reports
/// its PowerShell tool as `tool_name: "Bash"` and takes the rewrite back as
/// `updatedInput`: the path survives the JSON round trip too.
#[test]
fn copilot_hook_keeps_a_windows_path() {
    for (command, expected) in CASES {
        let payload = serde_json::json!({
            "tool_name": "Bash",
            "tool_input": { "command": command },
        })
        .to_string();
        let answer = copilot_hook_answer(&payload);
        assert_eq!(
            answer["hookSpecificOutput"]["updatedInput"]["command"].as_str(),
            Some(*expected),
            "{command}: {answer}"
        );
    }
}

/// The legacy camelCase payload, whose `toolName` is `powershell` on Windows,
/// still in use by installs that have not re-run `rtk init --copilot`.
#[test]
fn copilot_legacy_powershell_hook_keeps_a_windows_path() {
    for (command, expected) in CASES {
        let payload = serde_json::json!({
            "toolName": "powershell",
            "toolArgs": serde_json::json!({ "command": command }).to_string(),
        })
        .to_string();
        let answer = copilot_hook_answer(&payload);
        assert_eq!(
            answer["modifiedArgs"]["command"].as_str(),
            Some(*expected),
            "{command}: {answer}"
        );
    }
}
