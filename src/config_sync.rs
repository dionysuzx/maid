use anyhow::{Context, Result, ensure};
use maid::{
    config::{Config, gh_token_for},
    domain::RepoSlug,
};
use std::{env, time::Duration};
use tokio::{process::Command, sync::watch, time};
use tracing::{info, warn};

struct Source {
    repo: RepoSlug,
    reference: String,
    user: Option<String>,
}

impl Source {
    async fn fetch(&self) -> Result<String> {
        let endpoint = format!("repos/{}/contents/declarative-infra/config.toml", self.repo);
        let mut gh = Command::new("gh");
        if let Some(user) = self.user.clone() {
            let token = tokio::task::spawn_blocking(move || gh_token_for(&user)).await??;
            gh.env("GH_TOKEN", token);
        }
        let output = time::timeout(
            Duration::from_secs(30),
            gh.args([
                "api",
                "--hostname",
                "github.com",
                "--method",
                "GET",
                &endpoint,
                "-H",
                "Accept: application/vnd.github.raw+json",
                "-f",
                &format!("ref=refs/heads/{}", self.reference),
            ])
            .kill_on_drop(true)
            .output(),
        )
        .await
        .context("config fetch timed out")??;
        ensure!(
            output.status.success(),
            "config fetch failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(String::from_utf8(output.stdout)?)
    }
}

async fn parse(raw: String) -> Result<Config> {
    tokio::task::spawn_blocking(move || Config::from_toml(&raw)).await?
}

fn setting(key: &str) -> Result<Option<String>> {
    match env::var(key) {
        Ok(value) => {
            ensure!(!value.trim().is_empty(), "empty {key}");
            Ok(Some(value))
        }
        Err(env::VarError::NotPresent) => Ok(None),
        Err(err) => Err(err).context(key.to_owned()),
    }
}

pub async fn load() -> Result<watch::Receiver<Config>> {
    let reference = setting("MAID_CONFIG_REF")?;
    let user = setting("MAID_CONFIG_USER")?;
    let Some(repo) = setting("MAID_CONFIG_REPO")? else {
        ensure!(
            reference.is_none() && user.is_none(),
            "MAID_CONFIG_REF and MAID_CONFIG_USER require MAID_CONFIG_REPO"
        );
        return Ok(watch::channel(Config::from_env()?).1);
    };
    let source = Source {
        user,
        repo: RepoSlug::parse(&repo)?,
        reference: reference.unwrap_or_else(|| "main".into()),
    };
    info!(repo = %source.repo, reference = %source.reference, "watching GitHub config");
    let mut last = source.fetch().await?;
    let (tx, rx) = watch::channel(parse(last.clone()).await?);
    tokio::spawn(async move {
        loop {
            time::sleep(Duration::from_secs(60)).await;
            let result = async {
                let raw = source.fetch().await?;
                if raw != last {
                    let next = parse(raw.clone()).await?;
                    // A transient mount failure must retry the same revision.
                    crate::check_sandboxes(&next).await?;
                    tx.send_replace(next);
                    last = raw;
                }
                anyhow::Ok(())
            }
            .await;
            if let Err(err) = result {
                warn!(error = ?err, "keeping current config");
            }
        }
    });
    Ok(rx)
}
