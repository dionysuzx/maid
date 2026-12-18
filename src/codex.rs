use crate::{
    agent::{Agent, AgentKind, AgentLabel, AgentRun},
    sandbox::AgentSandbox,
    workspace::AgentWorkspace,
};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serde::Deserialize;
use std::{path::PathBuf, time::Duration};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader};
use tokio::process::Child;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tracing::{info, warn};

const CODEX_EXIT_AFTER_COMPLETION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Debug)]
pub struct CodexCli {
    bin: String,
    label: AgentLabel,
    exit_after_completion_timeout: Duration,
}

impl CodexCli {
    pub fn new(
        bin: impl Into<String>,
        model: impl Into<String>,
        reasoning_effort: impl Into<String>,
    ) -> Self {
        Self {
            bin: bin.into(),
            label: AgentLabel {
                kind: AgentKind::Codex,
                model: model.into(),
                effort: reasoning_effort.into(),
            },
            exit_after_completion_timeout: CODEX_EXIT_AFTER_COMPLETION_TIMEOUT,
        }
    }

    #[cfg(test)]
    fn with_exit_after_completion_timeout(mut self, timeout: Duration) -> Self {
        self.exit_after_completion_timeout = timeout;
        self
    }
}

#[async_trait]
impl Agent for CodexCli {
    fn label(&self) -> &AgentLabel {
        &self.label
    }

    async fn run(&self, workspace: &AgentWorkspace, prompt: &str) -> Result<AgentRun> {
        let output_path = workspace.root().join("codex-last-message.md");

        let mut command = AgentSandbox::for_agent(self.label.kind)?.command(workspace, &self.bin);
        command.arg("--ask-for-approval").arg("never");
        command.arg("--model").arg(&self.label.model);
        command.arg("--config").arg(codex_config_string(
            "model_reasoning_effort",
            &self.label.effort,
        ));
        let mut child = command
            .arg("exec")
            .arg("--color")
            .arg("never")
            .arg("--json")
            .arg("--skip-git-repo-check")
            .arg("--sandbox")
            .arg("danger-full-access")
            .arg("--output-last-message")
            .arg(&output_path)
            .arg("-")
            .spawn()
            .with_context(|| format!("failed to start {} via bwrap", self.bin))?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("failed to open Codex stdin"))?;
        stdin
            .write_all(prompt.as_bytes())
            .await
            .context("failed to write Codex prompt")?;
        drop(stdin);

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("failed to open Codex stdout"))?;
        let (completed_tx, completed_rx) = oneshot::channel();
        let (json, ()) = tokio::try_join!(
            read_codex_stdout(stdout, completed_tx, workspace.checkout()),
            wait_for_exit(child, completed_rx, self.exit_after_completion_timeout)
        )?;

        let response = match tokio::fs::read_to_string(&output_path).await {
            Ok(response) if !response.trim().is_empty() => response,
            _ => json.last_message.unwrap_or_default(),
        };
        let response = response.trim().to_string();
        if response.is_empty() {
            return Err(anyhow!("Codex produced an empty response"));
        }

        Ok(AgentRun {
            response,
            session_id: json.session_id,
        })
    }
}

/// Give Codex a chance to finish writing its result after the completion
/// event. On timeout, dropping the wait future kills Bubblewrap and its PID
/// namespace, so even an inherited stdout pipe reaches EOF.
async fn wait_for_exit(
    child: Child,
    completed: oneshot::Receiver<()>,
    grace: Duration,
) -> Result<()> {
    let mut exit = std::pin::pin!(child.wait_with_output());
    let output = tokio::select! {
        output = &mut exit => output,
        Ok(()) = completed => match timeout(grace, exit).await {
            Ok(output) => output,
            Err(_) => {
                warn!("Codex did not exit after completion; terminating wrapper");
                return Ok(());
            }
        }
    }
    .context("Codex failed to run")?;
    if !output.status.success() {
        return Err(anyhow!(
            "Codex exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(())
}

async fn read_codex_stdout(
    stdout: impl AsyncRead + Unpin,
    completed: oneshot::Sender<()>,
    worktree: PathBuf,
) -> Result<CodexJsonEvents> {
    let mut completed = Some(completed);
    let mut events = CodexJsonEvents::default();
    let mut lines = BufReader::new(stdout).lines();
    while let Some(line) = lines
        .next_line()
        .await
        .context("failed to read Codex stdout")?
    {
        let observed = events.observe_line(&line);
        if observed.completed
            && let Some(sender) = completed.take()
        {
            let _ = sender.send(());
        }
        if let Some(session_id) = observed.session_id {
            info!(
                worktree = %worktree.display(),
                codex_session_id = %session_id,
                "codex session started"
            );
        }
    }
    Ok(events)
}

fn codex_config_string(key: &str, value: &str) -> String {
    format!("{key}={}", toml::Value::String(value.to_string()))
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct CodexJsonEvents {
    session_id: Option<String>,
    last_message: Option<String>,
}

impl CodexJsonEvents {
    #[cfg(test)]
    fn parse(stdout: &[u8]) -> Self {
        let mut events = Self::default();
        for line in String::from_utf8_lossy(stdout).lines() {
            events.observe_line(line);
        }
        events
    }

    fn observe_line(&mut self, line: &str) -> ObservedCodexLine {
        let Ok(event) = serde_json::from_str::<CodexJsonEvent>(line) else {
            return ObservedCodexLine::default();
        };
        match event {
            CodexJsonEvent::ThreadStarted { thread_id } => {
                let is_first_session = self.session_id.is_none();
                self.session_id = Some(thread_id.clone());
                ObservedCodexLine {
                    session_id: is_first_session.then_some(thread_id),
                    completed: false,
                }
            }
            CodexJsonEvent::ItemCompleted { item } => {
                if let CodexJsonItem::AgentMessage { text } = item {
                    self.last_message = Some(text);
                }
                ObservedCodexLine::default()
            }
            CodexJsonEvent::TurnCompleted | CodexJsonEvent::TaskComplete => ObservedCodexLine {
                session_id: None,
                completed: true,
            },
            CodexJsonEvent::Other => ObservedCodexLine::default(),
        }
    }
}

#[derive(Default)]
struct ObservedCodexLine {
    session_id: Option<String>,
    completed: bool,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum CodexJsonEvent {
    #[serde(rename = "thread.started")]
    ThreadStarted { thread_id: String },
    #[serde(rename = "item.completed")]
    ItemCompleted { item: CodexJsonItem },
    #[serde(rename = "turn.completed")]
    TurnCompleted,
    #[serde(rename = "task_complete")]
    TaskComplete,
    #[serde(other)]
    Other,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type")]
enum CodexJsonItem {
    #[serde(rename = "agent_message")]
    AgentMessage { text: String },
    #[serde(other)]
    Other,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::write_script;
    use crate::workspace::Workspace;
    use tokio::time::timeout;

    // Include disk-backed overlay setup and teardown under build load.
    // Both stuck fixtures sleep for 60s so natural exit cannot pass the test.
    const RUN_DEADLINE: Duration = Duration::from_secs(15);

    #[test]
    fn parses_codex_session_id_and_last_agent_message_from_json_events() {
        let mut events = CodexJsonEvents::default();
        assert!(
            events
                .observe_line(r#"{"type":"turn.completed","usage":{"input_tokens":1}}"#)
                .completed
        );

        let events = CodexJsonEvents::parse(
            br#"{"type":"thread.started","thread_id":"019e64fd-8369-7453-9cdc-4b14b388f618"}
{"type":"turn.started"}
{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"first"}}
{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"final"}}
{"type":"turn.completed","usage":{"input_tokens":1}}"#,
        );

        assert_eq!(
            events.session_id.as_deref(),
            Some("019e64fd-8369-7453-9cdc-4b14b388f618")
        );
        assert_eq!(events.last_message.as_deref(), Some("final"));
    }

    #[test]
    fn ignores_non_json_lines_and_unknown_events() {
        let events = CodexJsonEvents::parse(
            br#"not json
{"type":"unknown.event","value":1}
{"type":"item.completed","item":{"id":"item_0","type":"tool_call","text":"ignored"}}"#,
        );

        assert_eq!(events, CodexJsonEvents::default());
    }

    #[test]
    fn formats_codex_config_string_values_as_toml() {
        assert_eq!(
            codex_config_string("model_reasoning_effort", "high"),
            "model_reasoning_effort=\"high\""
        );
    }

    #[tokio::test]
    async fn closed_stdout_without_completion_still_checks_exit_and_uses_json_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("fake-codex");
        write_script(
            &bin,
            r#"#!/bin/sh
cat >/dev/null
echo '{"type":"item.completed","item":{"type":"agent_message","text":"json final"}}'
exec 1>&-
sleep 0.05
case "$*" in
    *invalid-model*) echo "invalid model" >&2; exit 1 ;;
esac
"#,
        );
        let run = |model| CodexCli::new(bin.display().to_string(), model, "low");
        let workspace = Workspace::for_test(temp.path());
        let result = run("test-model")
            .run(&workspace.for_agent("test"), "test")
            .await
            .unwrap();
        assert_eq!(result.response, "json final");
        let err = run("invalid-model")
            .run(&workspace.for_agent("test"), "test")
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid model"), "{err}");
    }

    #[tokio::test]
    async fn run_finishes_when_child_leaves_stdout_open_after_exit() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("fake-codex");
        write_script(
            &bin,
            r#"#!/bin/sh
output_path=""
previous=""
for argument in "$@"; do
  if [ "$previous" = "--output-last-message" ]; then
    output_path="$argument"
  fi
  previous="$argument"
done

cat >/dev/null
printf '%s\n' '{"type":"thread.started","thread_id":"session-1"}'
printf '%s\n' '{"type":"item.completed","item":{"type":"agent_message","text":"json final"}}'
printf '%s\n' 'file final' > "$output_path"
(sleep 60) &
exit 0
"#,
        );

        let codex = CodexCli::new(bin.display().to_string(), "test-model", "low");

        let run = timeout(
            RUN_DEADLINE,
            codex.run(&Workspace::for_test(temp.path()).for_agent("test"), "test"),
        )
        .await
        .expect("Codex run should not wait for inherited stdout forever")
        .unwrap();

        assert_eq!(run.response, "file final");
        assert_eq!(run.session_id.as_deref(), Some("session-1"));
    }

    #[tokio::test]
    async fn run_finishes_after_task_completion_when_wrapper_keeps_running() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("fake-codex");
        write_script(
            &bin,
            r#"#!/bin/sh
output_path=""
previous=""
for argument in "$@"; do
  if [ "$previous" = "--output-last-message" ]; then
    output_path="$argument"
  fi
  previous="$argument"
done

cat >/dev/null
python3 -c 'import sys; output_path = sys.argv[1]; print("{\"type\":\"thread.started\",\"thread_id\":\"session-1\"}"); print("{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"json final\"}}"); print("{\"type\":\"turn.completed\"}"); sys.stdout.flush(); open(output_path, "w").write("file final\n")' "$output_path"
sleep 60
"#,
        );

        let codex = CodexCli::new(bin.display().to_string(), "test-model", "low")
            .with_exit_after_completion_timeout(Duration::from_millis(100));

        let run = timeout(
            RUN_DEADLINE,
            codex.run(&Workspace::for_test(temp.path()).for_agent("test"), "test"),
        )
        .await
        .expect("Codex run should not wait forever after task completion")
        .unwrap();

        assert_eq!(run.response, "file final");
        assert_eq!(run.session_id.as_deref(), Some("session-1"));
    }

    #[tokio::test]
    async fn run_waits_for_normal_exit_after_task_completion() {
        let temp = tempfile::tempdir().unwrap();
        let bin = temp.path().join("fake-codex");
        write_script(
            &bin,
            r#"#!/bin/sh
output_path=""
previous=""
for argument in "$@"; do
  if [ "$previous" = "--output-last-message" ]; then
    output_path="$argument"
  fi
  previous="$argument"
done

cat >/dev/null
python3 -c 'import sys, time; output_path = sys.argv[1]; print("{\"type\":\"thread.started\",\"thread_id\":\"session-1\"}"); print("{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"json final\"}}"); print("{\"type\":\"turn.completed\"}"); sys.stdout.flush(); time.sleep(0.2); open(output_path, "w").write("file final after graceful exit\n")' "$output_path"
"#,
        );

        let codex = CodexCli::new(bin.display().to_string(), "test-model", "low")
            .with_exit_after_completion_timeout(Duration::from_secs(2));

        let run = timeout(
            RUN_DEADLINE,
            codex.run(&Workspace::for_test(temp.path()).for_agent("test"), "test"),
        )
        .await
        .expect("Codex run should wait for ordinary graceful exit after completion")
        .unwrap();

        assert_eq!(run.response, "file final after graceful exit");
        assert_eq!(run.session_id.as_deref(), Some("session-1"));
    }
}
