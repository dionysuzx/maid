//! A trust decision belongs to one interactive session. Only the config
//! file is shadowed. Authentication and conversation history stay writable.
use super::AgentSandbox;
use crate::{agent::AgentKind, workspace::AgentWorkspace};
use anyhow::{Context, Result, ensure};
use std::{fs, io::Write, path::Path};
use tokio::process::Command;

impl AgentSandbox {
    pub(super) fn mount_trust(
        &self,
        cmd: &mut Command,
        workspace: &AgentWorkspace,
        kind: AgentKind,
    ) -> Result<()> {
        let checkout = workspace.checkout();
        ensure!(
            checkout.canonicalize()? == checkout,
            "unexpected checkout path"
        );
        let (config, project) = match kind {
            AgentKind::Codex => (self.state.join("config.toml"), checkout.as_path()),
            AgentKind::Claude => {
                let local = self.state.join(".claude.json");
                let config = if local.exists() || std::env::var_os("CLAUDE_CONFIG_DIR").is_some() {
                    local
                } else {
                    self.home.join(".claude.json")
                };
                // Claude keys linked worktree trust by the common Git directory.
                (config, workspace.repo())
            }
            AgentKind::Antigravity => return Ok(()),
        };
        // Never let a bind create a file in the shared CLI state directory.
        ensure!(
            config.symlink_metadata()?.is_file(),
            "expected a regular CLI config file"
        );
        let original = fs::read_to_string(&config)?;
        ensure!(
            project.canonicalize()? == project,
            "unexpected project path"
        );
        let contents = trusted_config(kind, &original, project)?;
        let mut copy = tempfile::NamedTempFile::new_in(&workspace.scratch)?;
        copy.write_all(contents.as_bytes())?;
        // Scratch is private to the worker and reclaimed on exit or restart.
        let (_, path) = copy.keep()?;
        cmd.arg("--ro-bind").arg(path).arg(config);
        Ok(())
    }
}

fn trusted_config(kind: AgentKind, original: &str, project: &Path) -> Result<String> {
    let path = project.to_str().context("non-UTF-8 project path")?;
    // Parser diagnostics may contain secrets from the user's settings.
    match kind {
        AgentKind::Codex => {
            let mut config = original
                .parse::<toml::Table>()
                .ok()
                .context("invalid Codex config")?;
            let projects = config
                .entry("projects")
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .context("invalid Codex projects")?;
            let entry = projects
                .entry(path)
                .or_insert_with(|| toml::Value::Table(toml::Table::new()))
                .as_table_mut()
                .context("invalid Codex project")?;
            if let Some(level) = entry.get("trust_level") {
                ensure!(
                    level.as_str() == Some("trusted"),
                    "explicit Codex trust setting"
                );
            }
            entry.insert("trust_level".into(), "trusted".into());
            Ok(toml::to_string(&config)?)
        }
        AgentKind::Claude => {
            let mut config =
                serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(original)
                    .ok()
                    .context("invalid Claude config")?;
            let projects = config
                .entry("projects")
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
                .context("invalid Claude projects")?;
            let entry = projects
                .entry(path)
                .or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
                .context("invalid Claude project")?;
            entry.insert("hasTrustDialogAccepted".into(), true.into());
            Ok(serde_json::to_string(&config)?)
        }
        AgentKind::Antigravity => anyhow::bail!("no interactive handoff"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_codex_config_preserves_other_projects_and_options() {
        let original = r#"
model = "test"
[projects."/tmp/another"]
trust_level = "untrusted"
[projects."/tmp/test.dir"]
extra = true
"#;
        let config = trusted_config(AgentKind::Codex, original, Path::new("/tmp/test.dir"))
            .unwrap()
            .parse::<toml::Table>()
            .unwrap();
        assert_eq!(config["model"].as_str(), Some("test"));
        let projects = &config["projects"];
        assert_eq!(
            projects["/tmp/another"]["trust_level"].as_str(),
            Some("untrusted")
        );
        assert_eq!(
            projects["/tmp/test.dir"]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_eq!(projects["/tmp/test.dir"]["extra"].as_bool(), Some(true));
        assert!(trusted_config(AgentKind::Codex, original, Path::new("/tmp/another")).is_err());
    }

    #[test]
    fn private_claude_config_preserves_other_projects_and_options() {
        let original = r#"{"theme":"dark","projects":{"/tmp/project.git":{"old":123},"/tmp/other":{"hasTrustDialogAccepted":false}}}"#;
        let copy =
            trusted_config(AgentKind::Claude, original, Path::new("/tmp/project.git")).unwrap();
        let mut expected: serde_json::Value = serde_json::from_str(original).unwrap();
        expected["projects"]["/tmp/project.git"]["hasTrustDialogAccepted"] = true.into();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&copy).unwrap(),
            expected
        );
    }

    #[test]
    fn malformed_config_fails_without_disclosing_settings() {
        for (kind, raw) in [
            (AgentKind::Codex, "projects = 'secret'"),
            (AgentKind::Codex, "token = secret"),
            (AgentKind::Claude, r#"{"projects":{"p":"secret"}}"#),
            (AgentKind::Claude, "secret"),
        ] {
            let err = trusted_config(kind, raw, Path::new("p")).unwrap_err();
            assert!(!format!("{err:#}").contains("secret"));
        }
    }
}
