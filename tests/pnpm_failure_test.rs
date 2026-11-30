//! `rtk pnpm list` and `rtk pnpm install` against a failing `pnpm` stub on PATH that writes to
//! both streams. A failure must keep both streams and the status, whichever one pnpm uses
//! (pnpm 12.23.0 writes an `install` error to stderr).

#![cfg(unix)]

mod common;

#[test]
fn a_failed_list_or_install_keeps_pnpms_streams_and_status() {
    let stdout = "ERR_PNPM_PUBLIC_FAILURE PUBLIC diagnostic on stdout\n";
    let stderr = "PUBLIC diagnostic on stderr\n";
    for subcommand in ["list", "install"] {
        let dir = common::tempdir();
        std::fs::write(dir.path().join("stdout.txt"), stdout).expect("write stdout");
        std::fs::write(dir.path().join("stderr.txt"), stderr).expect("write stderr");
        let stub = dir.path().join("pnpm");
        std::fs::write(
            &stub,
            format!(
                "#!/bin/sh\ncd '{}'\ncat stdout.txt\ncat stderr.txt >&2\nexit 1\n",
                dir.path().display()
            ),
        )
        .expect("write stub");
        let mut permissions = std::fs::metadata(&stub).expect("stat stub").permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        std::fs::set_permissions(&stub, permissions).expect("chmod stub");

        let path = format!(
            "{}:{}",
            dir.path().display(),
            std::env::var("PATH").unwrap_or_default()
        );
        let output = common::rtk_command()
            .env("PATH", path)
            .args(["pnpm", subcommand])
            .output()
            .expect("spawn rtk");
        assert_eq!(output.status.code(), Some(1), "{subcommand}: {output:?}");
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            stdout,
            "{subcommand}"
        );
        assert_eq!(
            String::from_utf8(output.stderr).unwrap(),
            stderr,
            "{subcommand}"
        );
    }
}
