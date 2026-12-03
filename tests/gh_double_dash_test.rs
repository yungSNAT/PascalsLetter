//! Argument forwarding and output filtering for `rtk gh`.
//!
//! clap carves the `subcommand` positional out of the same trailing
//! region as `args`. Restoring the stripped `--` over `args` alone shifts the region one token
//! and duplicates the subcommand. The terminator clap strips belongs to rtk. Every later
//! `--` belongs to gh.

#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::process::Output;

fn run_gh(args: &[&str], reply: &str, code: i32) -> (Vec<String>, Output) {
    let dir = tempfile::tempdir().expect("tempdir");
    let argv_file = dir.path().join("argv.txt");
    let stub = dir.path().join("gh");
    std::fs::write(
        &stub,
        r#"#!/bin/sh
printf '%s\n' "$@" > "$GH_TEST_ARGS"
printf '%s' "$GH_TEST_REPLY"
if [ "$GH_TEST_STATUS" -ne 0 ]; then
    printf 'gh diagnostic\n' >&2
fi
exit "$GH_TEST_STATUS"
"#,
    )
    .expect("write stub");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");

    // Even tests of merge and comment can only resolve the stub.
    let out = common::rtk_command()
        .env("PATH", dir.path())
        .env("GH_TEST_ARGS", &argv_file)
        .env("GH_TEST_REPLY", reply)
        .env("GH_TEST_STATUS", code.to_string())
        .env("LC_ALL", "C")
        .current_dir(dir.path())
        .args(args)
        .output()
        .expect("spawn rtk");

    let argv = std::fs::read_to_string(&argv_file)
        .unwrap_or_else(|e| panic!("read captured argv: {e}; rtk output: {out:?}"))
        .lines()
        .map(str::to_string)
        .collect();
    (argv, out)
}

fn gh_argv(args: &[&str]) -> Vec<String> {
    run_gh(args, "", 0).0
}

fn filtered(args: &[&str], expected: &[&str], reply: &str) -> String {
    let (argv, out) = run_gh(args, reply, 0);
    assert_eq!(argv, expected, "{args:?}");
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn gh_double_dash_before_subcommand_is_dropped() {
    // gh 2.46 and 2.100 both answer `gh -- pr view 42` with `unknown command "pr" for "gh"`,
    // and the subcommand must reach gh once, not twice.
    let argv = gh_argv(&["gh", "--", "pr", "view", "42"]);
    assert_eq!(argv[..3], ["pr", "view", "42"]);
    assert!(
        !argv.iter().any(|a| a == "--"),
        "rtk's own terminator must not reach gh: {argv:?}"
    );
}

#[test]
fn gh_double_dash_after_subcommand_is_dropped() {
    let argv = gh_argv(&["gh", "api", "--", "repos/o/r"]);
    assert_eq!(argv, vec!["api", "repos/o/r"]);
}

#[test]
fn gh_double_dash_after_subcommand_is_dropped_before_a_flag() {
    // gh reads everything past `--` as a positional, so this spelling is `accepts 1 arg(s),
    // received 3` on gh 2.46 and 2.100 while `gh api repos/o/r --jq .name` works.
    let argv = gh_argv(&["gh", "api", "--", "repos/o/r", "--jq", ".name"]);
    assert_eq!(argv, vec!["api", "repos/o/r", "--jq", ".name"]);
}

#[test]
fn gh_double_dash_inside_trailing_region_is_preserved() {
    let argv = gh_argv(&["gh", "api", "repos/o/r", "--", "--jq", ".name"]);
    assert_eq!(argv, vec!["api", "repos/o/r", "--", "--jq", ".name"]);
}

#[test]
fn gh_escaped_flag_is_not_hoisted_into_flag_position() {
    // `--watch` sits behind the boundary the user typed; reading it as the PR number and
    // re-emitting it ahead of the `--` would make rtk run a blocking watch the user escaped.
    let argv = gh_argv(&["gh", "pr", "checks", "--", "--watch", "42"]);
    let watch = argv
        .iter()
        .position(|a| a == "--watch")
        .expect("--watch forwarded");
    let boundary = argv.iter().position(|a| a == "--").expect("-- forwarded");
    assert!(
        boundary < watch,
        "the escaped flag must stay behind the boundary: {argv:?}"
    );
}

#[test]
fn gh_lone_escaped_flag_is_not_hoisted_into_flag_position() {
    // Nothing else trails the boundary, so counting escaped tokens cannot tell this apart from
    // an escaped PR number, and hoisting it runs the blocking watch the user escaped.
    let argv = gh_argv(&["gh", "pr", "checks", "--", "--watch"]);
    assert_eq!(argv, vec!["pr", "checks", "--", "--watch"]);
}

#[test]
fn gh_lone_escaped_flag_is_not_hoisted_on_the_run_grammar() {
    let argv = gh_argv(&["gh", "run", "view", "--", "--log"]);
    assert_eq!(argv, vec!["run", "view", "--", "--log"]);
}

#[test]
fn gh_lone_escaped_identifier_is_still_hoisted() {
    // Unescaping a token gh reads as a positional anyway is what lets rtk inject `--json`
    // rather than pass the command through.
    let argv = gh_argv(&["gh", "pr", "view", "--", "42"]);
    assert_eq!(argv[..3], ["pr", "view", "42"]);
    assert!(
        argv.iter().any(|a| a == "--json"),
        "the escaped identifier must still be hoisted: {argv:?}"
    );
}

#[test]
fn gh_view_preserves_comments_with_each_flag_spelling() {
    for command in ["issue", "pr"] {
        for flag in ["--comments", "-c", "--comments=true", "-c=true"] {
            let argv = gh_argv(&["gh", command, "view", "42", flag]);
            assert_eq!(argv, [command, "view", "42", flag]);
        }
    }
}

#[test]
fn gh_view_keeps_filtering_when_comments_are_disabled_or_escaped() {
    for command in ["issue", "pr"] {
        for options in [
            &["--comments=false"][..],
            &["-c", "--comments=false"],
            &["--", "-c"],
        ] {
            let mut args = vec!["gh", command, "view", "42"];
            args.extend_from_slice(options);
            let argv = gh_argv(&args);
            assert!(argv.iter().any(|arg| arg == "--json"), "{argv:?}");
            assert_eq!(&argv[argv.len() - options.len()..], options);
        }
    }
}

#[test]
fn gh_double_dash_inside_a_filtered_subcommand_is_preserved() {
    let argv = gh_argv(&["gh", "pr", "list", "--", "--state", "open"]);
    assert_eq!(
        argv[argv.len() - 3..],
        ["--", "--state", "open"],
        "an interior -- is the user's own and reaches gh: {argv:?}"
    );
}

#[test]
fn long_lists_can_recall_the_hidden_item() {
    let rows: Vec<_> = (1..=21)
        .map(|number| {
            serde_json::json!({
                "number": number, "title": format!("Item {number}"),
                "state": "OPEN", "author": {"login": "sam"}
            })
        })
        .collect();
    let reply = serde_json::to_string(&rows).unwrap();
    for (kind, fields) in [
        ("pr", "number,title,state,author,updatedAt"),
        ("issue", "number,title,state,author"),
    ] {
        let shown = filtered(
            &["gh", kind, "list"],
            &[kind, "list", "--json", fields],
            &reply,
        );
        assert!(shown.contains("#20 Item 20"), "{shown}");
        assert!(!shown.contains("#21 Item 21"), "{shown}");
        let hash = shown
            .split_once("rtk recall ")
            .and_then(|(_, rest)| rest.split_once(']'))
            .unwrap_or_else(|| panic!("missing recall hint: {shown}"))
            .0;
        let recalled = common::rtk_command()
            .args(["recall", hash])
            .output()
            .unwrap();
        assert!(recalled.status.success(), "{recalled:?}");
        let hidden = String::from_utf8(recalled.stdout).unwrap();
        assert!(hidden.contains("#21 Item 21"), "{hidden}");
    }
}

#[test]
fn missing_issue_number_leaves_the_diagnostic_to_gh() {
    let (argv, out) = run_gh(&["gh", "issue", "view"], "", 1);
    assert_eq!(
        argv,
        [
            "issue",
            "view",
            "--json",
            "number,title,state,author,body,url"
        ]
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(out.stderr, b"gh diagnostic\n");
}

#[test]
fn a_second_option_terminator_prevents_subcommand_rewriting() {
    assert_eq!(
        gh_argv(&["gh", "--", "--", "pr", "list"]),
        ["--", "pr", "list"]
    );
}

#[test]
fn pr_status_requests_check_results_and_reports_failures() {
    let text = filtered(
        &["gh", "pr", "status", "-R", "org/project"],
        &[
            "pr",
            "status",
            "--json",
            "number,title,reviewDecision,statusCheckRollup",
            "-R",
            "org/project",
        ],
        r#"{"currentBranch":{"number":12,"title":"Fix totals","reviewDecision":"APPROVED",
            "statusCheckRollup":[{"conclusion":"SUCCESS"},{"state":"FAILURE"}]},"createdBy":[]}"#,
    );
    assert_eq!(
        text.trim_end(),
        "Current Branch\n  #12 Fix totals [APPROVED] checks 1/2 fail 1\n\nYour PRs (0):"
    );
}

#[test]
fn issue_queries_keep_filters_and_the_selected_issue() {
    let text = filtered(
        &["gh", "issue", "list", "--label", "needs review"],
        &[
            "issue",
            "list",
            "--json",
            "number,title,state,author",
            "--label",
            "needs review",
        ],
        r#"[{"number":4,"title":"Bad total","state":"OPEN"}]"#,
    );
    assert_eq!(text.trim_end(), "Issues\n  [open] #4 Bad total");

    let text = filtered(
        &["gh", "issue", "view", "-R", "org/project", "4"],
        &[
            "issue",
            "view",
            "4",
            "--json",
            "number,title,state,author,body,url",
            "-R",
            "org/project",
        ],
        r#"{"number":4,"title":"Bad total","state":"OPEN","author":{"login":"sam"},
            "url":"https://example.test/4","body":"One row is missing."}"#,
    );
    assert!(text.contains("[open] Issue #4: Bad total"));
    assert!(text.contains("One row is missing."));
}

#[test]
fn repository_view_defaults_to_the_current_repository_and_keeps_an_explicit_target() {
    let fields = "name,owner,description,url,stargazerCount,forkCount,isPrivate";
    let reply = r#"{"name":"sample","owner":{"login":"org"},"url":"https://example.test/sample",
        "stargazerCount":3,"forkCount":2,"isPrivate":true}"#;
    let current = filtered(&["gh", "repo"], &["repo", "view", "--json", fields], reply);
    let named = filtered(
        &["gh", "repo", "view", "org/sample"],
        &["repo", "view", "org/sample", "--json", fields],
        reply,
    );
    assert_eq!(current, named);
    assert_eq!(
        current.trim_end(),
        "org/sample\n  [private]\n  3 stars | 2 forks\n  https://example.test/sample"
    );
}

#[test]
fn run_queries_keep_the_workflow_and_show_only_failed_jobs() {
    let text = filtered(
        &["gh", "run", "list", "--workflow", "Build"],
        &[
            "run",
            "list",
            "--json",
            "databaseId,name,status,conclusion,createdAt",
            "--limit",
            "10",
            "--workflow",
            "Build",
        ],
        r#"[{"databaseId":17,"name":"Build","status":"completed","conclusion":"failure"}]"#,
    );
    assert_eq!(text.trim_end(), "Workflow Runs\n  [FAIL] Build [17]");

    let jobs = "X main Build · 17\nTriggered via push\n\nJOBS\n\
                ✓ lint in 1s (ID 8)\nX install in 2s (ID 9)\n\n\
                ANNOTATIONS\nX Runner unavailable\n";
    let text = filtered(
        &["gh", "run", "view", "-R", "org/project", "17"],
        &["run", "view", "17", "-R", "org/project"],
        jobs,
    );
    assert_eq!(
        text.trim_end(),
        "Workflow Run #17\n  [FAIL] X install in 2s (ID 9)"
    );
    let selected = filtered(&["gh", "run", "view"], &["run", "view"], jobs);
    assert_eq!(
        selected.trim_end(),
        "Workflow Run\n  [FAIL] X install in 2s (ID 9)"
    );
}

#[test]
fn pr_actions_keep_short_replies_and_identify_the_comment_target() {
    let create = ["gh", "pr", "create", "--title", "Fix totals"];
    let url = "https://github.com/org/project/pull/19";
    // A confirmation would cost more tokens than either original reply.
    assert_eq!(filtered(&create, &create[1..], url).trim_end(), url);
    assert_eq!(filtered(&create, &create[1..], "queued\n"), "queued\n");

    let comment = ["gh", "pr", "comment", "--body", "Looks good", "19"];
    assert_eq!(
        filtered(&comment, &comment[1..], url).trim_end(),
        "ok commented #19"
    );
    let edit = ["gh", "pr", "edit", "--title", "Revised title"];
    assert_eq!(filtered(&edit, &edit[1..], url).trim_end(), "ok edited");
}

#[test]
fn a_failed_edit_never_prints_a_success_confirmation() {
    let args = ["gh", "pr", "edit", "19", "--title", "Revised title"];
    let (argv, out) = run_gh(&args, "edit refused\n", 1);
    assert_eq!(argv, &args[1..]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(out.stdout, b"edit refused\n");
}

#[test]
fn passthrough_keeps_arguments_output_and_exit_status() {
    for args in [
        &["gh", "pr"][..],
        &["gh", "issue"],
        &["gh", "run"],
        &["gh", "pr", "close", "19"],
        &["gh", "pr", "merge", "19", "--squash"],
        &["gh", "pr", "status", "--help"],
        &["gh", "pr", "view", "--web"],
        &["gh", "issue", "view", "--comments"],
        &["gh", "run", "view", "17", "--log-failed"],
        &["gh", "run", "view", "--log"],
        &["gh", "issue", "close", "4"],
        &["gh", "run", "watch", "17"],
        &["gh", "repo", "list"],
        &["gh", "pr", "list", "--json", "title"],
        &["gh", "release", "list"],
    ] {
        let (argv, out) = run_gh(args, "original output\n", 2);
        assert_eq!(argv, &args[1..], "{args:?}");
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert_eq!(out.stdout, b"original output\n", "{args:?}");
    }
}

#[test]
fn malformed_json_survives_the_current_branch_pr_view() {
    let reply = "service temporarily unavailable";
    assert_eq!(
        filtered(
            &["gh", "pr", "view"],
            &[
                "pr",
                "view",
                "--json",
                "number,title,state,author,body,url,mergeable,reviews,statusCheckRollup"
            ],
            reply,
        )
        .trim_end(),
        reply,
    );
}

#[test]
fn pr_diff_distinguishes_empty_compact_and_verbatim_output() {
    let args = ["gh", "pr", "diff", "19"];
    assert_eq!(filtered(&args, &args[1..], ""), "");
    let patch = "diff --git a/file b/file\n--- a/file\n+++ b/file\n@@ -1 +1 @@\n-old\n+new\n";
    let compact = filtered(&args, &args[1..], patch);
    assert!(
        compact.contains("file") && compact.contains("-old") && compact.contains("+new"),
        "{compact}"
    );
    assert!(!compact.contains("diff --git"), "{compact}");
    assert_eq!(
        filtered(
            &["gh", "pr", "diff", "--no-compact", "19"],
            &args[1..],
            patch
        ),
        patch
    );
}
