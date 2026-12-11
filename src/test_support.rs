use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// A temporary directory outside `/tmp` and `/dev/shm`. Agent commands mount
/// the workspace over those paths, so a checkout or fake binary stored there
/// is not visible inside the command.
pub(crate) fn tempdir() -> tempfile::TempDir {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/test-tmp");
    fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

/// Writes an executable script at `path` from a child process. Written from
/// the test process instead, a process another test is starting could
/// inherit the open file until it execs, and running the script in that
/// window fails with "Text file busy".
pub(crate) fn write_script(path: &Path, script: &str) {
    let mut writer = Command::new("sh")
        .arg("-c")
        .arg(r#"cat > "$1" && chmod 755 "$1""#)
        .arg("sh")
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(script.as_bytes())
        .unwrap();
    assert!(writer.wait().unwrap().success());
}
