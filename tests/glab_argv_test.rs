//! Child-argv tests for `rtk glab`: which argument becomes the MR/issue identifier, and where
//! the user's `--` and rtk's own `-R`/`-g` end up. Stubs `glab` on PATH with a script that
//! records its argv, so every assertion is on what glab actually received.

#![cfg(unix)]

mod common;

fn shell_quote(path: &std::path::Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

/// Runs `rtk <args>` against a `glab` stub and returns the argv the stub received.
fn glab_argv(args: &[&str]) -> Vec<String> {
    run_with_stub(args, "").0
}

/// Runs `rtk <args>` against a `glab` stub that prints `stub_stdout`, and returns rtk's stdout.
fn glab_stdout(args: &[&str], stub_stdout: &str) -> String {
    run_with_stub(args, stub_stdout).1
}

fn run_with_stub(args: &[&str], stub_stdout: &str) -> (Vec<String>, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let argv_file = dir.path().join("argv.txt");
    let stub_path = dir.path().join("glab");

    std::fs::write(
        &stub_path,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\ncat <<'STUB_EOF'\n{}\nSTUB_EOF\nexit 0\n",
            shell_quote(&argv_file),
            stub_stdout
        ),
    )
    .expect("write stub");
    let mut perms = std::fs::metadata(&stub_path)
        .expect("stat stub")
        .permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
    std::fs::set_permissions(&stub_path, perms).expect("chmod stub");

    let path_with_stub = format!(
        "{}:{}",
        dir.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );

    let out = common::rtk_command()
        .env("PATH", path_with_stub)
        .env("LC_ALL", "C")
        .current_dir(dir.path())
        .args(args)
        .output()
        .expect("spawn rtk");

    let argv = std::fs::read_to_string(&argv_file)
        .unwrap_or_else(|e| {
            panic!(
                "read captured argv: {e}; rtk stdout={} stderr={}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            )
        })
        .lines()
        .map(str::to_string)
        .collect();
    (argv, String::from_utf8_lossy(&out.stdout).into_owned())
}

// ── identifier extraction: a flag's value is never the MR/issue id ──────

#[test]
fn mr_view_page_value_is_not_the_mr_id() {
    // `-p/--page` takes a value on `glab mr view`; the walker's list omitted it, so "2" was
    // hoisted out of the flag and re-emitted as the MR identifier.
    let argv = glab_argv(&["glab", "mr", "view", "--page", "2"]);
    assert_eq!(argv, vec!["mr", "view", "-F", "json", "--page", "2"]);
}

#[test]
fn mr_view_jq_expression_is_not_the_mr_id() {
    // `--jq` is a user-supplied projection, so rtk forwards the command untouched rather than
    // injecting `-F json` and reformatting the result as an MR summary.
    let argv = glab_argv(&["glab", "mr", "view", "--jq", ".iid"]);
    assert_eq!(argv, vec!["mr", "view", "--jq", ".iid"]);
}

#[test]
fn mr_view_jq_output_reaches_the_user_verbatim() {
    // Long enough that rtk's MR-shaped rendering of it would be the shorter output, so the
    // never-worse guard does not rescue the projection by accident.
    let payload = format!(
        "[{}]",
        (0..40)
            .map(|i| format!("\"label-number-{i:02}\""))
            .collect::<Vec<_>>()
            .join(",")
    );
    let out = glab_stdout(&["glab", "mr", "view", "--jq", ".labels"], &payload);
    assert_eq!(out.trim(), payload);
}

#[test]
fn issue_view_per_page_value_is_not_the_issue_id() {
    let argv = glab_argv(&["glab", "issue", "view", "-P", "50"]);
    assert_eq!(argv, vec!["issue", "view", "-F", "json", "-P", "50"]);
}

#[test]
fn issue_view_keeps_mixed_fenced_code_blocks() {
    let tilde = "~~~text\n<!-- keep tilde literal -->\n---\n~~~";
    let backtick = "```text\n<!-- keep backtick literal -->\n```";
    let outside = "<!-- discard outside -->";
    for (first, last) in [(tilde, backtick), (backtick, tilde)] {
        let payload = serde_json::json!({
            "iid": 42,
            "title": "Mixed code fences",
            "state": "opened",
            "description": format!("{first}\n{outside}\n{last}"),
            "ignored": "unused data ".repeat(40),
        })
        .to_string();
        let out = glab_stdout(&["glab", "issue", "view", "42"], &payload);
        assert!(out.starts_with("[open] Issue #42:"), "{out}");
        assert!(out.contains(&tilde.replace('\n', "\n    ")), "{out}");
        assert!(out.contains(&backtick.replace('\n', "\n    ")), "{out}");
        assert!(!out.contains(outside), "{out}");
    }
}

#[test]
fn mr_view_respects_attached_output_options() {
    let payload = serde_json::json!({
        "iid": 42,
        "title": "Fox River merge request",
        "state": "opened",
        "description": "description",
        "ignored": "unused data ".repeat(40),
    })
    .to_string();
    for flags in [
        &["--output", "json"][..],
        &["--output=json"],
        &["-F=json"],
        &["-Fjson"],
        &["-cFjson"],
        &["--jq=.iid"],
    ] {
        let mut args = vec!["glab", "mr", "view", "42"];
        args.extend_from_slice(flags);
        let (argv, out) = run_with_stub(&args, &payload);
        assert_eq!(argv, args[1..], "{flags:?}");
        assert_eq!(out, format!("{payload}\n"), "{flags:?}");
    }
    assert_eq!(
        glab_argv(&["glab", "mr", "view", "42", "-Rteam/Front"]),
        vec!["mr", "view", "42", "-F", "json", "-Rteam/Front"]
    );
    assert_eq!(
        glab_argv(&["glab", "mr", "view", "42", "--", "--output=json"]),
        vec!["mr", "view", "42", "-F", "json", "--", "--output=json"]
    );
}

#[test]
fn mr_view_keeps_an_explicit_id_ahead_of_a_valued_flag() {
    let argv = glab_argv(&["glab", "mr", "view", "--page", "2", "42"]);
    assert_eq!(argv, vec!["mr", "view", "42", "-F", "json", "--page", "2"]);
}

// ── `--` handling ──────────────────────────────────────────────────────

#[test]
fn glab_double_dash_before_subcommand_is_dropped() {
    // That `--` ended rtk's own option parsing. Forwarding it makes glab stop looking for a
    // subcommand and print its root help instead of the MR.
    let argv = glab_argv(&["glab", "--", "mr", "view", "42"]);
    assert_eq!(argv, vec!["mr", "view", "42", "-F", "json"]);
}

#[test]
fn glab_double_dash_after_subcommand_is_dropped() {
    // clap strips a `--` that immediately follows the subcommand too, and glab answers
    // `glab mr -- view 42` with the `mr` help instead of dispatching to `view`.
    let argv = glab_argv(&["glab", "mr", "--", "view", "42"]);
    assert_eq!(argv, vec!["mr", "view", "42", "-F", "json"]);
}

#[test]
fn glab_double_dash_after_subcommand_is_dropped_before_a_flag() {
    // glab reads everything past `--` as a positional, so this spelling is `Accepts 1 arg(s),
    // received 2` on glab 1.117 while `glab api projects/1 --paginate` works.
    let argv = glab_argv(&["glab", "api", "--", "projects/1", "--paginate"]);
    assert_eq!(argv, vec!["api", "projects/1", "--paginate"]);
}

#[test]
fn glab_double_dash_inside_trailing_region_is_preserved() {
    // An interior `--` is the user's own: rtk forwards it and lets glab answer for it.
    let argv = glab_argv(&["glab", "api", "projects/1", "--", "--paginate"]);
    assert_eq!(argv, vec!["api", "projects/1", "--", "--paginate"]);
}

#[test]
fn glab_escaped_flag_is_not_hoisted_into_flag_position() {
    // `--web` sits behind the boundary the user typed; reading it as the MR number and
    // re-emitting it ahead of the `--` would make rtk open a browser the user escaped.
    let argv = glab_argv(&["glab", "mr", "view", "--", "--web", "42"]);
    let web = argv.iter().position(|a| a == "--web").expect("--web sent");
    let boundary = argv.iter().position(|a| a == "--").expect("-- forwarded");
    assert!(
        boundary < web,
        "the escaped flag must stay behind the boundary: {argv:?}"
    );
}

#[test]
fn glab_lone_escaped_flag_is_not_hoisted_into_flag_position() {
    // Same hazard with nothing else behind the boundary: `--web` is the only escaped token, so
    // reading it as the MR number leaves it in flag position with the `--` stranded behind it.
    let argv = glab_argv(&["glab", "mr", "view", "--", "--web"]);
    assert_eq!(argv, vec!["mr", "view", "--", "--web"]);
}

#[test]
fn glab_lone_escaped_identifier_is_still_hoisted() {
    // `glab mr view -- 42` views MR 42, so unescaping a token glab reads as a positional anyway
    // is what lets rtk inject `-F json` instead of passing the command through.
    let argv = glab_argv(&["glab", "mr", "view", "--", "42"]);
    assert_eq!(argv, vec!["mr", "view", "42", "-F", "json", "--"]);
}

#[test]
fn glab_repo_flag_is_injected_before_the_boundary() {
    // glab reads everything past `--` as a positional, so an appended `-R` would arrive as two
    // extra arguments rather than as the repo flag.
    let argv = glab_argv(&["glab", "-R", "o/r", "mr", "diff", "--", "42"]);
    assert_eq!(argv, vec!["mr", "diff", "-R", "o/r", "--", "42"]);
}

#[test]
fn mr_actions_report_the_identifier_after_valued_flags() {
    let responses = [
        ("merge", "--message", "merge reason", "merged"),
        ("approve", "--sha", "adbc1234", "approved"),
        ("note", "--message", "review note", "noted"),
        ("update", "--title", "new title", "updated"),
    ];
    let verbose_response = "Processed the merge request on behalf of the requesting account.";
    for (action, flag, value, past_tense) in responses {
        let (argv, stdout) =
            run_with_stub(&["glab", "mr", action, flag, value, "42"], verbose_response);

        assert_eq!(argv, ["mr", action, flag, value, "42"]);
        assert_eq!(stdout.trim(), format!("ok {past_tense} !42"));
    }
}

#[test]
fn mr_create_preserves_the_merge_request_url() {
    let url = "https://git.example.test/owner/project/-/merge_requests/42";
    let (argv, stdout) = run_with_stub(&["glab", "mr", "create", "--title", "new change"], url);

    assert_eq!(argv, ["mr", "create", "--title", "new change"]);
    assert!(stdout.contains(url));
}

#[test]
fn ci_status_keeps_the_branch_and_labels_recognised_results() {
    let response = "          unit tests passed\n          package scan running\n";
    let (argv, stdout) = run_with_stub(&["glab", "ci", "status", "--branch", "develop"], response);

    assert_eq!(argv, ["ci", "status", "--branch", "develop"]);
    assert_eq!(
        stdout.trim(),
        "[ok] unit tests passed\n[run] package scan running"
    );
}

#[test]
fn ci_trace_keeps_the_job_failure_and_strips_runner_setup() {
    let response = include_str!("fixtures/glab_ci_trace_raw.txt");
    let (argv, stdout) = run_with_stub(&["glab", "ci", "trace", "42"], response);

    assert_eq!(argv, ["ci", "trace", "42"]);
    assert!(stdout.contains("Job failed"));
    assert!(!stdout.contains("Fetching changes with git"));
}

#[test]
fn release_commands_preserve_versions_and_release_notes() {
    let response = include_str!("fixtures/glab_release_list_raw.txt");
    let (argv, stdout) = run_with_stub(&["glab", "release", "list", "--per-page", "2"], response);
    assert_eq!(argv, ["release", "list", "--per-page", "2"]);
    assert!(stdout.starts_with("Releases\n"));
    assert!(stdout.contains("v3.2.1"));

    let response = include_str!("fixtures/glab_release_view_raw.txt");
    let (argv, stdout) = run_with_stub(&["glab", "release", "view", "v2.0.0"], response);
    assert_eq!(argv, ["release", "view", "v2.0.0"]);
    assert!(stdout.contains("Added widget support"));
    assert!(!stdout.contains("toolkit-v2.0.0.tar.gz"));
}
