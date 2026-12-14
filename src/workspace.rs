use crate::scratch::Scratch;
use std::os::unix::fs::PermissionsExt;
use std::{
    fs, io,
    path::{Path, PathBuf},
};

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

pub(crate) fn remove_tree(path: &Path) -> io::Result<()> {
    match fs::remove_dir_all(path) {
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            make_dirs_writable(path);
            fs::remove_dir_all(path)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

/// Best effort: anything left read-only surfaces as the `remove_dir_all` error.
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

    #[tokio::test]
    async fn removing_a_missing_directory_succeeds() {
        let parent = tempfile::tempdir().unwrap();

        remove_dir(parent.path().join("missing")).await.unwrap();
    }
}
