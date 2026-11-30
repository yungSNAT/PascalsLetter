//! Integration test: `rtk session` sets Bash against all tool output, the
//! denominator `rtk gain` lacks. Runs the binary over fixture logs, so it reads
//! the figure the user sees.

use serde_json::{Value, json};
use std::fs;
use std::path::Path;
use std::process::Command;

mod common;

fn tool_call(id: &str, name: &str, input: Value) -> String {
    json!({"type": "assistant", "message": {"role": "assistant", "content": [
        {"type": "tool_use", "id": id, "name": name, "input": input}
    ]}})
    .to_string()
}

fn tool_result(id: &str, content: Value) -> String {
    json!({"type": "user", "message": {"role": "user", "content": [
        {"type": "tool_result", "tool_use_id": id, "content": content}
    ]}})
    .to_string()
}

fn write_log(claude_dir: &Path, relative_path: &str, lines: &[String]) {
    let path = claude_dir.join("projects/-proj").join(relative_path);
    fs::create_dir_all(path.parent().expect("log has a parent")).expect("create log folder");
    fs::write(path, lines.join("\n")).expect("write log");
}

fn rtk_session(claude_dir: &Path) -> String {
    let mut cmd = common::rtk_command();
    cmd.arg("session").env("CLAUDE_CONFIG_DIR", claude_dir);
    session_stdout(cmd)
}

fn session_stdout(mut cmd: Command) -> String {
    let output = cmd.output().expect("spawn rtk session");
    assert!(
        output.status.success(),
        "rtk session failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).into_owned()
}

#[test]
fn share_counts_every_tool_in_both_content_forms_and_sessions_without_bash() {
    let claude_dir = common::tempdir();

    // Read logs a string, an MCP tool an array of blocks. The image is not text.
    write_log(
        claude_dir.path(),
        "with-bash.jsonl",
        &[
            tool_call("b1", "Bash", json!({"command": "git status"})),
            tool_result("b1", json!("x".repeat(100))),
            tool_call("r1", "Read", json!({"file_path": "/tmp/foo"})),
            tool_result("r1", json!("x".repeat(300))),
            tool_call("m1", "mcp__docs__fetch", json!({})),
            tool_result(
                "m1",
                json!([
                    {"type": "text", "text": "x".repeat(200)},
                    {"type": "image", "source": {"data": "x".repeat(5000)}},
                ]),
            ),
        ],
    );
    // The table skips a session with no Bash, but its output still counts.
    write_log(
        claude_dir.path(),
        "no-bash.jsonl",
        &[
            tool_call("g1", "Grep", json!({"pattern": "TODO"})),
            tool_result("g1", json!("x".repeat(400))),
        ],
    );
    // Subagent logs are left out, as the table leaves them out.
    write_log(
        claude_dir.path(),
        "parent/subagents/agent-1.jsonl",
        &[
            tool_call("b2", "Bash", json!({"command": "git log"})),
            tool_result("b2", json!("x".repeat(9000))),
        ],
    );

    let stdout = rtk_session(claude_dir.path());

    assert!(
        stdout.contains("Bash share of tool output: 10% (100 of 1.0K bytes, 2 of 2 sessions)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Only Bash reaches RTK's default hook"),
        "{stdout}"
    );
    assert!(
        stdout.contains("Images and subagent logs are not counted."),
        "{stdout}"
    );
}

#[test]
fn breakdown_ranks_tools_and_bash_programs_with_estimated_tokens() {
    let claude_dir = common::tempdir();
    write_log(
        claude_dir.path(),
        "session.jsonl",
        &[
            tool_call("b1", "Bash", json!({"command": "cd app && cargo test"})),
            tool_result("b1", json!("x".repeat(4000))),
            tool_call("b2", "Bash", json!({"command": "rtk git status"})),
            tool_result("b2", json!("x".repeat(400))),
            tool_call("r1", "Read", json!({"file_path": "/tmp/foo"})),
            tool_result("r1", json!("x".repeat(1600))),
        ],
    );

    let stdout = rtk_session(claude_dir.path());
    let lines: Vec<&str> = stdout.lines().collect();
    let at = lines
        .iter()
        .position(|l| *l == "Tool output by tool, last 30 days (1 of 1 sessions):")
        .unwrap_or_else(|| panic!("no tool table: {stdout}"));
    let row = |i: usize| lines[at + i].split_whitespace().collect::<Vec<_>>();

    assert_eq!(row(2), ["Bash", "2", "1.1K", "73%"], "{stdout}");
    assert_eq!(row(3), ["Read", "1", "400", "27%"], "{stdout}");
    assert_eq!(lines[at + 4], "Bash output by program:", "{stdout}");
    // The fresh tracking database has no savings, so each program saved 0.
    assert_eq!(row(6), ["cargo", "1", "1.0K", "0"], "{stdout}");
    assert_eq!(row(7), ["git", "1", "100", "0"], "{stdout}");
    assert!(stdout.contains("estimated as text bytes / 4"), "{stdout}");
}

#[test]
fn breakdown_joins_savings_to_the_program_rtk_ran_it_as() {
    let root = common::tempdir();
    let claude_dir = root.path().join("claude");
    write_log(
        &claude_dir,
        "session.jsonl",
        &[
            // The hook runs `cat` and `head` as `rtk read`, and RTK records them so.
            tool_call("c1", "Bash", json!({"command": "cat src/main.rs"})),
            tool_result("c1", json!("x".repeat(400))),
            tool_call("c2", "Bash", json!({"command": "head -20 src/main.rs"})),
            tool_result("c2", json!("x".repeat(400))),
            tool_call("c3", "Bash", json!({"command": "rg foo src"})),
            tool_result("c3", json!("x".repeat(400))),
            tool_call(
                "c4",
                "Bash",
                json!({"command": "MSG=\"hello world\" cargo test"}),
            ),
            tool_result("c4", json!("x".repeat(800))),
            // Array-form content counts in both tables alike.
            tool_call("c5", "Bash", json!({"command": "git status"})),
            tool_result("c5", json!([{"type": "text", "text": "x".repeat(1200)}])),
        ],
    );
    let session = || {
        let mut cmd = common::rtk_command_in(root.path());
        cmd.arg("session").env("CLAUDE_CONFIG_DIR", &claude_dir);
        session_stdout(cmd)
    };
    // The first run creates the tracking database.
    session();
    let db = rusqlite::Connection::open(root.path().join("rtk").join("history.db"))
        .expect("open tracking db");
    for (cmd, input, output) in [
        ("rtk read", 6000, 1000),
        ("rtk rg", 3000, 1000),
        ("rtk cargo test", 5000, 1000),
        ("rtk git status", 2000, 1000),
    ] {
        db.execute(
            "INSERT INTO commands (timestamp, original_cmd, rtk_cmd, project_path,
                 input_tokens, output_tokens, saved_tokens, savings_pct, exec_time_ms)
             VALUES (strftime('%Y-%m-%dT%H:%M:%SZ', 'now'), ?1, ?1, '/p', ?2, ?3, ?4, 50.0, 12)",
            rusqlite::params![cmd, input, output, input - output],
        )
        .expect("record a command");
    }

    let stdout = session();
    let lines: Vec<&str> = stdout.lines().collect();
    let row = |at: usize| lines[at].split_whitespace().collect::<Vec<_>>();
    let tools = lines
        .iter()
        .position(|l| l.starts_with("Tool output by tool, last 30 days"))
        .unwrap_or_else(|| panic!("no tool table: {stdout}"));
    assert_eq!(row(tools + 2), ["Bash", "5", "800", "100%"], "{stdout}");
    let programs = lines
        .iter()
        .position(|l| *l == "Bash output by program:")
        .unwrap_or_else(|| panic!("no program table: {stdout}"));
    assert_eq!(row(programs + 2), ["git", "1", "300", "1.0K"], "{stdout}");
    assert_eq!(row(programs + 3), ["cargo", "1", "200", "4.0K"], "{stdout}");
    assert_eq!(row(programs + 4), ["read", "2", "200", "5.0K"], "{stdout}");
    assert_eq!(row(programs + 5), ["rg", "1", "100", "2.0K"], "{stdout}");
}
