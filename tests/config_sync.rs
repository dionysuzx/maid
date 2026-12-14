#![cfg(unix)]

use std::{fs, os::unix::fs::PermissionsExt, process::Command};

#[test]
fn github_config_uses_the_selected_ref_and_keeps_reader_credentials_separate() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path();
    fs::write(path.join("config.toml"), "invalid local config").unwrap();
    fs::write(path.join("remote"), include_str!("../config.example.toml")).unwrap();
    let gh = path.join("gh");
    fs::write(
        &gh,
        r#"#!/bin/sh
case "$1" in
    auth)
        test -z "$GH_TOKEN" || exit 1
        case "$6" in
            reader) echo reader-token ;;
            maid-bot) echo bot-token ;;
            *) exit 1 ;;
        esac ;;
    api)
        test "$GH_TOKEN" = reader-token || exit 1
        test "$6" = repos/owner/infra/contents/declarative-infra/config.toml || exit 1
        test "${10}" = ref=refs/heads/feature/test || exit 1
        cat "$MAID_HOME/remote" ;;
    *) exit 1 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(gh, fs::Permissions::from_mode(0o700)).unwrap();

    // Stop after config resolution, before the daemon can start polling.
    let lock = fs::File::create(path.join("maid.pid.lock")).unwrap();
    lock.lock().unwrap();
    let mut maid = Command::new(env!("CARGO_BIN_EXE_maid"));
    maid.env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", path.display()))
        .env("MAID_HOME", path)
        .env("MAID_CONFIG_REPO", "owner/infra")
        .env("MAID_CONFIG_REF", "feature/test")
        .env("MAID_CONFIG_USER", "reader");
    let output = maid.output().unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("already starting or running"), "{err}");

    fs::write(path.join("remote"), "bot_login = 42").unwrap();
    let output = maid.output().unwrap();
    let err = String::from_utf8_lossy(&output.stderr);
    assert!(err.contains("invalid type"), "{err}");
}
