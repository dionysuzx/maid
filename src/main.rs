mod config_sync;
use anyhow::Result;
use maid::{
    agent::{Agent, AgentKind, AgentPanel},
    antigravity::AntigravityCli,
    claude::ClaudeCli,
    codex::CodexCli,
    config::{AgentConfig, Config},
    daemon_lock::DaemonLock,
    github::GitHubRestClient,
    handled_marker::FilePendingHandledMarkerStore,
    maid::{ConcurrentMaid, Maid},
    observed_notification::FileObservedNotificationStore,
    polling_metrics::{PollingMetrics, PollingMetricsEndpoint},
    reviewed_head::FileReviewedHeadStore,
    sandbox::AgentSandbox,
    task_limit::FileTaskStartRecorder,
    worktree::GitWorktrees,
};
use std::{sync::Arc, time::Duration};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .init();

    let mut updates = config_sync::load().await?;
    let mut config = updates.borrow_and_update().clone();
    AgentSandbox::remove_abandoned_runs().await?;
    check_sandboxes(&config).await?;
    let _daemon_lock = DaemonLock::acquire(config.daemon_pid_path.clone())?;
    let worktrees = GitWorktrees::new(config.git_dir.clone(), config.github_token.clone());
    let _git_dir_owner = worktrees.take_ownership().await?;
    let polling_metrics = PollingMetrics::new();
    let metrics_endpoint =
        PollingMetricsEndpoint::bind(config.metrics_bind_address, polling_metrics.clone()).await?;
    let metrics_server = tokio::spawn(metrics_endpoint.serve());
    let mut maid = build(&config, worktrees.clone(), polling_metrics.clone())?;
    let task_limit_per_24h = config
        .task_limit_per_24h
        .map_or_else(|| "none".to_string(), |limit| limit.to_string());
    info!(
        git_dir = %config.git_dir.display(),
        daemon_pid = %config.daemon_pid_path.display(),
        task_start_ledger = %config.task_start_ledger_path.display(),
        pending_handled_marker_ledger = %config.pending_handled_marker_ledger_path.display(),
        observed_notification_ledger = %config.observed_notification_ledger_path.display(),
        reviewed_head_ledger = %config.reviewed_head_ledger_path.display(),
        github_api_requests_per_hour = config.github_api_requests_per_hour.requests_per_hour(),
        github_notification_window_hours = config.github_notification_window.as_hours(),
        task_limit_per_24h = %task_limit_per_24h,
        max_concurrent_requests = config.max_concurrent_requests,
        agents = %config
            .agents
            .iter()
            .map(|agent| agent.kind.as_str())
            .collect::<Vec<_>>()
            .join(","),
        master_accounts = config.master_accounts.len(),
        auto_review_accounts = config.auto_review_accounts.len(),
        auto_review_public_accounts = config.auto_review_public_accounts.len(),
        auto_review_repos = config.auto_review_repos.len(),
        auto_review_requested_reviewers = config.auto_review_requested_reviewers.len(),
        review_cadence = ?config.review_cadence,
        metrics_bind_address = %config.metrics_bind_address,
        "maid started"
    );

    let managed = notify_ready()?;
    let poller_metrics = polling_metrics.clone();
    let stopping = std::cell::Cell::new(false);
    let poller = async {
        while !stopping.get() {
            if updates.has_changed().unwrap_or(false) {
                let next = updates.borrow_and_update().clone();
                match replacement(next, &config, &worktrees, &poller_metrics) {
                    Ok(Some((next, worker))) => {
                        info!("waiting for active reviews before applying config");
                        maid.drain().await;
                        if updates.has_changed().unwrap_or(false) {
                            continue;
                        }
                        maid = worker;
                        config = next;
                        info!(
                            max_concurrent_requests = config.max_concurrent_requests,
                            "applied GitHub config"
                        );
                    }
                    Ok(None) => {}
                    Err(err) => error!(error = ?err, "keeping current config"),
                }
            }
            match maid.run_once().await {
                Ok(report) => {
                    poller_metrics.record_success();
                    info!(
                        seen = report.seen,
                        skipped = report.skipped,
                        started = report.started,
                        responded = report.responded,
                        failed = report.failed,
                        in_flight = report.in_flight,
                        "poll complete"
                    )
                }
                Err(err) => error!(error = ?err, "poll failed"),
            }
        }
        maid.drain().await;
    };

    tokio::pin!(poller);
    tokio::select! {
        () = shutdown_signal() => {
            if managed {
                // Finish admitting work before draining its reservations.
                info!("waiting for the current poll and reviews before shutdown");
                stopping.set(true);
                poller.await;
            }
        }
        () = &mut poller => {}
    }
    metrics_server.abort();
    let _ = metrics_server.await;

    Ok(())
}

// A managed upgrade commits only once the new daemon owns its resources.
fn notify_ready() -> Result<bool> {
    let Some(path) = std::env::var_os("NOTIFY_SOCKET") else {
        return Ok(false);
    };
    std::os::unix::net::UnixDatagram::unbound()?.send_to(b"READY=1", path)?;
    Ok(true)
}

type Worker = ConcurrentMaid<GitHubRestClient, GitWorktrees>;

async fn check_sandboxes(config: &Config) -> Result<()> {
    for agent in &config.agents {
        AgentSandbox::for_agent(agent.kind)?.check().await?;
    }
    Ok(())
}

fn replacement(
    next: Config,
    active: &Config,
    worktrees: &GitWorktrees,
    metrics: &PollingMetrics,
) -> Result<Option<(Config, Worker)>> {
    if &next == active {
        return Ok(None);
    }
    anyhow::ensure!(
        next.git_dir == active.git_dir
            && next.metrics_bind_address == active.metrics_bind_address
            && next.bot_login == active.bot_login
            && next.github_token == active.github_token,
        "changing git_dir, metrics_bind_address or bot credentials requires a restart"
    );
    let worker = build(&next, worktrees.clone(), metrics.clone())?;
    Ok(Some((next, worker)))
}

fn build(
    config: &Config,
    worktrees: GitWorktrees,
    polling_metrics: PollingMetrics,
) -> Result<Worker> {
    let maid = Maid::new(
        GitHubRestClient::with_options(
            config.github_token.clone(),
            config.github_api_ip,
            config.github_api_requests_per_hour,
            config.github_notification_window,
        ),
        worktrees,
        AgentPanel::new(config.agents.iter().map(agent).collect())?,
        config.prompts.clone(),
        config.bot_login.clone(),
        config.master_accounts.clone(),
    )
    .with_auto_review_accounts(config.auto_review_accounts.clone())
    .with_auto_review_repos(config.auto_review_repos.clone())
    .with_public_auto_review_accounts(config.auto_review_public_accounts.clone())
    .with_auto_review_requested_reviewers(config.auto_review_requested_reviewers.clone())
    .with_review_request_window_hours(config.github_notification_window.as_hours())
    .with_review_cadence(config.review_cadence)
    .with_task_start_recorder(FileTaskStartRecorder::new(
        config.task_limit_per_24h,
        config.task_start_ledger_path.clone(),
    ))
    .with_pending_handled_marker_store(FilePendingHandledMarkerStore::new(
        config.pending_handled_marker_ledger_path.clone(),
    ))
    .with_observed_notification_store(FileObservedNotificationStore::new(
        config.observed_notification_ledger_path.clone(),
    ))
    .with_reviewed_head_store(FileReviewedHeadStore::new(
        config.reviewed_head_ledger_path.clone(),
    ))
    .with_polling_metrics(polling_metrics.clone())
    .into_concurrent(config.max_concurrent_requests);

    Ok(maid)
}

fn agent(config: &AgentConfig) -> Arc<dyn Agent> {
    match config.kind {
        AgentKind::Antigravity => Arc::new(AntigravityCli::new(
            config.bin.clone(),
            config.model.clone(),
            config.effort.clone(),
        )),
        AgentKind::Codex => Arc::new(CodexCli::new(
            config.bin.clone(),
            config.model.clone(),
            config.effort.clone(),
        )),
        AgentKind::Claude => Arc::new(ClaudeCli::new(
            config.bin.clone(),
            config.model.clone(),
            config.effort.clone(),
        )),
    }
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("failed to listen for ctrl-c");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("failed to listen for terminate signal")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }

    tokio::time::sleep(Duration::from_millis(50)).await;
}
