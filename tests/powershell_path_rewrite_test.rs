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
        r#"git status; cat "C:\My Folder\a.txt""#,
        r#"rtk git status; rtk read "C:\My Folder\a.txt""#,
    ),
];

#[test]
fn rewrite_keeps_a_quoted_windows_path_with_spaces() {
    for (command, expected) in CASES {
        let out = common::rtk_command()
            .args(["rewrite", "--", command])
            .output()
            .expect("run rtk rewrite");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim_end(),
            *expected,
            "{command}: {out:?}"
        );
    }
}

/// The same commands through Copilot CLI's hook, whose shell tool is named
/// `powershell` on Windows: the path survives the JSON round trip too.
#[test]
fn copilot_powershell_hook_keeps_a_quoted_windows_path_with_spaces() {
    for (command, expected) in CASES {
        let root = tempfile::tempdir().expect("tempdir");
        let payload = serde_json::json!({
            "toolName": "powershell",
            "toolArgs": serde_json::json!({ "command": command }).to_string(),
        })
        .to_string();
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
        let answer: serde_json::Value = serde_json::from_slice(&out.stdout)
            .unwrap_or_else(|err| panic!("{command}: {err}: {out:?}"));
        assert_eq!(
            answer["modifiedArgs"]["command"].as_str(),
            Some(*expected),
            "{command}: {answer}"
        );
    }
}
