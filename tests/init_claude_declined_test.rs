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

#[test]
fn show_reports_project_instructions_and_cursor_script_permissions() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    let home = common::tempdir();
    let instructions = home.path().join("project/CLAUDE.md");
    fs::create_dir(home.path().join("project")).expect("create the fixture project");
    let hooks = home.path().join(".cursor/hooks");
    fs::create_dir_all(&hooks).expect("create the fixture hooks directory");
    let script = hooks.join("rtk-rewrite.sh");
    let contents = "#!/bin/sh\nexit 0\n";
    fs::write(&script, contents).expect("write the fixture hook");

    for (text, mode, local, cursor) in [
        (
            "Use rtk for read commands.\n",
            0o600,
            "Local (./CLAUDE.md): rtk enabled",
            "NOT executable",
        ),
        (
            "Keep a copy of the ledger.\n",
            0o700,
            "Local (./CLAUDE.md): exists but rtk not configured",
            "(legacy script — run `rtk init -g --agent cursor` to upgrade)",
        ),
    ] {
        fs::write(&instructions, text).expect("write project instructions");
        fs::set_permissions(&script, fs::Permissions::from_mode(mode)).expect("set fixture mode");
        let show = run(home.path(), &["init", "--show"]);
        assert!(show.contains(local), "{show}");
        let hook_status = show
            .lines()
            .find(|line| line.contains("Cursor hook:"))
            .expect("show Cursor hook status");
        assert!(hook_status.contains(cursor), "{show}");
        assert_eq!(
            fs::read_to_string(&script).expect("read fixture hook"),
            contents
        );
        assert_eq!(
            fs::read_to_string(&instructions).expect("read project instructions"),
            text
        );
    }
}

#[test]
fn dry_run_describes_the_existing_legacy_tee_state() {
    use std::fs;

    let notices = [
        "Recent tee .log files were found",
        "Legacy [tee] config detected",
        "Legacy [tee] values are still applied",
    ];
    for (contents, has_log, expected) in [
        ("[retriever]\nmode = \"sqlite\"\n", true, notices[0]),
        ("[tee]\nenabled = true\n", false, notices[1]),
        (
            "[retriever]\nretention_days = 90\n\n[tee]\nmax_files = 100\n",
            false,
            notices[2],
        ),
    ] {
        let home = common::tempdir();
        let config_root = if cfg!(target_os = "macos") {
            "Library/Application Support"
        } else {
            ".config"
        };
        let config = home.path().join(config_root).join("rtk/config.toml");
        fs::create_dir_all(config.parent().expect("config directory"))
            .expect("create the fixture configuration directory");
        fs::write(&config, contents).expect("write recovery settings");
        if has_log {
            let log = home.path().join("rtk/tee/ledger.log");
            fs::create_dir_all(log.parent().expect("tee directory")).expect("create tee fixture");
            fs::write(&log, "Recover this output.\n").expect("write a recent log");
        }

        let output = run(home.path(), &["init", "-g", "--dry-run", "--no-patch"]);
        for notice in notices {
            assert_eq!(output.contains(notice), notice == expected, "{output}");
        }
        assert_eq!(
            fs::read_to_string(&config).expect("read recovery settings"),
            contents
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn init_records_the_terminal_telemetry_choice_and_does_not_ask_again() {
    use std::fs;

    for (answer, accepted, message) in [
        (b" YeS \n".as_slice(), true, "Telemetry enabled."),
        (b"\n".as_slice(), false, "Telemetry disabled."),
    ] {
        let home = common::tempdir();
        let data = home.path().join("rtk");
        fs::create_dir_all(&data).expect("create the fixture data directory");
        // Keep the ping scheduler idle even in builds with a telemetry URL.
        fs::write(data.join(".telemetry_last_ping"), b"").expect("mark a recent ping");
        let config = home.path().join(".config/rtk/config.toml");
        let terminal_init = || {
            let mut rtk = common::rtk_command_in(home.path());
            rtk.args(["init", "-g", "--auto-patch"])
                .env_remove("RTK_TELEMETRY_DISABLED");
            rtk
        };

        let first = common::tty::run(terminal_init(), answer);
        assert!(first.success, "{}\n{}", first.screen, first.stderr);
        assert!(
            first.stderr.contains("Enable anonymous telemetry? [y/N]"),
            "{}",
            first.stderr
        );
        assert!(first.stderr.contains(message), "{}", first.stderr);

        let saved = fs::read_to_string(&config).expect("read saved consent");
        let parsed: toml::Value = toml::from_str(&saved).expect("parse saved config");
        let telemetry = &parsed["telemetry"];
        assert_eq!(telemetry["enabled"].as_bool(), Some(accepted));
        assert_eq!(telemetry["consent_given"].as_bool(), Some(accepted));
        let consent_date = telemetry["consent_date"]
            .as_str()
            .expect("record the consent date")
            .parse::<toml::value::Datetime>()
            .expect("parse the consent timestamp");
        assert!(
            consent_date.date.is_some()
                && consent_date.time.is_some()
                && consent_date.offset.is_some(),
            "expected a dated timestamp with an offset: {consent_date}"
        );

        let again = common::tty::run(terminal_init(), if accepted { b"n\n" } else { b"y\n" });
        assert!(again.success, "{}\n{}", again.screen, again.stderr);
        assert!(
            !again.stderr.contains("Enable anonymous telemetry?"),
            "{}",
            again.stderr
        );
        assert_eq!(
            fs::read_to_string(&config).expect("read saved consent"),
            saved
        );
    }
}

#[cfg(all(target_os = "linux", feature = "engine"))]
mod onramp {
    use super::*;
    use std::fs;

    const PROXY_BASE: &str = "http://127.0.0.1:8080";

    fn registered_home(home: &Path) -> std::path::PathBuf {
        run(home, &["init", "-g", "--auto-patch"]);
        let settings = home.join(".claude/settings.json");
        let bytes = fs::read(&settings).expect("read registered settings");
        let mut root: serde_json::Value = serde_json::from_slice(&bytes).expect("parse settings");
        root["env"] = serde_json::json!({"ANTHROPIC_BASE_URL": "https://gateway.example.test"});
        fs::write(
            &settings,
            serde_json::to_vec(&root).expect("serialise settings"),
        )
        .expect("write fixture gateway settings");

        // Use an inert file to represent an installed daemon.
        let bin = home.join("bin");
        fs::create_dir(&bin).expect("create a fixture bin directory");
        let built = common::rtk_command();
        fs::copy(built.get_program(), bin.join("rtk")).expect("copy the built rtk");
        fs::write(bin.join("rtk-proxy"), b"fixture proxy").expect("write fixture proxy");
        settings
    }

    fn terminal_init(home: &Path, replies: &[u8]) -> common::tty::Run {
        let bin = home.join("bin");
        let mut rtk = Command::new(bin.join("rtk"));
        common::isolate_rtk_in(&mut rtk, home);
        rtk.args(["init", "-g"]).env("PATH", bin);
        let output = common::tty::run(rtk, replies);
        assert!(output.success, "{}\n{}", output.screen, output.stderr);
        output
    }

    fn init(home: &Path, replies: &[u8]) -> common::tty::Run {
        let output = terminal_init(home, replies);
        assert!(
            output.stderr.contains("Replace it with the RTK proxy?"),
            "{}",
            output.stderr
        );
        output
    }

    #[test]
    fn declining_proxy_replacement_or_entering_an_invalid_choice_preserves_routing() {
        for (replies, message) in [
            (b"n\n\n".as_slice(), "Skipped — enable later"),
            (
                b"yes\n4\n\n".as_slice(),
                "Unrecognized `4` — nothing changed",
            ),
        ] {
            let home = common::tempdir();
            let settings = registered_home(home.path());
            let before = fs::read(&settings).expect("read fixture gateway settings");

            let result = init(home.path(), replies);
            assert!(result.screen.contains(message), "{}", result.screen);
            assert_eq!(fs::read(&settings).expect("read gateway settings"), before);
            assert!(!home.path().join(".config/rtk/pipeline.toml").exists());
        }
    }

    #[test]
    fn session_autostart_keeps_user_hooks_and_is_only_registered_once() {
        let home = common::tempdir();
        let settings = registered_home(home.path());
        let mut expected: serde_json::Value =
            serde_json::from_slice(&fs::read(&settings).expect("read settings"))
                .expect("parse settings");
        expected["env"]["OTHER_SETTING"] = serde_json::json!("keep");
        expected["hooks"]["SessionStart"] = serde_json::json!([{
            "hooks": [{"type": "command", "command": "echo user-start"}]
        }]);
        let before = serde_json::to_vec(&expected).expect("serialise settings");
        fs::write(&settings, &before).expect("write user hook and environment");

        let result = init(home.path(), b"yes\n1\nn\n");
        assert!(
            result.screen.contains("SessionStart hook registered"),
            "{}",
            result.screen
        );
        expected["env"]["ANTHROPIC_BASE_URL"] = serde_json::json!(PROXY_BASE);
        expected["hooks"]["SessionStart"]
            .as_array_mut()
            .expect("session hooks")
            .push(serde_json::json!({
                "hooks": [{"type": "command", "command": "rtk hook claude"}]
            }));
        let saved = fs::read(&settings).expect("read updated settings");
        let actual: serde_json::Value = serde_json::from_slice(&saved).expect("parse settings");
        assert_eq!(actual, expected);
        assert_eq!(
            fs::read(settings.with_extension("json.bak")).expect("read backup"),
            before
        );
        let pipeline = fs::read_to_string(home.path().join(".config/rtk/pipeline.toml"))
            .expect("read created pipeline");
        let pipeline: toml::Value = toml::from_str(&pipeline).expect("parse pipeline");
        assert_eq!(pipeline["pipeline"]["extends"].as_str(), Some("rtk:proxy"));

        let again = terminal_init(home.path(), b"n\n");
        assert!(
            !again.stderr.contains("How should the daemon come back"),
            "{}",
            again.stderr
        );
        assert_eq!(
            fs::read(&settings).expect("read settings after repeat init"),
            saved
        );
    }

    #[test]
    fn export_only_preserves_existing_routing_and_pipeline() {
        let home = common::tempdir();
        let settings = registered_home(home.path());
        let mut root: serde_json::Value =
            serde_json::from_slice(&fs::read(&settings).expect("read settings"))
                .expect("parse settings");
        root["env"]["ANTHROPIC_BASE_URL"] = serde_json::json!(PROXY_BASE);
        let before = serde_json::to_vec(&root).expect("serialise configured settings");
        fs::write(&settings, &before).expect("write configured settings");
        let pipeline = home.path().join(".config/rtk/pipeline.toml");
        let existing = b"schema_version = 1\n\n[pipeline]\nextends = \"rtk:default\"\n";
        fs::write(&pipeline, existing).expect("write existing pipeline");

        let result = terminal_init(home.path(), b"3\nn\n");
        assert!(
            result.stderr.contains("nothing restarts the daemon"),
            "{}",
            result.stderr
        );
        assert!(
            !result.stderr.contains("Replace it with the RTK proxy?"),
            "{}",
            result.stderr
        );
        assert!(
            result
                .screen
                .contains(&format!("export ANTHROPIC_BASE_URL={PROXY_BASE}")),
            "{}",
            result.screen
        );
        assert!(
            result.screen.contains("Add `extends = \"rtk:proxy\"`"),
            "{}",
            result.screen
        );
        assert_eq!(fs::read(&settings).expect("read settings"), before);
        assert_eq!(
            fs::read(&pipeline).expect("read existing pipeline"),
            existing
        );
    }

    #[test]
    fn missing_proxy_keeps_the_existing_gateway() {
        let home = common::tempdir();
        let settings = registered_home(home.path());
        let before = fs::read(&settings).expect("read gateway settings");
        fs::remove_file(home.path().join("bin/rtk-proxy")).expect("remove fixture proxy");

        let result = terminal_init(home.path(), b"n\n");
        assert!(
            result.stderr.contains("rtk-proxy is not installed"),
            "{}",
            result.stderr
        );
        assert!(
            !result.stderr.contains("Replace it with the RTK proxy?"),
            "{}",
            result.stderr
        );
        assert_eq!(fs::read(&settings).expect("read settings"), before);
        assert!(!home.path().join(".config/rtk/pipeline.toml").exists());
    }

    #[test]
    fn accepting_delegation_creates_a_pipeline_and_preserves_an_existing_one() {
        for existing in [
            None,
            Some("schema_version = 1\n\n[pipeline]\nextends = \"rtk:default\"\n"),
        ] {
            let home = common::tempdir();
            let settings = registered_home(home.path());
            let before = fs::read(&settings).expect("read fixture gateway settings");
            let pipeline = home.path().join(".config/rtk/pipeline.toml");
            if let Some(contents) = existing {
                fs::write(&pipeline, contents).expect("write fixture pipeline");
            }

            let result = init(home.path(), b"n\ny\n");
            assert!(
                result.stderr.contains("Delegate oversize reads"),
                "{}",
                result.stderr
            );
            assert_eq!(fs::read(&settings).expect("read gateway settings"), before);
            let contents = fs::read_to_string(&pipeline).expect("read pipeline");
            if let Some(previous) = existing {
                assert_eq!(contents, previous);
                assert!(
                    result
                        .screen
                        .contains("Merge this into your pipeline.toml:"),
                    "{}",
                    result.screen
                );
            } else {
                let parsed: toml::Value = toml::from_str(&contents).expect("parse adoption file");
                assert_eq!(
                    parsed["pipeline"]["extends"].as_str(),
                    Some("rtk:delegate-reads")
                );
                assert_eq!(
                    parsed["task"]["bulk-read"]["upstream"].as_str(),
                    Some("flash")
                );
                assert!(
                    result
                        .screen
                        .contains("created with the rtk:delegate-reads adoption block"),
                    "{}",
                    result.screen
                );
            }
        }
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
