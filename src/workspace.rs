#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs, io,
    path::{Path, PathBuf},
};
use tokio::process::Command;

/// Where one agent run works: `<root>/checkout` holds the code, `<root>/tmp`
/// is mounted on `/tmp`, and `<root>/shm` is mounted on `/dev/shm`. Scratch
/// files stay in this workspace, including ones agents write to those
/// hardcoded paths, and [`Self::remove`] deletes them with the run.
///
/// The root has to live outside `/tmp` and `/dev/shm`, because those mounts
/// hide anything stored beneath them. Workspaces are created under one parent
/// directory that holds nothing else, so removing that parent at startup
/// clears runs a crash left behind.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Workspace {
    root: PathBuf,
}

impl Workspace {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Creates an empty workspace with a short random name under `parent`,
    /// readable only by Maid's user. The short path keeps Unix socket paths
    /// under `tmp` within OS limits.
    pub fn create_in(parent: &Path) -> io::Result<Self> {
        fs::create_dir_all(parent)?;
        let mut builder = tempfile::Builder::new();
        builder.prefix("");
        #[cfg(unix)]
        builder.permissions(fs::Permissions::from_mode(0o700));
        let workspace = Self::new(builder.tempdir_in(parent)?.keep());
        fs::create_dir(workspace.checkout())?;
        fs::create_dir(workspace.tmp())?;
        fs::create_dir(workspace.shm())?;
        Ok(workspace)
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn checkout(&self) -> PathBuf {
        self.root.join("checkout")
    }

    pub fn tmp(&self) -> PathBuf {
        self.root.join("tmp")
    }

    pub fn shm(&self) -> PathBuf {
        self.root.join("shm")
    }

    /// A command for `program` that runs in the checkout, with this workspace
    /// mounted on `/tmp` and `/dev/shm`.
    ///
    /// The root bind is `--dev-bind` so device nodes such as `/dev/null` keep
    /// working. Spawn fails if `bwrap` is missing, and the child fails if the
    /// mounts cannot be set up; the agent never runs unsandboxed.
    pub fn command(&self, program: &str) -> Command {
        let tmp = self.tmp();
        let mut command = Command::new("bwrap");
        command
            .arg("--dev-bind")
            .arg("/")
            .arg("/")
            .arg("--bind")
            .arg(&tmp)
            .arg("/tmp")
            .arg("--bind")
            .arg(self.shm())
            .arg("/dev/shm")
            .arg("--die-with-parent")
            .arg("--")
            .arg(program)
            .current_dir(self.checkout());
        for var in ["TMPDIR", "TMP", "TEMP"] {
            command.env(var, &tmp);
        }
        command
    }

    pub async fn remove(&self) -> io::Result<()> {
        remove_dir(self.root.clone()).await
    }
}

/// Removes `path` and everything under it, including read-only directories
/// such as a Go module cache. A missing path counts as removed.
pub async fn remove_dir(path: PathBuf) -> io::Result<()> {
    tokio::task::spawn_blocking(move || {
        make_dirs_writable(&path);
        match fs::remove_dir_all(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    })
    .await?
}

/// Best effort: anything left read-only surfaces as the `remove_dir_all` error.
#[cfg(not(unix))]
fn make_dirs_writable(_path: &Path) {}

/// Best effort: anything left read-only surfaces as the `remove_dir_all` error.
#[cfg(unix)]
fn make_dirs_writable(path: &Path) {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return;
    };
    if !metadata.is_dir() {
        return;
    }
    let mut permissions = metadata.permissions();
    permissions.set_mode(permissions.mode() | 0o700);
    let _ = fs::set_permissions(path, permissions);
    if let Ok(entries) = fs::read_dir(path) {
        for entry in entries.flatten() {
            make_dirs_writable(&entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn command_keeps_scratch_files_in_the_workspace() {
        let parent = crate::test_support::tempdir();
        let workspace = Workspace::create_in(parent.path()).unwrap();
        let marker = workspace
            .root()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let uid = std::process::Command::new("id")
            .arg("-u")
            .output()
            .unwrap()
            .stdout;
        let uid = String::from_utf8(uid).unwrap();
        let uid = uid.trim();
        let home = std::env::var("HOME").unwrap();

        let output = workspace
            .command("sh")
            .arg("-c")
            .arg(format!(
                r#"printf '%s\n' "$PWD" "$TMPDIR" "$TMP" "$TEMP" "$(id -u)" "$HOME"
echo tmp > "/tmp/{marker}"
echo shm > "/dev/shm/{marker}"
echo ok > /dev/null"#
            ))
            .output()
            .await
            .unwrap();

        assert!(
            output.status.success(),
            "sandbox command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let checkout = workspace.checkout().canonicalize().unwrap();
        let tmp = workspace.tmp();
        assert_eq!(
            String::from_utf8(output.stdout).unwrap(),
            format!(
                "{}\n{}\n{}\n{}\n{uid}\n{home}\n",
                checkout.display(),
                tmp.display(),
                tmp.display(),
                tmp.display(),
            )
        );
        assert_eq!(fs::read_to_string(tmp.join(&marker)).unwrap(), "tmp\n");
        assert_eq!(
            fs::read_to_string(workspace.shm().join(&marker)).unwrap(),
            "shm\n"
        );
        assert!(!Path::new("/tmp").join(&marker).exists());
        assert!(!Path::new("/dev/shm").join(&marker).exists());

        let root = workspace.root().to_path_buf();
        workspace.remove().await.unwrap();
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn command_fails_when_the_sandbox_cannot_mount() {
        let parent = crate::test_support::tempdir();
        let workspace = Workspace::create_in(parent.path()).unwrap();
        fs::remove_dir(workspace.shm()).unwrap();

        let output = workspace.command("true").output().await.unwrap();

        assert!(!output.status.success());
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("bwrap"),
            "sandbox failure should name bwrap, got {stderr}"
        );
    }

    #[tokio::test]
    async fn workspaces_get_distinct_private_roots_under_the_parent() {
        let parent = tempfile::tempdir().unwrap();

        let first = Workspace::create_in(parent.path()).unwrap();
        let second = Workspace::create_in(parent.path()).unwrap();

        assert_ne!(first, second);
        assert_eq!(first.root().parent(), Some(parent.path()));
        let mode = fs::metadata(first.root()).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "workspace root is {mode:o}");
    }

    #[tokio::test]
    async fn remove_deletes_read_only_directories() {
        let parent = tempfile::tempdir().unwrap();
        let workspace = Workspace::create_in(parent.path()).unwrap();
        let root = workspace.root().to_path_buf();
        let module_cache = workspace.tmp().join("pkg");
        fs::create_dir(&module_cache).unwrap();
        fs::write(module_cache.join("go.mod"), "module x").unwrap();
        fs::set_permissions(&module_cache, fs::Permissions::from_mode(0o555)).unwrap();

        workspace.remove().await.unwrap();

        assert!(!root.exists());
    }

    #[tokio::test]
    async fn removing_a_missing_directory_succeeds() {
        let parent = tempfile::tempdir().unwrap();

        remove_dir(parent.path().join("missing")).await.unwrap();
    }
}
