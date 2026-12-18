use crate::scratch::Scratch;
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

/// Paths available to a running agent. Only the daemon owns the scratch
/// lock and can remove the workspace, even when another process runs the CLI.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentWorkspace {
    pub target: String,
    root: PathBuf,
    repo: PathBuf,
    pub(crate) scratch: PathBuf,
}

impl AgentWorkspace {
    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn repo(&self) -> &Path {
        &self.repo
    }

    pub fn checkout(&self) -> PathBuf {
        self.root.join("checkout")
    }
}

/// The checkout, results and scratch space belong to a single agent.
/// The linked bare repository is shared across runs.
#[derive(Debug)]
pub struct Workspace {
    root: PathBuf,
    repo: PathBuf,
    pub(crate) scratch: Scratch,
}

impl Workspace {
    pub fn new(root: PathBuf, repo: PathBuf) -> io::Result<Self> {
        Ok(Self {
            root,
            repo,
            scratch: Scratch::create()?,
        })
    }

    pub fn create_in(parent: &Path, repo: PathBuf) -> io::Result<Self> {
        fs::create_dir_all(parent)?;
        let dir = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        fs::create_dir(dir.path().join("checkout"))?;
        let workspace = Self::new(dir.path().to_path_buf(), repo)?;
        let _ = dir.keep();
        Ok(workspace)
    }

    #[cfg(test)]
    pub(crate) fn for_test(parent: &Path) -> Self {
        let repo = parent.join("repo.git");
        fs::create_dir_all(&repo).unwrap();
        Self::create_in(parent, repo).unwrap()
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn repo(&self) -> &Path {
        &self.repo
    }

    pub fn checkout(&self) -> PathBuf {
        self.root.join("checkout")
    }

    pub fn for_agent(&self, target: impl Into<String>) -> AgentWorkspace {
        AgentWorkspace {
            target: target.into(),
            root: self.root.clone(),
            repo: self.repo.clone(),
            scratch: self.scratch.path().to_owned(),
        }
    }

    pub async fn remove(self) -> io::Result<()> {
        tokio::task::spawn_blocking(move || {
            drop(self.scratch);
            remove_tree(&self.root)
        })
        .await?
    }
}

/// Removes `path` and everything under it, including read-only directories
/// such as a Go module cache. A missing path counts as removed.
pub async fn remove_dir(path: PathBuf) -> io::Result<()> {
    tokio::task::spawn_blocking(move || remove_tree(&path)).await?
}

// GNU rm and find can walk deeper than the daemon's open-file limit.
// Only run on retired trees, after the agent and its helpers have stopped.
pub(crate) fn remove_tree(path: &Path) -> io::Result<()> {
    // Require a named tree. In particular, never run a permission pass on
    // "/", "." or "..". Rebuilding the last component strips trailing slashes
    // so even a symlink written as "link/" is handled as a link.
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let path = std::path::absolute(path.with_file_name(name))?;
    match path.symlink_metadata() {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
        Ok(meta) if meta.is_symlink() => return fs::remove_file(path),
        Ok(meta) if !meta.is_dir() => return Err(io::ErrorKind::NotADirectory.into()),
        Ok(_) => {}
    }

    let mut rm = Command::new("/usr/bin/rm");
    rm.env_clear()
        .args(["-rf", "--one-file-system", "--"])
        .arg(&path);
    if rm.stderr(Stdio::null()).status()?.success() {
        return Ok(());
    }

    // Repair only directories left behind (e.g. mode-000 OverlayFS work
    // directories). -execdir passes a short relative name even beyond PATH_MAX.
    let status = Command::new("/usr/bin/find")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .arg("-P")
        .arg(&path)
        .args(["-xdev", "-type", "d", "!", "-perm", "-0700"])
        .args(["-execdir", "/usr/bin/chmod", "u+rwx", "--", "{}", ";"])
        .status()?;
    // find can exit successfully even when an individual chmod failed.
    let retry = rm.stderr(Stdio::inherit()).status()?;
    if !retry.success() {
        return Err(io::Error::other(format!(
            "failed to remove {} (find: {status}, rm: {retry})",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn workspaces_get_distinct_private_roots_under_the_parent() {
        let parent = tempfile::tempdir().unwrap();

        let first = Workspace::for_test(parent.path());
        let second = Workspace::for_test(parent.path());

        assert_ne!(first.root(), second.root());
        assert_eq!(first.root().parent(), Some(parent.path()));
        let mode = fs::metadata(first.root()).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "workspace root is {mode:o}");
    }

    #[tokio::test]
    async fn remove_deletes_read_only_directories() {
        let parent = tempfile::tempdir().unwrap();
        let workspace = Workspace::for_test(parent.path());
        let root = workspace.root().to_path_buf();
        let module_cache = workspace.checkout().join("pkg");
        fs::create_dir(&module_cache).unwrap();
        fs::write(module_cache.join("go.mod"), "module x").unwrap();
        fs::set_permissions(&module_cache, fs::Permissions::from_mode(0o555)).unwrap();

        workspace.remove().await.unwrap();

        assert!(!root.exists());
    }

    #[test]
    fn cleanup_never_changes_link_targets_or_deletes_regular_file_roots() {
        let parent = tempfile::tempdir().unwrap();
        let keep = parent.path().join("keep");
        fs::create_dir(&keep).unwrap();
        let file = keep.join("file");
        fs::write(&file, "kept").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o400)).unwrap();
        fs::set_permissions(&keep, fs::Permissions::from_mode(0o555)).unwrap();

        let link = parent.path().join("link");
        std::os::unix::fs::symlink(&keep, &link).unwrap();
        remove_tree(&link.join("")).unwrap();
        assert!(!link.is_symlink());
        assert!(remove_tree(&file).is_err());

        let root = parent.path().join("-run with spaces");
        let child = root.join("-weird {} $name");
        fs::create_dir_all(&child).unwrap();
        std::os::unix::fs::symlink(&keep, child.join("link")).unwrap();
        fs::hard_link(&file, child.join("hardlink")).unwrap();
        fs::set_permissions(&child, fs::Permissions::from_mode(0o000)).unwrap();
        remove_tree(&root).unwrap();

        assert!(!root.exists());
        assert_eq!(fs::read_to_string(&file).unwrap(), "kept");
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o400
        );
        assert_eq!(
            fs::metadata(keep).unwrap().permissions().mode() & 0o777,
            0o555
        );
    }

    #[tokio::test]
    async fn removing_a_missing_directory_succeeds() {
        let parent = tempfile::tempdir().unwrap();

        remove_dir(parent.path().join("missing")).await.unwrap();
    }
}
