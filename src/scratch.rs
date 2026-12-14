//! Bubblewrap's writable overlay directories must be outside the lower
//! directories (in particular, outside $HOME). All Maid instances of this
//! user share one private directory on /var/tmp, independent of git_dir.
use crate::workspace::remove_tree;
use rustix::{fs::statfs, process::geteuid};
use std::{
    fs::{self, File, TryLockError},
    io,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
};
use tracing::warn;

const PREFIX: &str = "run-";

fn pool() -> io::Result<PathBuf> {
    let uid = geteuid().as_raw();
    let path = PathBuf::from(format!("/var/tmp/maid-scratch-{uid}"));
    match fs::DirBuilder::new().mode(0o700).create(&path) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        result => result?,
    }
    verify_private(&path, uid)?;
    // Linux TMPFS_MAGIC and RAMFS_MAGIC from linux/magic.h.
    if matches!(statfs(&path)?.f_type as u32, 0x0102_1994 | 0x8584_58f6) {
        return Err(io::Error::other("Maid needs disk-backed /var/tmp"));
    }
    Ok(path)
}

fn verify_private(path: &Path, uid: u32) -> io::Result<()> {
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(io::Error::other(format!(
            "expected a private directory owned by Maid at {}",
            path.display()
        )));
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Scratch {
    dir: PathBuf,
    _lock: File,
}

impl Scratch {
    pub fn create() -> io::Result<Self> {
        Self::in_pool(&pool()?)
    }

    fn in_pool(parent: &Path) -> io::Result<Self> {
        // Don't let a concurrent startup see a run before it holds its lock.
        let pool_lock = File::open(parent)?;
        pool_lock.lock_shared()?;
        let dir = tempfile::Builder::new()
            .prefix(PREFIX)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(parent)?;
        let lock = File::open(dir.path())?;
        lock.lock()?;
        drop(pool_lock);
        for name in ["tmp", "var-tmp", "home", "home-work", "repo", "repo-work"] {
            fs::create_dir(dir.path().join(name))?;
        }
        Ok(Self {
            dir: dir.keep(),
            _lock: lock,
        })
    }

    pub fn path(&self) -> &Path {
        &self.dir
    }
}

// OverlayFS leaves mode-000 work directories, so plain TempDir cleanup
// would leak files even on a successful startup probe.
impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(err) = remove_tree(&self.dir) {
            warn!(path = %self.dir.display(), error = ?err, "failed to remove sandbox storage; startup will retry");
        }
    }
}

pub(crate) async fn reap() -> io::Result<()> {
    tokio::task::spawn_blocking(|| reap_in(&pool()?)).await?
}

fn reap_in(parent: &Path) -> io::Result<()> {
    let pool_lock = File::open(parent)?;
    pool_lock.lock()?;
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(PREFIX.as_bytes())
            || !entry.file_type()?.is_dir()
        {
            continue;
        }
        let path = entry.path();
        let lock = match File::open(&path) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            result => result?,
        };
        match lock.try_lock() {
            Ok(()) => remove_tree(&path)?,
            Err(TryLockError::WouldBlock) => continue,
            Err(TryLockError::Error(err)) => return Err(err),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn pool_must_be_private_owned_and_not_a_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path();
        let uid = geteuid().as_raw();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
        verify_private(path, uid).unwrap();
        assert!(verify_private(path, uid ^ 1).is_err());
        symlink(path, path.join("alias")).unwrap();
        assert!(verify_private(&path.join("alias"), uid).is_err());
        fs::write(path.join("file"), "").unwrap();
        assert!(verify_private(&path.join("file"), uid).is_err());
        for mode in [0o710, 0o701] {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
            assert!(verify_private(path, uid).is_err());
        }
    }

    #[test]
    fn restart_reclaims_only_abandoned_runs() {
        let temp = tempfile::tempdir().unwrap();
        let parent = temp.path();
        let live = Scratch::in_pool(parent).unwrap();
        let stale = parent.join("run-abandoned");
        let work = stale.join("home-work/work");
        fs::create_dir_all(&work).unwrap();
        fs::set_permissions(&work, fs::Permissions::from_mode(0o000)).unwrap();
        let unrelated = parent.join("other");
        fs::create_dir(&unrelated).unwrap();
        symlink(&unrelated, parent.join("run-link")).unwrap();

        reap_in(parent).unwrap();

        assert!(!stale.exists());
        assert!(live.path().join("tmp").exists());
        assert!(unrelated.is_dir());
        assert!(parent.join("run-link").is_symlink());
    }
}
