use crate::{
    agent::{Agent, AgentKind, AgentLabel, AgentRun},
    workspace::Workspace,
};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serde::Deserialize;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

/// Runs the Antigravity CLI (`agy`) headless without permission checks,
/// matching Codex's full-access sandbox.
#[derive(Clone, Debug)]
pub struct AntigravityCli {
    bin: String,
    label: AgentLabel,
}

impl AntigravityCli {
    pub fn new(
        bin: impl Into<String>,
        model: impl Into<String>,
        effort: impl Into<String>,
    ) -> Self {
        Self {
            bin: bin.into(),
            label: AgentLabel {
                kind: AgentKind::Antigravity,
                model: model.into(),
                effort: effort.into(),
            },
        }
    }
}

#[async_trait]
impl Agent for AntigravityCli {
    fn label(&self) -> &AgentLabel {
        &self.label
    }

    /// Sends the prompt as one stream-json message on stdin, which keeps it
    /// out of the process list, then closes stdin so `agy` exits after the
    /// turn.
    async fn run(&self, workspace: &Workspace, prompt: &str) -> Result<AgentRun> {
        let mut child = workspace
            .command(&self.bin)
            .arg("--input-format")
            .arg("stream-json")
            .arg("--output-format")
            .arg("stream-json")
            .arg("--dangerously-skip-permissions")
            .arg("--model")
            .arg(&self.label.model)
            .arg("--effort")
            .arg(&self.label.effort)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("failed to start {}", self.bin))?;

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("failed to open Antigravity stdin"))?;
        stdin
            .write_all(&user_message(prompt))
            .await
            .context("failed to write Antigravity prompt")?;
        drop(stdin);

        let output = child
            .wait_with_output()
            .await
            .context("Antigravity failed to run")?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        let result = final_result(&output.stdout)
            .ok_or_else(|| anyhow!("Antigravity printed no result: {}", stderr.trim()))?;
        if !output.status.success() || result.status != SUCCESS {
            let reason = result.error.as_deref().unwrap_or(stderr.trim());
            return Err(anyhow!(
                "Antigravity exited with {} and status {}: {reason}",
                output.status,
                result.status
            ));
        }
        let response = result.response.trim();
        if response.is_empty() {
            return Err(anyhow!("Antigravity produced an empty response"));
        }

        Ok(AgentRun {
            response: response.to_string(),
            session_id: Some(result.conversation_id).filter(|id| !id.is_empty()),
        })
    }
}

fn user_message(prompt: &str) -> Vec<u8> {
    let message = serde_json::json!({"event": "user", "message": {"content": prompt}});
    format!("{message}\n").into_bytes()
}

/// The `result` event that ends the turn in `agy`'s stream-json output.
fn final_result(stdout: &[u8]) -> Option<AntigravityResult> {
    stdout
        .split(|byte| *byte == b'\n')
        .rev()
        .find_map(|line| match serde_json::from_slice(line) {
            Ok(StreamEvent::Result { result }) => Some(result),
            _ => None,
        })
}

const SUCCESS: &str = "SUCCESS";

#[derive(Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum StreamEvent {
    Result {
        result: AntigravityResult,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct AntigravityResult {
    status: String,
    #[serde(default)]
    response: String,
    error: Option<String>,
    #[serde(default)]
    conversation_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::write_script;
    use std::{fs, path::Path};

    fn fake_agy(dir: &Path, script: &str) -> String {
        let bin = dir.join("fake-agy");
        write_script(&bin, script);
        bin.display().to_string()
    }

    #[tokio::test]
    async fn run_sends_the_prompt_on_stdin_and_reads_the_result_event() {
        let temp = tempfile::tempdir().unwrap();
        let bin = fake_agy(
            temp.path(),
            r#"#!/bin/sh
printf '%s\n' "$*" > args
cat > stdin
echo '{"event":"init","conversation_id":"conversation-1","init":{"cwd":"."}}'
echo 'not json'
echo '{"event":"step_update","step_update":{"text_delta":"rev"}}'
echo '{"event":"result","result":{"conversation_id":"conversation-1","status":"SUCCESS","response":"  review  ","num_turns":2}}'
"#,
        );

        let workspace = Workspace::create_in(temp.path()).unwrap();

        let run = AntigravityCli::new(bin, "gemini-4-neon-high", "high")
            .run(&workspace, "please review\n\"carefully\"")
            .await
            .unwrap();

        assert_eq!(
            run,
            AgentRun {
                response: "review".to_string(),
                session_id: Some("conversation-1".to_string()),
            }
        );
        assert_eq!(
            fs::read_to_string(workspace.checkout().join("args")).unwrap(),
            "--input-format stream-json --output-format stream-json \
             --dangerously-skip-permissions --model gemini-4-neon-high --effort high\n"
        );
        assert_eq!(
            fs::read_to_string(workspace.checkout().join("stdin")).unwrap(),
            "{\"event\":\"user\",\"message\":{\"content\":\"please review\\n\\\"carefully\\\"\"}}\n"
        );
    }

    #[tokio::test]
    async fn run_fails_with_the_error_antigravity_reports() {
        let temp = tempfile::tempdir().unwrap();
        let bin = fake_agy(
            temp.path(),
            r#"#!/bin/sh
cat >/dev/null
echo '{"event":"result","result":{"conversation_id":"","status":"ERROR","response":"","error":"invalid model selection"}}'
exit 1
"#,
        );

        let err = AntigravityCli::new(bin, "neon", "high")
            .run(&Workspace::create_in(temp.path()).unwrap(), "p")
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .ends_with("status ERROR: invalid model selection"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn run_fails_when_the_turn_does_not_succeed_despite_a_zero_exit() {
        let temp = tempfile::tempdir().unwrap();
        let bin = fake_agy(
            temp.path(),
            r#"#!/bin/sh
cat >/dev/null
echo 'turn canceled' >&2
echo '{"event":"result","result":{"conversation_id":"conversation-1","status":"CANCELED","response":"partial"}}'
"#,
        );

        let err = AntigravityCli::new(bin, "gemini-4-neon-high", "high")
            .run(&Workspace::create_in(temp.path()).unwrap(), "p")
            .await
            .unwrap_err();

        assert!(
            err.to_string().ends_with("status CANCELED: turn canceled"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn run_fails_with_stderr_when_no_result_event_arrives() {
        let temp = tempfile::tempdir().unwrap();
        let bin = fake_agy(
            temp.path(),
            r#"#!/bin/sh
cat >/dev/null
echo 'authentication required' >&2
exit 1
"#,
        );

        let err = AntigravityCli::new(bin, "gemini-4-neon-high", "high")
            .run(&Workspace::create_in(temp.path()).unwrap(), "p")
            .await
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Antigravity printed no result: authentication required"
        );
    }
}
