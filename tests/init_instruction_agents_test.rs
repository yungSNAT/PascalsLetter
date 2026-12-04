#![cfg(unix)]
//! Project installation for agents that use an instructions file.

use std::fs;
use std::path::Path;
use std::process::{Output, Stdio};

mod common;

#[test]
fn instruction_agents_preview_install_and_preserve_project_rules() {
    let original = "Keep the project's formatting rules.\n";
    let instructions = include_str!("../hooks/rtk-awareness-full.md");
    for (agent, filename, scope) in [
        ("cline", ".clinerules", &[][..]),
        ("windsurf", ".windsurfrules", &["--global"][..]),
    ] {
        let project = common::tempdir();
        let run = |dir: &Path, args: &[&str]| {
            common::rtk_command_in(dir)
                .current_dir(dir)
                .args(["-v", "init", "--agent", agent])
                .args(scope)
                .args(args)
                .stdin(Stdio::null())
                .output()
                .unwrap()
        };
        let read_stdout = |output: Output| {
            assert!(
                output.status.success(),
                "{agent}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap()
        };
        let rules = project.path().join(filename);
        let preview = read_stdout(run(project.path(), &["--dry-run"]));
        assert!(preview.contains(&format!("would write {filename}")));
        assert!(preview.contains(instructions));
        assert!(preview.contains("Awareness: full"));
        assert!(!rules.exists());

        fs::write(&rules, original).unwrap();
        let installed = read_stdout(run(project.path(), &[]));
        assert!(installed.contains(&format!("{filename} (installed)")));
        let expected = format!("{}\n\n{instructions}", original.trim_end());
        assert_eq!(fs::read_to_string(&rules).unwrap(), expected);

        let repeated = read_stdout(run(project.path(), &[]));
        assert!(repeated.contains("already configured"));
        assert_eq!(fs::read_to_string(&rules).unwrap(), expected);

        let blocked = common::tempdir();
        let directory = blocked.path().join(filename);
        fs::create_dir(&directory).unwrap();
        let error = run(blocked.path(), &[]);
        assert!(!error.status.success(), "{error:?}");
        assert!(
            String::from_utf8_lossy(&error.stderr).contains(&format!("Failed to write {filename}")),
            "{error:?}"
        );
        assert!(directory.is_dir());
    }
}
