// Unix only: on Windows the home and configuration directories are known folders, which
// the environment cannot redirect.
#![cfg(unix)]
//! `rtk init -g` says the Claude Code hook is registered only when settings.json
//! holds it, and `rtk init --show` agrees with what init printed.

use std::path::Path;
use std::process::{Command, Stdio};

mod common;

/// rtk's stdout for `args`, with `home` as its home and no terminal, so the
/// settings.json prompt defaults to No.
fn run(home: &Path, args: &[&str]) -> String {
    run_with(common::rtk_command_in(home), args)
}

/// [`run`], by `rtk`.
fn run_with(mut rtk: Command, args: &[&str]) -> String {
    let out = rtk
        .args(args)
        .stdin(Stdio::null())
        .output()
        .expect("run rtk");
    assert_eq!(out.status.code(), Some(0), "rtk {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn a_declined_settings_patch_is_not_reported_as_registered() {
    let home = common::tempdir();

    let init = run(home.path(), &["init", "-g"]);
    assert!(!init.contains("RTK hook registered"), "{init}");
    assert!(init.contains("RTK hook not registered"), "{init}");
    assert!(!home.path().join(".claude/settings.json").exists());

    let show = run(home.path(), &["init", "--show"]);
    assert!(show.contains("[--] Hook: not found"), "{show}");
}

#[test]
fn an_accepted_settings_patch_is_reported_as_registered() {
    let home = common::tempdir();

    let init = run(home.path(), &["init", "-g", "--auto-patch"]);
    assert!(init.contains("RTK hook registered (global)."), "{init}");
    assert!(!init.contains("RTK hook not registered"), "{init}");

    let show = run(home.path(), &["init", "--show"]);
    assert!(show.contains("[ok] Hook:"), "{show}");
}

#[test]
fn show_distinguishes_empty_settings_from_invalid_json() {
    let home = common::tempdir();
    let claude = home.path().join(".claude");
    std::fs::create_dir(&claude).expect("create Claude fixture directory");
    let settings = claude.join("settings.json");

    for (contents, expected) in [
        (" \n", "[--] settings.json: empty"),
        (
            "{\"hooks\":",
            "[warn] settings.json: exists but invalid JSON",
        ),
    ] {
        std::fs::write(&settings, contents).expect("write fixture settings");
        let show = run(home.path(), &["init", "--show"]);
        assert!(show.contains(expected), "expected {expected:?} in {show}");
        assert_eq!(
            std::fs::read_to_string(&settings).expect("read fixture settings"),
            contents
        );
    }
}

#[test]
fn show_explains_why_a_legacy_hook_needs_an_upgrade() {
    use std::os::unix::fs::PermissionsExt;

    let home = common::tempdir();
    let hooks = home.path().join(".claude/hooks");
    std::fs::create_dir_all(&hooks).expect("create fixture hooks directory");
    let hook = hooks.join("rtk-rewrite.sh");
    let guarded = "#!/bin/sh\n# rtk-hook-version: 2\ncommand -v rtk\ncommand -v jq\nrtk rewrite\n";

    for (mode, script, expected) in [
        (0o600, guarded, "NOT executable - run: chmod +x"),
        (0o700, "#!/bin/sh\n", "outdated — run `rtk init -g`"),
        (0o700, guarded, "legacy script v2 — run `rtk init -g`"),
        (0o700, "#!/bin/sh\nrtk rewrite\n", "no guards - outdated"),
    ] {
        std::fs::write(&hook, script).expect("write fixture hook");
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(mode))
            .expect("set fixture hook mode");
        let show = run(home.path(), &["init", "--show"]);
        assert!(show.contains(expected), "expected {expected:?} in {show}");
        assert!(
            show.contains("[warn] Integrity: no baseline hash"),
            "{show}"
        );
    }
}

/// `rtk init -g --auto-patch` under a user pipeline that needs no hook event,
/// with `settings` as an existing settings.json: the home and init's stdout.
#[cfg(feature = "engine")]
fn init_without_hook_events(settings: Option<&str>) -> (tempfile::TempDir, String) {
    let home = common::tempdir();
    let config = home.path().join("config");
    std::fs::create_dir_all(&config).expect("mkdir config");
    std::fs::write(
        config.join("pipeline.toml"),
        "schema_version = 1\n[pipeline]\nname = \"no-hook\"\n[override.rtk-rewrite]\nenabled = false\n",
    )
    .expect("write pipeline");
    if let Some(settings) = settings {
        std::fs::create_dir_all(home.path().join(".claude")).expect("mkdir .claude");
        std::fs::write(home.path().join(".claude/settings.json"), settings)
            .expect("write settings");
    }
    let mut rtk = common::rtk_command_in(home.path());
    rtk.env("RTK_CONFIG_DIR", &config);
    let init = run_with(rtk, &["init", "-g", "--auto-patch"]);
    (home, init)
}

/// A pipeline that needs no hook event leaves settings.json untouched, and init
/// says the hook is not needed rather than that it is registered.
#[cfg(feature = "engine")]
#[test]
fn a_pipeline_without_hook_events_is_reported_as_not_needing_the_hook() {
    let (home, init) = init_without_hook_events(None);
    assert!(init.contains("requires no hook events"), "{init}");
    assert!(
        init.contains("RTK hook not needed: the active pipeline requires no hook events."),
        "{init}"
    );
    assert!(!init.contains("RTK hook registered"), "{init}");
    assert!(!init.contains("hook already present"), "{init}");
    assert!(!init.contains("RTK hook not registered"), "{init}");
    assert!(!home.path().join(".claude/settings.json").exists());
}

/// A hook registered before the pipeline stopped needing it stays, and init
/// does not call it unregistered.
#[cfg(feature = "engine")]
#[test]
fn a_hook_the_pipeline_no_longer_needs_is_not_reported_as_unregistered() {
    let settings = r#"{"hooks":{"PreToolUse":[{"matcher":"Bash","hooks":[{"type":"command","command":"rtk hook claude"}]}]}}"#;
    let (home, init) = init_without_hook_events(Some(settings));
    assert!(
        init.contains("PreToolUse no longer required by the pipeline"),
        "{init}"
    );
    assert!(init.contains("RTK hook not needed"), "{init}");
    assert!(!init.contains("RTK hook not registered"), "{init}");
    assert!(!init.contains("RTK hook registered"), "{init}");
    assert_eq!(
        std::fs::read_to_string(home.path().join(".claude/settings.json")).expect("settings"),
        settings
    );
}
