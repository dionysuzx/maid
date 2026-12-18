mod trust;
use crate::{agent::AgentKind, scratch::Scratch, workspace::AgentWorkspace};
use anyhow::{Context, Result, ensure};
use std::{
    env,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::Command;

const SCRATCH: [&str; 3] = ["/tmp", "/var/tmp", "/dev/shm"];

/// Most home-directory writes are disposable. The CLI's own state must
/// survive for credential rotation and the resume command in Maid's logs.
pub struct AgentSandbox {
    home: PathBuf,
    state: PathBuf,
}

impl AgentSandbox {
    /// Reclaim disk space before even the startup probe needs to allocate it.
    pub async fn remove_abandoned_runs() -> Result<()> {
        crate::scratch::reap()
            .await
            .context("failed to reclaim sandbox storage in /var/tmp")
    }

    pub fn for_agent(kind: AgentKind) -> Result<Self> {
        let home = dirs::home_dir().context("cannot locate home for Bubblewrap")?;
        let state = match kind {
            AgentKind::Antigravity => home.join(".gemini"),
            AgentKind::Claude => env::var_os("CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude")),
            AgentKind::Codex => env::var_os("CODEX_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".codex")),
        };
        Self::new(home, state)
    }

    fn new(home: PathBuf, state: PathBuf) -> Result<Self> {
        let home = resolve_mount(&home)?;
        let state = resolve_mount(&state)?;
        ensure!(
            !home.starts_with(&state),
            "use a dedicated agent state directory"
        );
        Ok(Self { home, state })
    }

    /// Exercise the actual mounts before Maid claims any GitHub work. Merely
    /// having bwrap installed doesn't mean this host allows user namespaces.
    pub async fn check(&self) -> Result<()> {
        let scratch = Scratch::create().context("cannot allocate sandbox storage in /var/tmp")?;
        let output = self
            .bubblewrap(scratch.path(), Command::new("bwrap"))
            .args(["--chdir", "/", "--", "/bin/true"])
            .output()
            .await
            .context("cannot run bwrap; install Bubblewrap to run Maid")?;
        ensure!(
            output.status.success(),
            "Bubblewrap could not start an agent sandbox ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(())
    }

    fn bubblewrap(&self, disk: &Path, mut command: Command) -> Command {
        command
            .kill_on_drop(true)
            .args(["--die-with-parent", "--unshare-pid", "--unshare-ipc"])
            .args(["--ro-bind", "/", "/", "--proc", "/proc", "--dev", "/dev"])
            .arg("--bind")
            .arg(disk.join("tmp"))
            .arg("/tmp")
            .arg("--bind")
            .arg(disk.join("var-tmp"))
            .arg("/var/tmp")
            .args(["--dir", "/tmp/cache"])
            .env("XDG_CACHE_HOME", "/tmp/cache")
            .env("HOME", &self.home)
            .arg("--overlay-src")
            .arg(&self.home)
            .arg("--overlay")
            .arg(disk.join("home"))
            .arg(disk.join("home-work"))
            .arg(&self.home)
            .arg("--bind-try")
            .arg(&self.state)
            .arg(&self.state);
        for var in ["TMPDIR", "TMP", "TEMP"] {
            command.env(var, "/tmp");
        }
        command
    }

    pub fn command(&self, workspace: &AgentWorkspace, program: &str) -> Command {
        let mut command = self.agent_command(workspace, program, Command::new("bwrap"), None);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        command
    }

    /// Give the native CLI a controlling terminal separate from the Rex
    /// worker. setsid execs bwrap, preserving --die-with-parent.
    pub(crate) fn interactive(
        &self,
        workspace: &AgentWorkspace,
        program: &str,
        trusted: Option<AgentKind>,
    ) -> Command {
        let mut launcher = Command::new("/usr/bin/setsid");
        launcher.args(["--ctty", "bwrap"]);
        self.agent_command(workspace, program, launcher, trusted)
    }

    fn agent_command(
        &self,
        workspace: &AgentWorkspace,
        program: &str,
        launcher: Command,
        trusted: Option<AgentKind>,
    ) -> Command {
        let disk = &workspace.scratch;
        let mut command = self.bubblewrap(disk, launcher);
        if let Some(kind) = trusted
            && let Err(error) = self.mount_trust(&mut command, workspace, kind)
        {
            eprintln!("Using native {kind} trust prompt: {error}");
        }
        // Keep both sides of the linked worktree at their original absolute
        // paths. Git can write its index and refs without changing the cache.
        command
            .arg("--overlay-src")
            .arg(workspace.repo())
            .arg("--overlay")
            .arg(disk.join("repo"))
            .arg(disk.join("repo-work"))
            .arg(workspace.repo())
            .arg("--bind")
            .arg(workspace.root())
            .arg(workspace.root());
        // An explicitly configured executable can itself be under /tmp.
        if SCRATCH
            .iter()
            .any(|dir| Path::new(program).starts_with(dir))
        {
            command.arg("--ro-bind").arg(program).arg(program);
        }
        command
            .arg("--chdir")
            .arg(workspace.checkout())
            .arg("--")
            .arg(program);
        command
    }
}

// A broad bind (e.g. CODEX_HOME=/tmp) would undo the private mounts.
fn resolve_mount(path: &Path) -> Result<PathBuf> {
    ensure!(
        path.is_absolute(),
        "expected an absolute directory: {}",
        path.display()
    );
    let resolved = match path.canonicalize() {
        Ok(dir) => dir,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => path.to_path_buf(),
        Err(err) => {
            return Err(err).with_context(|| format!("cannot resolve {}", path.display()));
        }
    };
    ensure!(
        !SCRATCH
            .iter()
            .any(|dir| Path::new(dir).starts_with(&resolved)),
        "directory would expose host scratch files: {}",
        path.display()
    );
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Workspace;
    use std::{fs, time::Duration};
    use tokio::{io::AsyncReadExt, time::timeout};

    #[test]
    fn state_overrides_cannot_replace_private_mounts() {
        let parent = tempfile::tempdir().unwrap();
        let home = parent.path().to_path_buf();
        let alias = home.join("alias");
        std::os::unix::fs::symlink("/tmp", &alias).unwrap();
        for state in ["/", "/tmp", "/var", "/var/tmp", "/dev/shm", "relative"] {
            assert!(
                AgentSandbox::new(home.clone(), state.into()).is_err(),
                "{state}"
            );
        }
        assert!(AgentSandbox::new(home.clone(), alias).is_err());
        let home_alias = home.join("home-alias");
        std::os::unix::fs::symlink(&home, &home_alias).unwrap();
        assert!(AgentSandbox::new(home.clone(), home_alias).is_err());
        assert!(AgentSandbox::new(home.clone(), home.clone()).is_err());
        assert!(AgentSandbox::new(home.clone(), home.join("agent")).is_ok());
    }

    #[tokio::test]
    async fn startup_rejects_an_unmountable_home() {
        let parent = tempfile::tempdir().unwrap();
        let home = parent.path().join("missing");
        let sandbox = AgentSandbox::new(home.clone(), home.join("state")).unwrap();
        let error = sandbox.check().await.unwrap_err();
        assert!(
            error.to_string().contains("Bubblewrap could not start"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn only_the_resumed_process_sees_the_private_trust_setting() {
        for (kind, dir, file, original, marker) in [
            (
                AgentKind::Codex,
                ".codex",
                "config.toml",
                "model = 'test'",
                "trust_level",
            ),
            (
                AgentKind::Claude,
                ".claude",
                ".claude.json",
                "{}",
                "hasTrustDialogAccepted",
            ),
        ] {
            let tmp = tempfile::tempdir().unwrap();
            let home = tmp.path().join("home");
            let state = home.join(dir);
            fs::create_dir_all(&state).unwrap();
            let config = state.join(file);
            fs::write(&config, original).unwrap();
            let workspace = Workspace::for_test(tmp.path());
            let paths = workspace.for_agent("test");
            let sandbox = AgentSandbox::new(home, state.clone()).unwrap();
            for trusted in [None, Some(kind), None] {
                let output = sandbox.agent_command(&paths, "sh", Command::new("bwrap"), trusted)
                    .args(["-ec", r#"echo ok > "$2/session"; cat "$1"; if [ "$3" = yes ]; then ! echo bad >> "$1"; fi"#, "test"])
                    .arg(&config).arg(&state)
                    .arg(if trusted.is_some() { "yes" } else { "no" })
                    .output().await.unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                let seen = String::from_utf8(output.stdout).unwrap();
                if trusted.is_some() {
                    let project = if kind == AgentKind::Codex {
                        paths.checkout()
                    } else {
                        paths.repo().to_owned()
                    };
                    assert!(
                        seen.contains(marker) && seen.contains(project.to_str().unwrap()),
                        "{seen}"
                    );
                } else {
                    assert_eq!(seen, original);
                }
                assert_eq!(fs::read_to_string(&config).unwrap(), original);
                assert_eq!(fs::read_to_string(state.join("session")).unwrap(), "ok\n");
            }
        }
    }

    #[tokio::test]
    async fn only_agent_state_and_workspace_writes_survive_a_failed_run() {
        let parent = tempfile::tempdir().unwrap();
        let home = parent.path().join("home");
        let state = home.join(".claude");
        fs::create_dir_all(&state).unwrap();
        fs::write(home.join("config"), "original").unwrap();
        let workspace = Workspace::for_test(&home);
        let sandbox = AgentSandbox::new(home, state).unwrap();
        sandbox.check().await.unwrap();
        let output = sandbox
            .command(&workspace.for_agent("test"), "sh")
            .arg("-ec")
            .arg(
                r#"
                test "$(cat "$HOME/config")" = original
                echo private > "$HOME/config"
                echo junk > "$HOME/leftover"
                echo updated > "$HOME/.claude/session"
                echo answer > ../result
                exit 42
            "#,
            )
            .output()
            .await
            .unwrap();

        assert_eq!(
            output.status.code(),
            Some(42),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            fs::read_to_string(sandbox.home.join("config")).unwrap(),
            "original"
        );
        assert!(!sandbox.home.join("leftover").exists());
        assert_eq!(
            fs::read_to_string(sandbox.state.join("session")).unwrap(),
            "updated\n"
        );
        assert_eq!(
            fs::read_to_string(workspace.root().join("result")).unwrap(),
            "answer\n"
        );
        let disk = workspace.scratch.path().to_path_buf();
        assert_eq!(
            fs::read_to_string(disk.join("home/config")).unwrap(),
            "private\n"
        );
        workspace.remove().await.unwrap();
        assert!(!disk.exists());
    }

    #[tokio::test]
    async fn overlapping_runs_have_separate_mounts_and_dropping_one_stops_its_descendants() {
        let parent = tempfile::tempdir().unwrap();
        let first = Workspace::for_test(parent.path());
        let second = Workspace::for_test(parent.path());
        let sandbox = AgentSandbox::for_agent(AgentKind::Codex).unwrap();
        let mut child = sandbox
            .command(&first.for_agent("test"), "sh")
            .args(["-ec", "mkdir /tmp/same-name; sleep 30 & echo ready; wait"])
            .spawn()
            .unwrap();
        let mut stdout = child.stdout.take().unwrap();
        let mut ready = [0; 6];
        stdout.read_exact(&mut ready).await.unwrap();
        assert_eq!(&ready, b"ready\n");

        let output = sandbox
            .command(&second.for_agent("test"), "mkdir")
            .arg("/tmp/same-name")
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );

        drop(child);
        // Both the shell and its background process inherited the pipe.
        let mut tail = Vec::new();
        timeout(Duration::from_secs(3), stdout.read_to_end(&mut tail))
            .await
            .expect("a process still has the pipe open")
            .unwrap();
    }

    #[tokio::test]
    async fn agent_and_children_use_private_scratch_even_with_absolute_paths() {
        let parent = tempfile::tempdir_in("/tmp").unwrap();
        let workspace = Workspace::for_test(parent.path());
        let marker = parent.path().join("host");
        fs::write(&marker, "untouched").unwrap();

        let output = AgentSandbox::for_agent(AgentKind::Claude)
            .unwrap()
            .command(&workspace.for_agent("test"), "sh")
            .arg("-ec")
            .arg(
                r#"
                test "$PWD" = "$1"
                test "$TMPDIR:$TMP:$TEMP" = /tmp:/tmp:/tmp
                test "$XDG_CACHE_HOME" = /tmp/cache
                test ! -e "$2"
                echo private > "$2"
                echo result > result
                for path in /tmp /var/tmp /dev/shm "$XDG_CACHE_HOME"; do
                    sh -ec 'echo private > "$1/$2"' sh "$path" "$3"
                done
            "#,
            )
            .arg("sh")
            .arg(workspace.checkout())
            .arg(&marker)
            .arg(workspace.root().file_name().unwrap())
            .output()
            .await
            .unwrap();

        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fs::read_to_string(marker).unwrap(), "untouched");
        assert_eq!(
            fs::read_to_string(workspace.checkout().join("result")).unwrap(),
            "result\n"
        );
        let disk = workspace.scratch.path().to_path_buf();
        for dir in ["tmp", "var-tmp", "tmp/cache"] {
            let file = disk.join(dir).join(workspace.root().file_name().unwrap());
            assert_eq!(fs::read_to_string(file).unwrap(), "private\n");
        }
        for dir in ["/tmp", "/var/tmp", "/dev/shm", "/tmp/cache"] {
            assert!(
                !Path::new(dir)
                    .join(workspace.root().file_name().unwrap())
                    .exists()
            );
        }
        drop(workspace);
        assert!(!disk.exists());
    }
}
