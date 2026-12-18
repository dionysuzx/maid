//! A Rex tab runs the same agent as the direct path. Its private socket
//! delivers one answer, then the tab can continue independently.
mod terminal;
use crate::{
    agent::{Agent, AgentKind, AgentLabel, AgentRun, local_agent},
    config::{AgentConfig, RexConfig},
    sandbox::AgentSandbox,
    workspace::AgentWorkspace,
};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    env,
    fs::{File, Permissions},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Output,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    process::Command,
    sync::Mutex,
    time::{Instant, sleep, timeout},
};
use tracing::info;

const START_TIMEOUT: Duration = Duration::from_secs(15);

pub struct Rex {
    settings: RexConfig,
    executable: PathBuf,
    server: String,
    opening: Mutex<()>,
}

#[derive(Deserialize)]
struct Listing {
    #[serde(default)]
    sessions: Vec<Session>,
}

#[derive(Deserialize)]
struct Session {
    session_id: String,
    label: Option<String>,
}

impl Listing {
    fn find(&self, label: &str) -> Result<Option<&str>> {
        let mut matches = self
            .sessions
            .iter()
            .filter(|s| s.label.as_deref() == Some(label));
        let first = matches.next();
        ensure!(
            matches.next().is_none(),
            "multiple Rex sessions named {label:?}"
        );
        Ok(first.map(|s| s.session_id.as_str()))
    }
}

impl Rex {
    pub fn new(settings: RexConfig) -> Result<Arc<Self>> {
        let runtime = env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(format!("/run/user/{}", rustix::process::geteuid().as_raw()))
            });
        Ok(Self::local(
            settings,
            env::current_exe()?,
            &runtime.join("rex/server.sock"),
        ))
    }

    // The worker and daemon must share the same filesystem and user.
    pub fn local(settings: RexConfig, executable: PathBuf, socket: &Path) -> Arc<Self> {
        Arc::new(Self {
            settings,
            executable,
            server: format!("unix://{}", socket.display()),
            opening: Mutex::new(()),
        })
    }

    fn command(&self) -> Command {
        let mut command = Command::new("rex");
        command
            .args(["--autostart=false", "-S", &self.server])
            .kill_on_drop(true);
        command
    }

    pub fn agent(self: &Arc<Self>, config: &AgentConfig) -> Arc<dyn Agent> {
        Arc::new(RexAgent {
            rex: self.clone(),
            config: config.clone(),
            label: AgentLabel {
                kind: config.kind,
                model: config.model.clone(),
                effort: config.effort.clone(),
            },
        })
    }

    async fn sessions(&self) -> Result<Listing> {
        let mut cmd = self.command();
        cmd.args(["ls", "--json"]);
        serde_json::from_slice(&execute(cmd).await?).context("invalid Rex session list")
    }

    pub async fn check(&self) -> Result<()> {
        self.sessions().await?.find(&self.settings.session)?;
        Ok(())
    }

    async fn open(&self, title: &str, socket: &Path) -> Result<()> {
        // Parallel reviews may race to create the first tab. Only serialize
        // discovery and creation, never the agent runs.
        let _guard = self.opening.lock().await;
        let sessions = self.sessions().await?;
        let label = &self.settings.session;
        let session = sessions.find(label)?;
        let launch = || self.launch(session, title, socket);
        let mut output = invoke(launch()).await?;
        if !output.status.success()
            && let Some(id) = session
            && window_limit(&String::from_utf8_lossy(&output.stderr))
            && self.make_room(id).await?
        {
            output = invoke(launch()).await?;
        }
        checked(output)?;
        info!(session = label, tab = title, "opened Rex tab");
        Ok(())
    }

    fn launch(&self, session: Option<&str>, title: &str, socket: &Path) -> Command {
        let mut cmd = self.command();
        let label = &self.settings.session;
        match session {
            Some(id) => cmd.args(["window", "new", "-s", id, "--focus=false", title]),
            None => cmd.args(["new", label, "--window", title]),
        };
        // A systemd Rex server may have a different executable search path
        // and different CLI state directories from the daemon's startup probes.
        cmd.args(["--json", "--shell=none", "--", "/usr/bin/env"]);
        for name in ["CODEX_HOME", "CLAUDE_CONFIG_DIR"] {
            cmd.args(["-u", name]);
        }
        for name in ["PATH", "HOME", "CODEX_HOME", "CLAUDE_CONFIG_DIR"] {
            if let Some(value) = env::var_os(name) {
                let mut assignment = std::ffi::OsString::from(format!("{name}="));
                assignment.push(value);
                cmd.arg(assignment);
            }
        }
        cmd.arg(&self.executable).arg("--rex-worker").arg(socket);
        cmd
    }

    async fn make_room(&self, session: &str) -> Result<bool> {
        let mut list = self.command();
        list.args([
            "do",
            "-s",
            session,
            "--json",
            "-e",
            include_str!("rex/finished.lua"),
        ])
        .arg(format!("sid={session}"));
        let runs: BTreeMap<String, Finished> = serde_json::from_slice(&execute(list).await?)?;
        let mut candidates: Vec<_> = runs
            .iter()
            .filter_map(|(block, run)| Some((run.priority()?, block, run.pid)))
            .collect();
        candidates.sort_unstable();
        // Take the same lock as the first user keystroke. The status
        // snapshot alone cannot tell whether a takeover raced this query.
        let Some((failed, block, _eviction)) =
            candidates
                .into_iter()
                .find_map(|((failed, _), block, pid)| {
                    let lock = File::open(format!("/proc/{pid}")).ok()?;
                    lock.try_lock().ok()?;
                    Some((failed, block, lock))
                })
        else {
            return Ok(false);
        };
        let mut close = self.command();
        close.args(["block", "close", "-s", session, block]);
        execute(close).await?;
        info!(
            session,
            block, failed, "retired finished agent to free a Rex tab"
        );
        Ok(true)
    }
}

#[derive(Deserialize)]
struct Finished {
    pid: u32,
    finished: String,
    failed: bool,
}

impl Finished {
    // Errors sort after successes. Within either group prefer the oldest
    // completion, independent of when the run started or the window order.
    fn priority(&self) -> Option<(bool, chrono::DateTime<chrono::FixedOffset>)> {
        // Check the live worker too. A shell can print the same OSC status.
        let cmd = std::fs::read(format!("/proc/{}/cmdline", self.pid)).ok()?;
        let mut args = cmd.split(|&b| b == 0).skip(1);
        if args.next()? != b"--rex-worker" || !args.next()?.ends_with(b"/worker.sock") {
            return None;
        }
        Some((
            self.failed,
            chrono::DateTime::parse_from_rfc3339(&self.finished).ok()?,
        ))
    }
}

fn window_limit(error: &str) -> bool {
    error
        .split_once("limit reached: the session already has its maximum of ")
        .and_then(|(_, tail)| tail.split_once(" windows; close one before opening another"))
        .is_some_and(|(count, _)| count.parse::<u32>().is_ok())
}

async fn invoke(mut cmd: Command) -> Result<Output> {
    timeout(START_TIMEOUT, cmd.output())
        .await
        .context("Rex command timed out")?
        .context("cannot run rex")
}

async fn execute(cmd: Command) -> Result<Vec<u8>> {
    checked(invoke(cmd).await?)
}

fn checked(out: Output) -> Result<Vec<u8>> {
    ensure!(
        out.status.success(),
        "rex exited with {}: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    );
    Ok(out.stdout)
}

struct RexAgent {
    rex: Arc<Rex>,
    config: AgentConfig,
    label: AgentLabel,
}

#[derive(Serialize, Deserialize)]
struct Job {
    #[serde(default)]
    trust_workspace: bool,
    agent: AgentConfig,
    workspace: AgentWorkspace,
    prompt: String,
    success_seconds: u32,
    failure_seconds: u32,
}

type Reply = Result<AgentRun, String>;

#[async_trait]
impl Agent for RexAgent {
    fn label(&self) -> &AgentLabel {
        &self.label
    }

    async fn run(&self, workspace: &AgentWorkspace, prompt: &str) -> Result<AgentRun> {
        // Keep the socket outside the checkout and the path short enough for
        // sockaddr_un. Keep the prompt and agent arguments out of Rex history.
        let dir = tempfile::Builder::new()
            .prefix("maid-rex-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let path = dir.path().join("worker.sock");
        let listener = UnixListener::bind(&path)?;
        let title = format!("{} · {}", workspace.target, self.label.kind);
        self.rex.open(&title, &path).await?;
        let (mut stream, _) = timeout(START_TIMEOUT, listener.accept())
            .await
            .context("Rex worker did not connect")??;
        drop(listener);
        drop(dir);
        let job = Job {
            trust_workspace: workspace.trusted_by(&self.rex.settings.trusted_repositories),
            agent: self.config.clone(),
            workspace: workspace.clone(),
            prompt: prompt.to_owned(),
            success_seconds: self.rex.settings.cleanup_delay_seconds,
            failure_seconds: self.rex.settings.failure_cleanup_delay_seconds,
        };
        let mut request = serde_json::to_vec(&job)?;
        drop(job);
        request.push(b'\n');
        timeout(START_TIMEOUT, stream.write_all(&request))
            .await
            .context("Rex worker did not read job")??;
        drop(request);
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await?;
        ensure!(
            !response.is_empty(),
            "Rex worker disconnected before returning a result"
        );
        serde_json::from_slice::<Reply>(&response)?.map_err(anyhow::Error::msg)
    }
}

fn printable(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// Worker entry point. Never start the daemon, load GitHub credentials or
/// acquire daemon locks in a tab.
#[tokio::main(flavor = "current_thread")]
pub async fn worker(path: PathBuf) -> Result<()> {
    let mut stream = BufReader::new(UnixStream::connect(path).await?);
    ensure!(
        stream.get_ref().peer_cred()?.uid() == rustix::process::geteuid().as_raw(),
        "unexpected Maid socket owner"
    );
    let mut request = String::new();
    timeout(START_TIMEOUT, stream.read_line(&mut request)).await??;
    ensure!(request.ends_with('\n'), "incomplete Rex worker request");
    let job: Job = serde_json::from_str(&request)?;
    drop(request);
    let started = Instant::now();
    let Some(reply) = run_job(&job, &mut stream, started).await else {
        return Ok(());
    };
    drop(job.prompt);
    let delay = Duration::from_secs(
        if reply.is_ok() {
            job.success_seconds
        } else {
            job.failure_seconds
        }
        .into(),
    );
    let kind = job.agent.kind;
    // Secure storage before returning the review. The daemon cleans up as
    // soon as it reads EOF. Failure to resume must never lose the review.
    let handoff = reply
        .as_ref()
        .ok()
        .and_then(|run| run.session_id.as_deref())
        .filter(|id| !delay.is_zero() && resumable(kind, id))
        .map(|id| job.workspace.retain().map(|guard| (guard, id.to_owned())));
    stream
        .get_mut()
        .write_all(&serde_json::to_vec(&reply)?)
        .await?;
    stream.get_mut().shutdown().await?;
    drop(stream);
    show_result(kind, reply, started.elapsed().as_secs());
    if delay.is_zero() {
        return Ok(());
    }
    let close_at = Instant::now() + delay;
    match handoff {
        Some(Ok((_guard, id))) => {
            println!(
                "Opening {kind} in the reviewed checkout. Type to keep this tab.
This workspace is temporary. Export changes before exiting."
            );
            match resume(&job.agent, &job.workspace, &id, delay, job.trust_workspace).await {
                Ok(()) => return Ok(()),
                Err(error) => eprintln!("Could not continue {kind}: {error:#}"),
            }
        }
        Some(Err(error)) => eprintln!("Could not retain checkout: {error}"),
        None => {}
    }
    println!(
        "Closing tab in {}s",
        close_at.saturating_duration_since(Instant::now()).as_secs()
    );
    tokio::time::sleep_until(close_at).await;
    Ok(())
}

// Both CLIs return UUIDs. Never interpret an empty value, flag or session
// name as a request to open another conversation.
fn resumable(kind: AgentKind, id: &str) -> bool {
    matches!(kind, AgentKind::Codex | AgentKind::Claude)
        && id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

async fn resume(
    agent: &AgentConfig,
    workspace: &AgentWorkspace,
    id: &str,
    delay: Duration,
    trust_workspace: bool,
) -> Result<()> {
    let kind = agent.kind;
    let mut cmd = AgentSandbox::for_agent(kind)?.interactive(
        workspace,
        &agent.bin,
        trust_workspace.then_some(kind),
    );
    match kind {
        AgentKind::Codex => cmd.args([
            "--ask-for-approval",
            "on-request",
            "--sandbox",
            "workspace-write",
            "resume",
            "--include-non-interactive",
            "--all",
            id,
        ]),
        AgentKind::Claude => cmd.args(["--permission-mode", "manual", "--resume", id]),
        AgentKind::Antigravity => anyhow::bail!("no interactive handoff for {kind}"),
    };
    terminal::run(cmd, delay).await
}

// EOF means the daemon cancelled this run or exited. Dropping the pending
// agent future kills Bubblewrap and its PID namespace.
async fn run_job(job: &Job, stream: &mut BufReader<UnixStream>, started: Instant) -> Option<Reply> {
    let agent = local_agent(&job.agent);
    println!(
        "{} · {}",
        printable(&job.workspace.target),
        printable(&agent.label().to_string())
    );
    // Keep our own OSC 7501 record. A native CLI can replace the default
    // record on startup, while the tab is still eligible for eviction.
    println!("\x1b]7501;state=working:app=maid:id=maid-review\x07Running in Bubblewrap\n");
    let mut probe = [0u8; 1];
    let mut run = std::pin::pin!(agent.run(&job.workspace, &job.prompt));
    let result = loop {
        tokio::select! {
            _ = stream.read(&mut probe) => return None,
            result = &mut run => break result,
            _ = sleep(Duration::from_secs(15)) => println!("Running for {}s", started.elapsed().as_secs()),
        }
    };
    Some(result.map_err(|error| format!("{error:#}")))
}

fn show_result(kind: crate::agent::AgentKind, reply: Reply, elapsed: u64) {
    match reply {
        Ok(run) => {
            println!(
                "\x1b]7501;state=done:app=maid:id=maid-review\x07{}\n\nCompleted in {elapsed}s",
                printable(&run.response)
            );
            if let Some(id) = run.session_id {
                println!("Resume: {}", printable(&kind.resume_command(&id)));
            }
        }
        Err(error) => println!(
            "\x1b]7501;state=error:app=maid:id=maid-review\x07Failed after {elapsed}s\n{}",
            printable(&error)
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_only_exact_session_ids_for_supported_agents() {
        let id = "01a289ae-0a6c-7983-a1c9-2971f267f0ae";
        for kind in [AgentKind::Claude, AgentKind::Codex] {
            assert!(resumable(kind, id));
            for invalid in [
                "",
                "--last",
                &id[1..],
                &id.replace('-', "0"),
                &id.replace('a', "x"),
            ] {
                assert!(!resumable(kind, invalid));
            }
        }
        assert!(!resumable(AgentKind::Antigravity, id));
    }

    #[test]
    fn select_only_an_unambiguous_exact_session_label() {
        let list: Listing = serde_json::from_str(
            r#"{"sessions":[
            {"session_id":"unlabelled"},
            {"session_id":"1","label":"maid-dev"},
            {"session_id":"2","label":"maid"},
            {"session_id":"3","label":"maid-dev"}
        ]}"#,
        )
        .unwrap();
        assert_eq!(list.find("mai").unwrap(), None);
        assert_eq!(list.find("maid").unwrap(), Some("2"));
        assert!(list.find("maid-dev").is_err());
    }

    #[test]
    fn only_the_session_window_limit_allows_eviction() {
        let error = "limit reached: the session already has its maximum of 64 windows; close one before opening another";
        assert!(window_limit(&format!(
            "Error: {error} (status=409 code=conflict)"
        )));
        for invalid in [
            error.replace("windows", "blocks"),
            error.replace("session", "server"),
            error.replace("64", "many"),
            "permission denied".to_owned(),
        ] {
            assert!(!window_limit(&invalid));
        }
    }

    #[test]
    fn output_cannot_send_terminal_commands() {
        assert_eq!(
            printable("hello\n\t\x1b]7501;state=error\x07\r\u{009b}β"),
            "hello\n\t]7501;state=errorβ"
        );
    }
}
