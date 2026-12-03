// Copyright 2026 Ryan Duguid
// SPDX-License-Identifier: Apache-2.0

//! A long `terraform plan`, `tofu plan` or `ansible-playbook` run keeps the line
//! that says what it did: the `Plan:` summary or the `PLAY RECAP`. Each tool is a
//! stub on PATH that prints a made-up run. One test, so no stub is written whilst
//! another thread of this binary forks (an executable open for writing cannot be
//! run).

#![cfg(unix)]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const RESOURCES: usize = 30;

fn plan() -> String {
    let mut out = String::from("Terraform will perform the following actions:\n\n");
    for i in 1..=RESOURCES {
        out.push_str(&format!(
            "  # aws_instance.web[{i}] will be created\n  + resource \"aws_instance\" \"web\" {{\n      + ami = \"ami-0abc\"\n      + id  = (known after apply)\n    }}\n\n"
        ));
    }
    out.push_str(&format!("Plan: {RESOURCES} to add, 0 to change, 0 to destroy.\n"));
    out
}

fn playbook() -> String {
    let mut out = String::from("PLAY [web] ****\n\n");
    for i in 1..=RESOURCES {
        out.push_str(&format!(
            "TASK [Install package {i}] ****\nchanged: [web01]\n\n"
        ));
    }
    out.push_str("PLAY RECAP ****\nweb01                      : ok=30   changed=30   unreachable=0    failed=0\n");
    out
}

/// Runs `rtk <tool> <arg>` against a stub `<tool>` that prints `body`.
fn run(dir: &Path, tool: &str, arg: &str, body: &str) -> String {
    let out_file = dir.join(format!("{tool}.out"));
    std::fs::write(&out_file, body).expect("write stub output");
    let stub = dir.join(tool);
    std::fs::write(
        &stub,
        format!("#!/bin/sh\ncat '{}'\n", out_file.display()),
    )
    .expect("write stub");
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).expect("chmod stub");
    let path = format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = common::rtk_command()
        .env("PATH", path)
        .args([tool, arg])
        .output()
        .expect("run rtk");
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[test]
fn a_long_plan_or_playbook_run_keeps_its_closing_summary() {
    let dir = common::tempdir();
    let summary = format!("Plan: {RESOURCES} to add, 0 to change, 0 to destroy.");
    for tool in ["terraform", "tofu"] {
        let shown = run(dir.path(), tool, "plan", &plan());
        assert!(shown.contains(&summary), "{tool}: {shown}");
        assert!(shown.contains("lines omitted"), "{tool}: {shown}");
    }
    let shown = run(dir.path(), "ansible-playbook", "site.yml", &playbook());
    assert!(shown.contains("PLAY RECAP"), "ansible-playbook: {shown}");
    assert!(shown.contains("failed=0"), "ansible-playbook: {shown}");
}
