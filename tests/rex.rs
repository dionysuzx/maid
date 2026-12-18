//! End-to-end tests against a private server, never the developer's Rex session.
use maid::{
    agent::{Agent, AgentKind},
    config::{AgentConfig, RexConfig},
    rex::Rex,
    workspace::Workspace,
};
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    process::{Child, Command},
    sync::Arc,
    time::Duration,
};
use tokio::time::{sleep, timeout};

struct Server {
    child: Child,
    socket: PathBuf,
    dir: tempfile::TempDir,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    async fn start() -> Self {
        Self::with_limit(64).await
    }

    async fn with_limit(limit: u32) -> Self {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let home = dir.path();
        let socket = home.join("rex.sock");
        let child = Command::new("rex")
            .env_clear()
            .env("HOME", home)
            .env("PATH", std::env::var_os("PATH").unwrap())
            .env("USER", "maid-test")
            .env("SHELL", "/bin/sh")
            .env("XDG_RUNTIME_DIR", home)
            .current_dir(home)
            .args(["server", "run", "--restore=false", "--listen"])
            .arg(format!("unix://{}", socket.display()))
            .arg("--state-dir")
            .arg(home.join("state"))
            .arg(format!("--max-windows={limit}"))
            .arg("--log-level=error")
            .spawn()
            .expect("install rex to run this test");
        let server = Self { child, socket, dir };
        timeout(Duration::from_secs(5), async {
            while !server.socket.exists() {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        server
    }

    fn cli(&self, args: &[&str]) -> String {
        let result = Command::new("rex")
            .arg("--autostart=false")
            .arg("-S")
            .arg(format!("unix://{}", self.socket.display()))
            .args(args)
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    }

    fn tabs(&self) -> Vec<Value> {
        let session: Value =
            serde_json::from_str(&self.cli(&["session", "inspect", "maid", "--json"])).unwrap();
        session["windows"].as_array().cloned().unwrap_or_default()
    }

    fn status_records(&self, block: &str) -> Vec<Value> {
        let status: Value = serde_json::from_str(&self.cli(&[
            "block",
            "call",
            "-s",
            "maid",
            "-b",
            block,
            "program_status",
        ]))
        .unwrap();
        status["records"].as_array().cloned().unwrap_or_default()
    }

    fn status(&self, block: &str) -> String {
        let records = self.status_records(block);
        let maid = records
            .iter()
            .find(|r| r["id"] == "maid-review" && r["app"] == "maid")
            .unwrap();
        maid["state"].as_str().unwrap().to_owned()
    }

    async fn wait_for_tabs(&self, count: usize) -> Vec<Value> {
        timeout(Duration::from_secs(6), async {
            loop {
                let tabs = self.tabs();
                if tabs.len() == count {
                    return tabs;
                }
                sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap()
    }

    fn rex(&self, success: u32, failure: u32) -> Arc<Rex> {
        Rex::local(
            RexConfig {
                trusted_repositories: Vec::new(),
                session: "maid".into(),
                cleanup_delay_seconds: success,
                failure_cleanup_delay_seconds: failure,
            },
            env!("CARGO_BIN_EXE_maid").into(),
            &self.socket,
        )
    }

    fn agent(&self, rex: &Arc<Rex>, kind: AgentKind, script: &str) -> Arc<dyn Agent> {
        let path = self.dir.path().join(kind.as_str());
        fs::write(&path, format!("#!/bin/sh\nset -eu\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        rex.agent(&AgentConfig {
            kind,
            bin: path.display().to_string(),
            model: "model".into(),
            effort: "high".into(),
        })
    }

    async fn start_run(
        &self,
        agent: Arc<dyn Agent>,
    ) -> (
        Workspace,
        tokio::task::JoinHandle<anyhow::Result<maid::agent::AgentRun>>,
    ) {
        let workspace = self.workspace();
        let paths = workspace.for_agent("org/project#7");
        let task = tokio::spawn(async move { agent.run(&paths, "p").await });
        timeout(Duration::from_secs(10), async {
            while !workspace.checkout().join("ready").exists() {
                assert!(!task.is_finished());
                sleep(Duration::from_millis(30)).await;
            }
        })
        .await
        .unwrap();
        (workspace, task)
    }

    fn workspace(&self) -> Workspace {
        let repo = self.dir.path().join("repo.git");
        fs::create_dir_all(&repo).unwrap();
        Workspace::create_in(self.dir.path(), repo).unwrap()
    }
}

#[tokio::test]
#[ignore = "requires the Rex CLI and Bubblewrap with OverlayFS"]
async fn concurrent_agents_report_before_tab_cleanup_and_reuse_the_empty_session() {
    let server = Server::start().await;
    let rex = server.rex(2, 0);
    rex.check().await.unwrap();
    let codex = server.agent(
        &rex,
        AgentKind::Codex,
        r#"
cat > prompt
echo '{"type":"thread.started","thread_id":"abc"}'
echo '{"type":"item.completed","item":{"type":"agent_message","text":"approved"}}'
"#,
    );
    let claude = server.agent(
        &rex,
        AgentKind::Claude,
        r#"
cat >/dev/null
echo '{"is_error":true,"result":"bad request"}'
exit 1
"#,
    );
    let a = server.workspace();
    let b = server.workspace();
    let first = a.for_agent("owner/repo#1");
    let second = b.for_agent("owner/repo#1");
    let prompt = "private prompt\n$HOME; 'quoted'";
    let (ok, fail) = timeout(Duration::from_secs(20), async {
        tokio::join!(codex.run(&first, prompt), claude.run(&second, prompt))
    })
    .await
    .unwrap();
    let run = ok.unwrap();
    assert_eq!(run.response, "approved");
    assert_eq!(run.session_id.as_deref(), Some("abc"));
    assert!(fail.unwrap_err().to_string().contains("bad request"));
    assert_eq!(
        fs::read_to_string(a.checkout().join("prompt")).unwrap(),
        prompt
    );
    a.remove().await.unwrap();
    b.remove().await.unwrap();
    let listing = server.cli(&["ls", "--json"]);
    let sessions: Value = serde_json::from_str(&listing).unwrap();
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);
    let tabs = server.wait_for_tabs(1).await;
    assert_eq!(tabs[0]["label"], "owner/repo#1 · codex");
    let block = tabs[0]["focused_block_id"].as_str().unwrap();
    let screen = server.cli(&["capture", "-s", "maid", "-b", block, "--trim"]);
    assert!(
        screen.contains("approved") && !screen.contains("private prompt"),
        "{screen}"
    );
    assert_eq!(server.status(block), "done");
    server.wait_for_tabs(0).await;
    let c = server.workspace();
    let failing = server.agent(
        &server.rex(0, 2),
        AgentKind::Antigravity,
        r#"cat >/dev/null
echo 'bad request' >&2
exit 1"#,
    );
    let error = failing
        .run(&c.for_agent("owner/repo#2"), "p")
        .await
        .unwrap_err();
    assert!(error.to_string().contains("bad request"));
    assert_eq!(server.cli(&["ls", "--json"]), listing);
    c.remove().await.unwrap();
    let tabs = server.wait_for_tabs(1).await;
    assert_eq!(tabs[0]["label"], "owner/repo#2 · antigravity");
    assert_eq!(
        server.status(tabs[0]["focused_block_id"].as_str().unwrap()),
        "error"
    );
    server.wait_for_tabs(0).await;
}

#[tokio::test]
#[ignore = "requires the Rex CLI and Bubblewrap with OverlayFS"]
async fn closing_a_live_tab_cancels_the_agent() {
    let server = Server::start().await;
    let agent = server.agent(
        &server.rex(0, 0),
        AgentKind::Claude,
        "cat >/dev/null; touch ready; exec sleep 60",
    );
    let (workspace, task) = server.start_run(agent).await;
    let tabs = server.tabs();
    assert_eq!(
        server.status(tabs[0]["focused_block_id"].as_str().unwrap()),
        "working"
    );
    server.cli(&[
        "window",
        "close",
        "-s",
        "maid",
        tabs[0]["window_id"].as_str().unwrap(),
    ]);
    let result = timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_err());
    server.wait_for_tabs(0).await;
    workspace.remove().await.unwrap();
}

#[tokio::test]
#[ignore = "requires the Rex CLI and Bubblewrap with OverlayFS"]
async fn dropping_the_daemon_connection_stops_the_worker_and_its_sandbox() {
    let server = Server::start().await;
    let agent = server.agent(
        &server.rex(60, 60),
        AgentKind::Antigravity,
        "cat >/dev/null; exec 9>active; flock 9; touch ready; exec sleep 60",
    );
    let (workspace, task) = server.start_run(agent).await;
    let lock = fs::File::open(workspace.checkout().join("active")).unwrap();
    assert!(matches!(
        lock.try_lock(),
        Err(std::fs::TryLockError::WouldBlock)
    ));
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    server.wait_for_tabs(0).await;
    timeout(Duration::from_secs(3), async {
        loop {
            match lock.try_lock() {
                Ok(()) => break,
                Err(std::fs::TryLockError::WouldBlock) => sleep(Duration::from_millis(20)).await,
                Err(error) => panic!("{error}"),
            }
        }
    })
    .await
    .unwrap();
    workspace.remove().await.unwrap();
}

#[tokio::test]
#[ignore = "requires the Rex CLI and Bubblewrap with OverlayFS"]
async fn full_session_retires_oldest_success_before_older_failures() {
    let server = Server::with_limit(3).await;
    let agent = server.agent(
        &server.rex(43_200, 86_400),
        AgentKind::Claude,
        r#"
if grep -q fail; then
    echo '{"is_error": true, "result":"logged out"}'
    exit 1
fi
echo '{"result":"ok"}'
"#,
    );
    for n in 1..=6 {
        let workspace = server.workspace();
        let paths = workspace.for_agent(format!("org/repo#{n}"));
        let fail = !matches!(n, 2 | 3);
        let run = agent.run(&paths, if fail { "fail" } else { "pass" }).await;
        if fail {
            let error = run.unwrap_err();
            assert!(error.to_string().contains("logged out"), "{error:#}");
        } else {
            assert_eq!(run.unwrap().response, "ok");
        }
        workspace.remove().await.unwrap();
        let mut labels: Vec<_> = server
            .tabs()
            .into_iter()
            .map(|tab| tab["label"].as_str().unwrap().to_owned())
            .collect();
        labels.sort();
        let expected = match n {
            1 => vec![1],
            2 => vec![1, 2],
            3 => vec![1, 2, 3],
            4 => vec![1, 3, 4],
            5 => vec![1, 4, 5],
            _ => vec![4, 5, 6],
        };
        assert_eq!(
            labels,
            expected
                .iter()
                .map(|id| format!("org/repo#{id} · claude"))
                .collect::<Vec<_>>()
        );
    }
}

#[tokio::test]
#[ignore = "requires the Rex CLI and Bubblewrap with OverlayFS"]
async fn full_session_preserves_active_agents_and_manual_tabs() {
    let server = Server::with_limit(2).await;
    let rex = server.rex(60, 60);
    let active = server.agent(
        &rex,
        AgentKind::Claude,
        "cat >/dev/null; touch ready; exec sleep 60",
    );
    let (workspace, task) = server.start_run(active).await;
    server.cli(&[
        "window",
        "new",
        "-s",
        "maid",
        "manual",
        "--shell=none",
        "--",
        "/bin/sh",
        "-c",
        r#"printf '\033]7501;state=done:app=maid\007'; exec sleep 60"#,
    ]);
    let before = server.tabs();
    let other = server.workspace();
    let new_agent = server.agent(&rex, AgentKind::Codex, "exit 1");
    let err = new_agent
        .run(&other.for_agent("org/repo#8"), "p")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("maximum of 2 windows"), "{err:#}");
    assert_eq!(server.tabs(), before);
    assert!(!task.is_finished());
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    server.wait_for_tabs(1).await;
    workspace.remove().await.unwrap();
    other.remove().await.unwrap();
}

#[tokio::test]
#[ignore = "requires the Rex CLI and Bubblewrap with OverlayFS"]
async fn a_split_window_cannot_free_a_slot() {
    let server = Server::with_limit(1).await;
    let agent = server.agent(
        &server.rex(60, 60),
        AgentKind::Claude,
        r#"cat >/dev/null
echo '{"result":"ok"}'"#,
    );
    let first = server.workspace();
    agent
        .run(&first.for_agent("org/project#1"), "p")
        .await
        .unwrap();
    first.remove().await.unwrap();
    let original = server.tabs();
    let block = original[0]["focused_block_id"].as_str().unwrap();
    server.cli(&[
        "split",
        "-s",
        "maid",
        "-b",
        block,
        "--shell=none",
        "--",
        "/bin/sleep",
        "60",
    ]);
    let before = server.tabs();
    let second = server.workspace();
    let err = agent
        .run(&second.for_agent("org/project#2"), "p")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("maximum of 1 windows"), "{err:#}");
    assert_eq!(server.tabs(), before);
    second.remove().await.unwrap();
}

const SESSION: &str = "01a289ae-0a6c-7983-a1c9-2971f267f0ae";
const RESUMING_AGENT: &str = r#"
if [ -t 0 ]; then
    test -t 1 && test -t 2 || exit 2
    stty size </dev/tty > size
    test "$(cat prompt)" = review
    test "$(cat /tmp/state)" = saved
    printf '%s\n' "$@" > args
    case "$0" in
        *codex) app=codex ;;
        *claude) app=claude-code ;;
    esac
    printf '\033]7501;state=idle:app=%s\007' "$app"
    echo native-ready
    touch ready
    IFS= read -r text
    printf '%s' "$text" > typed
    IFS= read -r text
    test "$text" = exit
    exit 0
fi
cat > prompt
echo saved >/tmp/state
case "$0" in
    *codex)
        echo '{"type":"thread.started","thread_id":"01a289ae-0a6c-7983-a1c9-2971f267f0ae"}'
        echo '{"type":"item.completed","item":{"type":"agent_message","text":"reviewed"}}'
        ;;
    *claude)
        echo '{"result":"reviewed","session_id":"01a289ae-0a6c-7983-a1c9-2971f267f0ae"}'
        ;;
esac
"#;

async fn resumed(server: &Server, kind: AgentKind, delay: u32) -> (PathBuf, String) {
    let agent = server.agent(&server.rex(delay, 60), kind, RESUMING_AGENT);
    let workspace = server.workspace();
    let checkout = workspace.checkout();
    let result = timeout(
        Duration::from_secs(10),
        agent.run(&workspace.for_agent("org/project#7"), "review"),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(result.response, "reviewed");
    assert_eq!(result.session_id.as_deref(), Some(SESSION));
    workspace.remove().await.unwrap();
    let tabs = server.wait_for_tabs(1).await;
    let block = tabs[0]["focused_block_id"].as_str().unwrap().to_owned();
    for _ in 0..80 {
        if checkout.join("ready").exists() {
            break;
        }
        sleep(Duration::from_millis(25)).await;
    }
    let screen = server.cli(&["capture", "-s", "maid", "-b", &block, "--trim"]);
    assert!(screen.contains("native-ready"), "{screen}");
    assert_eq!(server.status(&block), "done");
    let args = fs::read_to_string(checkout.join("args")).unwrap();
    let flags = match kind {
        AgentKind::Claude => "--permission-mode\nmanual\n--resume",
        AgentKind::Codex => {
            "--ask-for-approval\non-request\n--sandbox\nworkspace-write\nresume\n--include-non-interactive\n--all"
        }
        AgentKind::Antigravity => unreachable!(),
    };
    assert_eq!(args, format!("{flags}\n{SESSION}\n"));
    assert!(
        fs::read_to_string(checkout.join("size"))
            .unwrap()
            .split_whitespace()
            .all(|n| n.parse::<usize>().unwrap() > 0)
    );
    (checkout, block)
}

#[tokio::test]
#[ignore = "requires the Rex CLI and Bubblewrap with OverlayFS"]
async fn native_codex_keeps_the_checkout_and_first_input_protects_it_from_cleanup() {
    let server = Server::with_limit(1).await;
    let (checkout, block) = resumed(&server, AgentKind::Codex, 2).await;
    server.cli(&["send", "-s", "maid", "-b", &block, "f"]);
    sleep(Duration::from_secs(2)).await;
    let records = server.status_records(&block);
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["app"], "codex");
    assert_eq!(records[0]["state"], "idle");
    server.cli(&["send", "-s", "maid", "-b", &block, "ollow up\r"]);
    timeout(Duration::from_secs(3), async {
        while !checkout.join("typed").exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        fs::read_to_string(checkout.join("typed")).unwrap(),
        "follow up"
    );
    let next = server.workspace();
    let agent = server.agent(&server.rex(0, 0), AgentKind::Claude, "exit 1");
    let err = agent
        .run(&next.for_agent("org/project#8"), "review")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("maximum of 1 windows"), "{err:#}");
    next.remove().await.unwrap();

    server.cli(&["send", "-s", "maid", "-b", &block, "exit\r"]);
    server.wait_for_tabs(0).await;
    assert!(!checkout.parent().unwrap().exists());
}

#[tokio::test]
#[ignore = "requires the Rex CLI and Bubblewrap with OverlayFS"]
async fn scrolling_preserves_the_native_claude_status() {
    let server = Server::start().await;
    let (checkout, block) = resumed(&server, AgentKind::Claude, 60).await;
    let before = server.status_records(&block);
    let native = before.iter().find(|r| r["app"] == "claude-code").unwrap();
    // A mouse wheel event delivered to the agent as SGR mouse input.
    let wheel = "\x1b[<64;12;8M";
    server.cli(&["send", "-s", "maid", "-b", &block, wheel]);
    timeout(Duration::from_secs(3), async {
        while server
            .status_records(&block)
            .iter()
            .any(|r| r["id"] == "maid-review")
        {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(server.status_records(&block), std::slice::from_ref(native));
    server.cli(&["send", "-s", "maid", "-b", &block, "\r"]);
    timeout(Duration::from_secs(3), async {
        while fs::read_to_string(checkout.join("typed")).unwrap_or_default() != wheel {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    server.cli(&["send", "-s", "maid", "-b", &block, "exit\r"]);
    server.wait_for_tabs(0).await;
}

#[tokio::test]
#[ignore = "requires the Rex CLI and Bubblewrap with OverlayFS"]
async fn interrupting_a_resumed_agent_closes_the_tab() {
    let server = Server::start().await;
    let (checkout, block) = resumed(&server, AgentKind::Claude, 60).await;
    server.cli(&["send", "-s", "maid", "-b", &block, "\x03"]);
    server.wait_for_tabs(0).await;
    assert!(!checkout.parent().unwrap().exists());
}

#[tokio::test]
#[ignore = "requires the Rex CLI and Bubblewrap with OverlayFS"]
async fn native_claude_expires_if_untouched() {
    let server = Server::start().await;
    let (checkout, _) = resumed(&server, AgentKind::Claude, 2).await;
    server.wait_for_tabs(0).await;
    assert!(!checkout.parent().unwrap().exists());
}

#[tokio::test]
#[ignore = "requires the Rex CLI and Bubblewrap with OverlayFS"]
async fn native_claude_releases_the_checkout_when_evicted() {
    let server = Server::with_limit(1).await;
    let (checkout, _) = resumed(&server, AgentKind::Claude, 60).await;
    let next = server.workspace();
    let agent = server.agent(&server.rex(0, 0), AgentKind::Codex,
        r#"cat >/dev/null; echo '{"type":"item.completed","item":{"type":"agent_message","text":"ok"}}'"#);
    agent
        .run(&next.for_agent("org/project#8"), "review")
        .await
        .unwrap();
    next.remove().await.unwrap();
    server.wait_for_tabs(0).await;
    timeout(Duration::from_secs(3), async {
        while checkout.parent().unwrap().exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires the Rex CLI and Bubblewrap with OverlayFS"]
async fn a_failed_native_launch_does_not_replace_the_review_or_hold_the_checkout() {
    let server = Server::start().await;
    let agent = server.agent(
        &server.rex(3, 60),
        AgentKind::Claude,
        r#"
if [ -t 0 ]; then echo "no saved conversation" >&2; exit 1; fi
cat >/dev/null
echo '{"result":"reviewed","session_id":"01a289ae-0a6c-7983-a1c9-2971f267f0ae"}'"#,
    );
    let workspace = server.workspace();
    let root = workspace.root().to_owned();
    let result = agent
        .run(&workspace.for_agent("org/project#7"), "review")
        .await
        .unwrap();
    assert_eq!(result.response, "reviewed");
    workspace.remove().await.unwrap();
    let tabs = server.wait_for_tabs(1).await;
    let block = tabs[0]["focused_block_id"].as_str().unwrap();
    timeout(Duration::from_secs(2), async {
        while root.exists() {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let screen = server.cli(&["capture", "-s", "maid", "-b", block, "--trim"]);
    assert!(
        screen.contains("reviewed") && screen.contains("no saved conversation"),
        "{screen}"
    );
    server.wait_for_tabs(0).await;
}

#[tokio::test]
#[ignore = "requires the Rex CLI and Bubblewrap with OverlayFS"]
async fn zero_retention_skips_native_launch() {
    let server = Server::start().await;
    let agent = server.agent(&server.rex(0, 60), AgentKind::Codex, RESUMING_AGENT);
    let workspace = server.workspace();
    let result = agent
        .run(&workspace.for_agent("org/project#7"), "review")
        .await
        .unwrap();
    assert_eq!(result.session_id.as_deref(), Some(SESSION));
    server.wait_for_tabs(0).await;
    assert!(workspace.checkout().join("prompt").exists());
    assert!(!workspace.checkout().join("ready").exists());
    workspace.remove().await.unwrap();
}
