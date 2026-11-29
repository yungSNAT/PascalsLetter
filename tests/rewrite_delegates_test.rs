//! Every delegate that hands a command to `rtk rewrite` must end the option
//! list with `--` first. Without it, a command that reads as an option of
//! `rtk rewrite` itself (`--help`, `-h`) is parsed by clap, which prints usage
//! text and exits 0, the "rewrite, allowed" answer, so the delegate runs the
//! usage text as the command (rtk-ai/rtk#5127).
mod common;

use std::path::Path;

/// Each delegate and the exact call it must make.
const DELEGATES: &[(&str, &str)] = &[
    (
        "hooks/hermes/rtk-rewrite/__init__.py",
        r#"[_rtk_path, "rewrite", "--", command]"#,
    ),
    ("hooks/pi/rtk.ts", r#"pi.exec(rtk, ["rewrite", "--", cmd]"#),
    (
        "openclaw/index.ts",
        r#"execFileSync(rtk, ["rewrite", "--", command]"#,
    ),
    (
        "bench/output-tokens/src/main.rs",
        r#"ask.args(["rewrite", "--", &command.run])"#,
    ),
];

#[test]
fn every_rewrite_delegate_ends_options_before_the_command() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let missing: Vec<&str> = DELEGATES
        .iter()
        .filter(|(file, call)| {
            let source = std::fs::read_to_string(root.join(file))
                .unwrap_or_else(|err| panic!("read {file}: {err}"));
            !source.contains(call)
        })
        .map(|(file, _)| *file)
        .collect();
    assert!(
        missing.is_empty(),
        "these delegates call `rtk rewrite` without `--` before the command: {missing:?}"
    );
}

/// The contract the delegates rely on: after `--`, an option-shaped command
/// is a command to look up, not a flag of `rtk rewrite`, so it gets no
/// rewrite and no usage text.
#[test]
fn rewrite_after_double_dash_treats_an_option_as_the_command() {
    for command in ["--help", "-h"] {
        let output = common::rtk_command()
            .args(["rewrite", "--", command])
            .output()
            .expect("run rtk rewrite");
        assert_ne!(output.status.code(), Some(0), "{command}: {output:?}");
        assert!(output.stdout.is_empty(), "{command}: {output:?}");
    }
}

/// The OpenCode plugin calls `rtk hook opencode [--agent <name>] -- <command>`.
/// After `--`, an option-shaped command is judged as a command: no usage text,
/// and `--agent=plan` neither sets nor repeats the agent (a repeat would be a
/// usage error).
#[test]
fn hook_opencode_after_double_dash_treats_an_option_as_the_command() {
    for args in [
        &["hook", "opencode", "--", "--agent=plan"][..],
        &["hook", "opencode", "--agent", "build", "--", "--agent=plan"],
        &["hook", "opencode", "--", "--help"],
    ] {
        let output = common::rtk_command()
            .args(args)
            .output()
            .expect("run rtk hook opencode");
        assert_eq!(output.status.code(), Some(0), "{args:?}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout).trim_end(),
            "{}",
            "{args:?}: {output:?}"
        );
    }
}

/// The double dash itself is not part of the command: an ordinary command
/// after it is rewritten as it is without one.
#[test]
fn rewrite_after_double_dash_rewrites_an_ordinary_command() {
    let output = common::rtk_command()
        .args(["rewrite", "--", "git status"])
        .output()
        .expect("run rtk rewrite");
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim_end(),
        "rtk git status",
        "{output:?}"
    );
}
