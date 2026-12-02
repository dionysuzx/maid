use crate::{
    agent::{Agent, AgentKind, AgentLabel, AgentRun},
    workspace::Workspace,
};
use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use serde::Deserialize;
use std::process::Stdio;

/// Runs the Antigravity CLI (`agy`) in print mode without permission checks,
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

    /// `agy` documents no plain-text stdin prompt, so the prompt is an argument.
    async fn run(&self, workspace: &Workspace, prompt: &str) -> Result<AgentRun> {
        let output = workspace
            .command(&self.bin)
            .arg("--output-format")
            .arg("json")
            .arg("--dangerously-skip-permissions")
            .arg("--model")
            .arg(&self.label.model)
            .arg("--effort")
            .arg(&self.label.effort)
            .arg("--print")
            .arg(prompt)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .with_context(|| format!("failed to run {}", self.bin))?;

        let stderr = String::from_utf8_lossy(&output.stderr);
        let result = serde_json::from_slice::<AntigravityResult>(&output.stdout)
            .with_context(|| format!("Antigravity printed no JSON result: {}", stderr.trim()))?;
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

const SUCCESS: &str = "SUCCESS";

/// The object `agy --output-format json` prints when the run ends.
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
    async fn run_passes_the_prompt_as_an_argument_and_reads_the_json_result() {
        let temp = tempfile::tempdir().unwrap();
        let bin = fake_agy(
            temp.path(),
            r#"#!/bin/sh
printf '%s\n' "$@" > args
printf '%s' '{"conversation_id":"conversation-1","status":"SUCCESS","response":"  review  ","duration_seconds":1.5,"num_turns":2}'
"#,
        );

        let workspace = Workspace::create_in(temp.path()).unwrap();

        let run = AntigravityCli::new(bin, "gemini-4-neon-high", "high")
            .run(&workspace, "please review\n-- carefully")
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
            "--output-format\njson\n--dangerously-skip-permissions\n--model\ngemini-4-neon-high\n\
             --effort\nhigh\n--print\nplease review\n-- carefully\n"
        );
    }

    #[tokio::test]
    async fn run_fails_with_the_error_antigravity_reports() {
        let temp = tempfile::tempdir().unwrap();
        let bin = fake_agy(
            temp.path(),
            r#"#!/bin/sh
printf '%s' '{"conversation_id":"","status":"ERROR","response":"","error":"invalid model selection"}'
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
echo 'turn canceled' >&2
printf '%s' '{"conversation_id":"conversation-1","status":"CANCELED","response":"partial"}'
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
}
