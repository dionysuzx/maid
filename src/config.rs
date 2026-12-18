use crate::{
    agent::AgentKind,
    auto_review::ReviewCadence,
    domain::{PromptTemplates, RepoSlug, RequestedReviewer},
    github::{
        DEFAULT_GITHUB_API_REQUESTS_PER_HOUR, DEFAULT_GITHUB_NOTIFICATION_WINDOW_HOURS,
        GitHubApiRequestRate, GitHubNotificationWindow,
    },
};
use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::{
    env,
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    pub github_token: String,
    pub bot_login: String,
    pub master_accounts: Vec<String>,
    pub auto_review_accounts: Vec<String>,
    pub auto_review_public_accounts: Vec<String>,
    pub auto_review_repos: Vec<RepoSlug>,
    pub auto_review_requested_reviewers: Vec<RequestedReviewer>,
    pub review_cadence: ReviewCadence,
    pub git_dir: PathBuf,
    pub daemon_pid_path: PathBuf,
    pub task_start_ledger_path: PathBuf,
    pub pending_handled_marker_ledger_path: PathBuf,
    pub observed_notification_ledger_path: PathBuf,
    pub reviewed_head_ledger_path: PathBuf,
    pub task_limit_per_24h: Option<usize>,
    pub max_concurrent_requests: usize,
    pub github_api_requests_per_hour: GitHubApiRequestRate,
    pub github_notification_window: GitHubNotificationWindow,
    pub agents: Vec<AgentConfig>,
    pub rex: Option<RexConfig>,
    pub prompts: PromptTemplates,
    pub github_api_ip: Option<IpAddr>,
    pub metrics_bind_address: SocketAddr,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RexConfig {
    pub trusted_repositories: Vec<RepoSlug>,
    pub session: String,
    pub cleanup_delay_seconds: u32,
    pub failure_cleanup_delay_seconds: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RexFile {
    #[serde(default)]
    trust_auto_review_repos: bool,
    enabled: bool,
    session: Option<String>,
    cleanup_delay_seconds: Option<u32>,
    failure_cleanup_delay_seconds: Option<u32>,
}

impl RexFile {
    fn resolve(self, auto_review_repos: &[RepoSlug]) -> Result<Option<RexConfig>> {
        let session = self.session.unwrap_or_else(|| "maid".to_owned());
        let session = session.trim();
        if session.is_empty() || session.starts_with('-') || session.chars().any(char::is_control) {
            bail!(
                "rex.session must be a nonempty label without control characters or a leading '-'"
            );
        }
        Ok(self.enabled.then(|| RexConfig {
            trusted_repositories: if self.trust_auto_review_repos {
                auto_review_repos.to_vec()
            } else {
                Vec::new()
            },
            session: session.to_owned(),
            cleanup_delay_seconds: self.cleanup_delay_seconds.unwrap_or(12 * 60 * 60),
            failure_cleanup_delay_seconds: self
                .failure_cleanup_delay_seconds
                .unwrap_or(24 * 60 * 60),
        }))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AgentConfig {
    pub kind: AgentKind,
    pub bin: String,
    pub model: String,
    pub effort: String,
}

impl Config {
    pub fn from_env() -> Result<Self> {
        let maid_home = maid_home()?;
        let config_path = maid_home.join("config.toml");
        let file = ConfigFile::read(&config_path)?;
        Self::resolve(file, maid_home, &config_path, gh_token_for)
    }

    pub fn from_toml(input: &str) -> Result<Self> {
        Self::resolve(
            toml::from_str(input)?,
            maid_home()?,
            Path::new("declarative-infra/config.toml"),
            gh_token_for,
        )
    }

    fn resolve(
        file: ConfigFile,
        maid_home: PathBuf,
        config_path: &Path,
        token_for: impl FnOnce(&str) -> Result<String>,
    ) -> Result<Self> {
        let bot_login = non_empty(file.bot_login).with_context(|| {
            format!(
                "bot_login is required; run `just init` and fill out {}",
                config_path.display()
            )
        })?;
        let master_accounts = required_logins(file.master_accounts, "master_accounts")
            .with_context(|| format!("master_accounts is required in {}", config_path.display()))?;
        let auto_review_accounts =
            optional_logins(file.auto_review_accounts, "auto_review_accounts")?
                .unwrap_or_else(|| master_accounts.clone());
        require_subset(
            &auto_review_accounts,
            &master_accounts,
            "auto_review_accounts",
        )?;
        let auto_review_public_accounts = optional_logins(
            file.auto_review_public_accounts,
            "auto_review_public_accounts",
        )?
        .unwrap_or_default();
        require_subset(
            &auto_review_public_accounts,
            &master_accounts,
            "auto_review_public_accounts",
        )?;
        let auto_review_repos = optional_repos(file.auto_review_repos, "auto_review_repos")?;
        let auto_review_requested_reviewers = optional_reviewers(
            file.auto_review_requested_reviewers,
            "auto_review_requested_reviewers",
        )?;
        let review_cadence =
            ReviewCadence::from_continuous_review(file.continuous_review.unwrap_or(false));
        let git_dir = non_empty(file.git_dir)
            .map(|path| expand_home(&path))
            .transpose()?
            .map(absolute_path)
            .transpose()?
            .unwrap_or_else(|| maid_home.join("git"));
        let task_limit_per_24h = file.task_limit_per_24h;
        let max_concurrent_requests = file.max_concurrent_requests.unwrap_or(1);
        if !(1..=tokio::sync::Semaphore::MAX_PERMITS.min(u32::MAX as usize))
            .contains(&max_concurrent_requests)
        {
            bail!("max_concurrent_requests must be at least 1 and fit the work queue");
        }
        let github_api_requests_per_hour = GitHubApiRequestRate::per_hour(
            file.github_api_requests_per_hour
                .unwrap_or(DEFAULT_GITHUB_API_REQUESTS_PER_HOUR),
        )?;
        let github_notification_window = GitHubNotificationWindow::hours(
            file.github_notification_window_hours
                .unwrap_or(DEFAULT_GITHUB_NOTIFICATION_WINDOW_HOURS),
        )?;
        let agents = required_agents(file.agents)
            .with_context(|| format!("agents is required in {}", config_path.display()))?;
        let prompts = required_prompts(file.prompts)
            .with_context(|| format!("prompts is required in {}", config_path.display()))?;
        let github_api_ip = non_empty(file.github_api_ip)
            .map(|value| value.parse::<IpAddr>())
            .transpose()
            .context("github_api_ip must be an IPv4 or IPv6 address")?;
        let rex = file
            .rex
            .map(|rex| rex.resolve(&auto_review_repos))
            .transpose()?
            .flatten();
        let github_token = token_for(&bot_login)?;
        let metrics_bind_address = file
            .metrics_bind_address
            .as_deref()
            .unwrap_or("127.0.0.1:9464")
            .parse()
            .context("metrics_bind_address must be an IP address and port")?;

        Ok(Self {
            github_token,
            bot_login,
            master_accounts,
            auto_review_accounts,
            auto_review_public_accounts,
            auto_review_repos,
            auto_review_requested_reviewers,
            review_cadence,
            git_dir,
            daemon_pid_path: maid_home.join("maid.pid"),
            task_start_ledger_path: maid_home.join("task-starts.json"),
            pending_handled_marker_ledger_path: maid_home.join("pending-handled-markers.json"),
            observed_notification_ledger_path: maid_home.join("observed-notifications.json"),
            reviewed_head_ledger_path: maid_home.join("reviewed-heads.json"),
            task_limit_per_24h,
            max_concurrent_requests,
            github_api_requests_per_hour,
            github_notification_window,
            agents,
            rex,
            prompts,
            github_api_ip,
            metrics_bind_address,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
    bot_login: Option<String>,
    master_accounts: Option<Vec<String>>,
    auto_review_accounts: Option<Vec<String>>,
    auto_review_public_accounts: Option<Vec<String>>,
    auto_review_repos: Option<Vec<String>>,
    auto_review_requested_reviewers: Option<Vec<String>>,
    continuous_review: Option<bool>,
    git_dir: Option<String>,
    task_limit_per_24h: Option<usize>,
    max_concurrent_requests: Option<usize>,
    github_api_requests_per_hour: Option<u32>,
    github_notification_window_hours: Option<u32>,
    agents: Option<Vec<AgentFile>>,
    rex: Option<RexFile>,
    prompts: Option<PromptsFile>,
    github_api_ip: Option<String>,
    metrics_bind_address: Option<String>,
}

#[derive(Debug, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct AgentFile {
    kind: AgentKind,
    bin: Option<String>,
    model: Option<String>,
    effort: Option<String>,
}

#[derive(Debug, Default, Deserialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
struct PromptsFile {
    mention: Option<String>,
    pull_request_opened: Option<String>,
}

impl ConfigFile {
    fn read(path: &Path) -> Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(config) => toml::from_str(&config)
                .with_context(|| format!("failed to parse {}", path.display())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
        }
    }
}

fn maid_home() -> Result<PathBuf> {
    if let Ok(value) = env::var("MAID_HOME")
        && !value.trim().is_empty()
    {
        return absolute_path(expand_home(&value)?);
    }

    absolute_path(
        dirs::home_dir()
            .ok_or_else(|| anyhow!("could not determine the home directory"))?
            .join(".maid"),
    )
}

fn non_empty(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn required_string(value: Option<String>, key: &str) -> Result<String> {
    non_empty(value).ok_or_else(|| anyhow!("{key} must not be empty"))
}

fn required_logins(value: Option<Vec<String>>, key: &str) -> Result<Vec<String>> {
    let Some(raw_logins) = value else {
        bail!("{key} must list at least one GitHub login");
    };

    let logins = normalize_logins(raw_logins, key)?;
    if logins.is_empty() {
        bail!("{key} must list at least one GitHub login");
    }

    Ok(logins)
}

fn optional_logins(value: Option<Vec<String>>, key: &str) -> Result<Option<Vec<String>>> {
    value
        .map(|raw_logins| normalize_logins(raw_logins, key))
        .transpose()
}

fn optional_repos(value: Option<Vec<String>>, key: &str) -> Result<Vec<RepoSlug>> {
    let Some(raw_repos) = value else {
        return Ok(Vec::new());
    };

    let mut repos = Vec::new();
    for repo in raw_repos {
        let repo = RepoSlug::parse(&repo).with_context(|| format!("invalid {key} entry"))?;
        if !repos.contains(&repo) {
            repos.push(repo);
        }
    }
    Ok(repos)
}

fn optional_reviewers(value: Option<Vec<String>>, key: &str) -> Result<Vec<RequestedReviewer>> {
    let Some(raw_reviewers) = value else {
        return Ok(Vec::new());
    };

    let mut reviewers = Vec::new();
    for reviewer in raw_reviewers {
        let reviewer =
            RequestedReviewer::parse(&reviewer).with_context(|| format!("invalid {key} entry"))?;
        if !reviewers.contains(&reviewer) {
            reviewers.push(reviewer);
        }
    }
    Ok(reviewers)
}

fn require_subset(logins: &[String], trusted_logins: &[String], key: &str) -> Result<()> {
    for login in logins {
        if !trusted_logins.contains(login) {
            bail!("{key} must be a subset of master_accounts: {login}");
        }
    }
    Ok(())
}

fn required_agents(value: Option<Vec<AgentFile>>) -> Result<Vec<AgentConfig>> {
    let agents = value.unwrap_or_default();
    if agents.is_empty() {
        bail!("agents must list at least one [[agents]] entry");
    }

    agents
        .into_iter()
        .enumerate()
        .map(|(index, agent)| {
            agent_config(agent).with_context(|| format!("invalid agents entry {}", index + 1))
        })
        .collect()
}

fn agent_config(agent: AgentFile) -> Result<AgentConfig> {
    Ok(AgentConfig {
        kind: agent.kind,
        bin: normalize_command(non_empty(agent.bin), agent.kind.default_bin())?,
        model: required_string(agent.model, "model")?,
        effort: required_string(agent.effort, "effort")?,
    })
}

fn required_prompts(value: Option<PromptsFile>) -> Result<PromptTemplates> {
    let Some(prompts) = value else {
        bail!("prompts must include mention and pull_request_opened templates");
    };

    let mention =
        non_empty(prompts.mention).ok_or_else(|| anyhow!("prompts.mention must not be empty"))?;
    let pull_request_opened = non_empty(prompts.pull_request_opened)
        .ok_or_else(|| anyhow!("prompts.pull_request_opened must not be empty"))?;

    Ok(PromptTemplates {
        mention,
        pull_request_opened,
    })
}

fn normalize_logins(raw_logins: Vec<String>, key: &str) -> Result<Vec<String>> {
    let mut logins = Vec::new();
    for login in raw_logins {
        let login = login.trim();
        if login.is_empty() {
            bail!("{key} cannot contain empty GitHub logins");
        }

        let normalized = login.to_ascii_lowercase();
        if !logins.contains(&normalized) {
            logins.push(normalized);
        }
    }

    Ok(logins)
}

fn expand_home(path: &str) -> Result<PathBuf> {
    if path == "~" {
        return dirs::home_dir().ok_or_else(|| anyhow!("could not determine the home directory"));
    }

    if let Some(rest) = path.strip_prefix("~/") {
        return Ok(dirs::home_dir()
            .ok_or_else(|| anyhow!("could not determine the home directory"))?
            .join(rest));
    }

    Ok(PathBuf::from(path))
}

fn absolute_path(path: PathBuf) -> Result<PathBuf> {
    if path.is_absolute() {
        return Ok(path);
    }

    Ok(env::current_dir()
        .context("failed to resolve the current directory")?
        .join(path))
}

fn normalize_command(command: Option<String>, default: &str) -> Result<String> {
    let Some(command) = command else {
        return Ok(default.to_string());
    };

    if !command.contains('/') {
        return Ok(command);
    }

    Ok(absolute_path(expand_home(&command)?)?
        .to_string_lossy()
        .to_string())
}

pub fn gh_token_for(login: &str) -> Result<String> {
    let output = Command::new("gh")
        .args(["auth", "token", "--hostname", "github.com", "--user", login])
        .output()
        .with_context(|| {
            format!("failed to run `gh auth token --user {login}`; install and authenticate gh")
        })?;

    if !output.status.success() {
        bail!(
            "`gh auth token --user {login}` failed: {}; run `gh auth login` for {login} or check `gh auth status --hostname github.com`",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let token = String::from_utf8(output.stdout)
        .context("gh returned a token that was not valid UTF-8")?
        .trim()
        .to_string();
    if token.is_empty() {
        bail!("gh returned an empty token for {login}");
    }

    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn declarative_config_rejects_typos_and_invalid_capacity() {
        let example =
            include_str!("../config.example.toml").replace("max_concurrent_requests = 1", "");
        let parse = |raw: &str| -> Result<Config> {
            Config::resolve(
                toml::from_str(raw)?,
                "/tmp/maid".into(),
                Path::new("config.toml"),
                |_| Ok("token".into()),
            )
        };
        let max = tokio::sync::Semaphore::MAX_PERMITS.min(u32::MAX as usize);
        for limit in [1, max] {
            assert_eq!(
                parse(&format!("max_concurrent_requests = {limit}\n{example}"))
                    .unwrap()
                    .max_concurrent_requests,
                limit
            );
        }
        for limit in [0, max + 1] {
            assert!(parse(&format!("max_concurrent_requests = {limit}\n{example}")).is_err());
        }
        assert!(parse(&format!("max_concurrent_request = 3\n{example}")).is_err());
        assert!(parse(&format!("{example}\nmodle = 'typo'")).is_err());
        assert!(parse(&example.replace("[prompts]", "[prompts]\nmentions = 'typo'")).is_err());
    }

    #[test]
    fn rex_requires_opt_in_and_validates_the_session_and_delays() {
        let parse = |section: &str| -> Result<Option<RexConfig>> {
            let input = format!("[rex]\n{section}");
            let file: ConfigFile = toml::from_str(&input)?;
            file.rex.unwrap().resolve(&[RepoSlug::parse("Org/Repo")?])
        };
        assert_eq!(parse("enabled = false").unwrap(), None);
        let defaults = parse("enabled = true").unwrap().unwrap();
        assert_eq!(defaults.session, "maid");
        assert!(defaults.trusted_repositories.is_empty());
        let listed = parse("enabled = true\ntrust_auto_review_repos = true")
            .unwrap()
            .unwrap();
        assert_eq!(
            listed.trusted_repositories,
            [RepoSlug::parse("org/repo").unwrap()]
        );
        assert_eq!(defaults.cleanup_delay_seconds, 43_200);
        assert_eq!(defaults.failure_cleanup_delay_seconds, 86_400);

        let custom = parse("enabled = true\nsession = ' reviews '\ncleanup_delay_seconds = 0\nfailure_cleanup_delay_seconds = 1").unwrap().unwrap();
        assert_eq!(custom.session, "reviews");
        assert_eq!(custom.cleanup_delay_seconds, 0);
        assert_eq!(custom.failure_cleanup_delay_seconds, 1);
        for invalid in [
            "trust_auto_review_repos = 'true'",
            "trust_auto_review_repos = ['org/repo']",
            "session = ' '",
            "session = '-x'",
            r#"session = "a\nb""#,
            "cleanup_delay_seconds = -1",
            "failure_cleanup_delay_seconds = -1",
            "cleanup_delay_seconds = 4294967296",
            "cleanup_delay_second = 1",
        ] {
            assert!(
                parse(&format!("enabled = true\n{invalid}")).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn rex_trust_tracks_the_explicit_auto_review_repository_list() {
        let example = include_str!("../config.example.toml")
            .replace("enabled = false", "enabled = true")
            .replace(
                "trust_auto_review_repos = false",
                "trust_auto_review_repos = true",
            );
        for repos in ["[]", "['Org/Repo', 'org/repo', 'Another/Project']"] {
            let raw = example.replace(
                r#"auto_review_repos = ["your-name/maid"]"#,
                &format!("auto_review_repos = {repos}"),
            );
            let config = Config::resolve(
                toml::from_str(&raw).unwrap(),
                "/tmp/maid".into(),
                Path::new("config.toml"),
                |_| Ok("token".into()),
            )
            .unwrap();
            assert_eq!(
                config.rex.unwrap().trusted_repositories,
                config.auto_review_repos
            );
            assert_eq!(
                config.auto_review_repos.len(),
                if repos == "[]" { 0 } else { 2 }
            );
        }
    }

    #[test]
    fn reads_config_file_values() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(
            file,
            r#"
bot_login = "maid-bot"
master_accounts = ["dionysuzx"]
auto_review_accounts = ["dionysuzx"]
auto_review_public_accounts = ["dionysuzx"]
auto_review_repos = ["dionysuzx/maid"]
auto_review_requested_reviewers = ["Some-Org/eng-infra", "maid-bot"]
continuous_review = true
git_dir = "~/.maid/git"
task_limit_per_24h = 5
max_concurrent_requests = 3
github_api_requests_per_hour = 1200
github_notification_window_hours = 96
metrics_bind_address = "127.0.0.1:9999"
github_api_ip = "127.0.0.1"

[[agents]]
kind = "codex"
bin = "codex-test"
model = "gpt-test"
effort = "high"

[[agents]]
kind = "claude"
model = "claude-test"
effort = "max"

[[agents]]
kind = "antigravity"
model = "gemini-4-neon"
effort = "high"

[prompts]
mention = "mention {{{{cleaned_text}}}}"
pull_request_opened = "review {{{{pr_url}}}}"
"#
        )
        .unwrap();

        let config = ConfigFile::read(file.path()).unwrap();

        assert_eq!(config.bot_login.as_deref(), Some("maid-bot"));
        assert_eq!(config.master_accounts, Some(vec!["dionysuzx".to_string()]));
        assert_eq!(
            config.auto_review_accounts,
            Some(vec!["dionysuzx".to_string()])
        );
        assert_eq!(
            config.auto_review_public_accounts,
            Some(vec!["dionysuzx".to_string()])
        );
        assert_eq!(
            config.auto_review_repos,
            Some(vec!["dionysuzx/maid".to_string()])
        );
        assert_eq!(
            config.auto_review_requested_reviewers,
            Some(vec![
                "Some-Org/eng-infra".to_string(),
                "maid-bot".to_string()
            ])
        );
        assert_eq!(config.continuous_review, Some(true));
        assert_eq!(config.git_dir.as_deref(), Some("~/.maid/git"));
        assert_eq!(config.task_limit_per_24h, Some(5));
        assert_eq!(config.max_concurrent_requests, Some(3));
        assert_eq!(config.github_api_requests_per_hour, Some(1200));
        assert_eq!(config.github_notification_window_hours, Some(96));
        assert_eq!(
            config.metrics_bind_address.as_deref(),
            Some("127.0.0.1:9999")
        );
        assert_eq!(
            required_agents(config.agents).unwrap(),
            vec![
                AgentConfig {
                    kind: AgentKind::Codex,
                    bin: "codex-test".to_string(),
                    model: "gpt-test".to_string(),
                    effort: "high".to_string(),
                },
                AgentConfig {
                    kind: AgentKind::Claude,
                    bin: "claude".to_string(),
                    model: "claude-test".to_string(),
                    effort: "max".to_string(),
                },
                AgentConfig {
                    kind: AgentKind::Antigravity,
                    bin: "agy".to_string(),
                    model: "gemini-4-neon".to_string(),
                    effort: "high".to_string(),
                },
            ]
        );
        let prompts = config.prompts.unwrap();
        assert_eq!(prompts.mention.as_deref(), Some("mention {{cleaned_text}}"));
        assert_eq!(
            prompts.pull_request_opened.as_deref(),
            Some("review {{pr_url}}")
        );
        assert_eq!(config.github_api_ip.as_deref(), Some("127.0.0.1"));
    }

    #[test]
    fn example_config_lists_valid_agents_and_prompts() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("config.example.toml");
        let config = ConfigFile::read(&path).unwrap();

        let kinds: Vec<_> = required_agents(config.agents)
            .unwrap()
            .into_iter()
            .map(|agent| agent.kind)
            .collect();
        assert_eq!(
            kinds,
            vec![AgentKind::Antigravity, AgentKind::Claude, AgentKind::Codex]
        );
        assert!(required_prompts(config.prompts).is_ok());
    }

    #[test]
    fn missing_config_file_is_empty_config() {
        let config = ConfigFile::read(Path::new("/tmp/maid-missing-config-for-test.toml")).unwrap();

        assert_eq!(config.bot_login, None);
        assert_eq!(config.master_accounts, None);
        assert_eq!(config.auto_review_accounts, None);
        assert_eq!(config.auto_review_public_accounts, None);
        assert_eq!(config.auto_review_repos, None);
        assert_eq!(config.auto_review_requested_reviewers, None);
        assert_eq!(config.git_dir, None);
        assert_eq!(config.task_limit_per_24h, None);
        assert_eq!(config.github_api_requests_per_hour, None);
        assert_eq!(config.github_notification_window_hours, None);
        assert_eq!(config.metrics_bind_address, None);
        assert_eq!(config.agents, None);
        assert_eq!(config.prompts, None);
    }

    #[test]
    fn requires_complete_agent_entries() {
        let agent = || AgentFile {
            kind: AgentKind::Claude,
            bin: None,
            model: Some("opus".to_string()),
            effort: Some("high".to_string()),
        };

        assert!(required_agents(None).is_err());
        assert!(required_agents(Some(Vec::new())).is_err());
        assert!(required_agents(Some(vec![agent()])).is_ok());
        for broken in [
            AgentFile {
                model: None,
                ..agent()
            },
            AgentFile {
                effort: Some(" ".to_string()),
                ..agent()
            },
        ] {
            assert!(required_agents(Some(vec![agent(), broken])).is_err());
        }
    }

    #[test]
    fn requires_prompt_templates() {
        assert!(required_prompts(None).is_err());
        assert!(
            required_prompts(Some(PromptsFile {
                mention: Some("mention".to_string()),
                pull_request_opened: None,
            }))
            .is_err()
        );
        assert!(
            required_prompts(Some(PromptsFile {
                mention: Some(" ".to_string()),
                pull_request_opened: Some("review".to_string()),
            }))
            .is_err()
        );
        assert_eq!(
            required_prompts(Some(PromptsFile {
                mention: Some("mention".to_string()),
                pull_request_opened: Some("review".to_string()),
            }))
            .unwrap(),
            PromptTemplates {
                mention: "mention".to_string(),
                pull_request_opened: "review".to_string(),
            }
        );
    }

    #[test]
    fn trims_empty_strings_to_none() {
        assert_eq!(
            non_empty(Some("  maid-bot  ".to_string())).as_deref(),
            Some("maid-bot")
        );
        assert_eq!(non_empty(Some("  ".to_string())), None);
    }

    #[test]
    fn requires_non_empty_strings() {
        assert_eq!(
            required_string(Some("  gpt-test  ".to_string()), "model").unwrap(),
            "gpt-test"
        );
        assert!(required_string(None, "model").is_err());
        assert!(required_string(Some("  ".to_string()), "model").is_err());
    }

    #[test]
    fn validates_required_login_lists() {
        assert_eq!(
            required_logins(
                Some(vec![
                    "  Dionysuzx  ".to_string(),
                    "dionysuzx".to_string(),
                    "mayushii-admin".to_string()
                ]),
                "master_accounts"
            )
            .unwrap(),
            vec!["dionysuzx".to_string(), "mayushii-admin".to_string()]
        );

        assert!(required_logins(None, "master_accounts").is_err());
        assert!(required_logins(Some(Vec::new()), "master_accounts").is_err());
        assert!(required_logins(Some(vec![" ".to_string()]), "master_accounts").is_err());
    }

    #[test]
    fn optional_login_lists_allow_empty_lists() {
        assert_eq!(
            optional_logins(
                Some(vec!["  Dionysuzx  ".to_string(), "dionysuzx".to_string()]),
                "auto_review_accounts"
            )
            .unwrap(),
            Some(vec!["dionysuzx".to_string()])
        );
        assert_eq!(
            optional_logins(Some(Vec::new()), "auto_review_accounts").unwrap(),
            Some(Vec::new())
        );
        assert!(optional_logins(Some(vec![" ".to_string()]), "auto_review_accounts").is_err());
        assert_eq!(optional_logins(None, "auto_review_accounts").unwrap(), None);
    }

    #[test]
    fn optional_repositories_parse_to_slugs() {
        assert_eq!(
            optional_repos(
                Some(vec![
                    "  Dionysuzx/Maid  ".to_string(),
                    "dionysuzx/maid".to_string()
                ]),
                "auto_review_repos"
            )
            .unwrap(),
            vec![RepoSlug {
                owner: "dionysuzx".to_string(),
                repo: "maid".to_string(),
            }]
        );
        assert_eq!(
            optional_repos(Some(Vec::new()), "auto_review_repos").unwrap(),
            Vec::<RepoSlug>::new()
        );
        assert!(optional_repos(Some(vec!["dionysuzx".to_string()]), "auto_review_repos").is_err());
        assert_eq!(
            optional_repos(None, "auto_review_repos").unwrap(),
            Vec::<RepoSlug>::new()
        );
    }

    #[test]
    fn optional_reviewers_parse_to_teams_and_accounts() {
        let key = "auto_review_requested_reviewers";
        assert_eq!(
            optional_reviewers(
                Some(vec![
                    "  Some-Org/Eng-Infra  ".to_string(),
                    "some-org/eng-infra".to_string(),
                    "Maid-Bot".to_string(),
                    "maid-bot".to_string()
                ]),
                key
            )
            .unwrap(),
            vec![
                RequestedReviewer::parse("some-org/eng-infra").unwrap(),
                RequestedReviewer::parse("maid-bot").unwrap()
            ]
        );
        assert_eq!(
            optional_reviewers(Some(Vec::new()), key).unwrap(),
            Vec::<RequestedReviewer>::new()
        );
        assert!(optional_reviewers(Some(vec!["some-org/".to_string()]), key).is_err());
        assert!(optional_reviewers(Some(vec![" ".to_string()]), key).is_err());
        assert_eq!(
            optional_reviewers(None, key).unwrap(),
            Vec::<RequestedReviewer>::new()
        );
    }

    #[test]
    fn auto_review_accounts_must_be_trusted() {
        let masters = vec!["dionysuzx".to_string()];

        assert!(
            require_subset(
                &["dionysuzx".to_string()],
                &masters,
                "auto_review_public_accounts"
            )
            .is_ok()
        );
        assert_eq!(
            require_subset(
                &["untrusted".to_string()],
                &masters,
                "auto_review_public_accounts"
            )
            .unwrap_err()
            .to_string(),
            "auto_review_public_accounts must be a subset of master_accounts: untrusted"
        );
    }

    #[test]
    fn expands_home_paths() {
        let home = dirs::home_dir().unwrap();

        assert_eq!(expand_home("~").unwrap(), home);
        assert_eq!(expand_home("~/git").unwrap(), home.join("git"));
        assert_eq!(
            expand_home("/tmp/maid").unwrap(),
            PathBuf::from("/tmp/maid")
        );
    }

    #[test]
    fn absolutizes_relative_paths() {
        let current_dir = env::current_dir().unwrap();

        assert_eq!(
            absolute_path(PathBuf::from("relative/git")).unwrap(),
            current_dir.join("relative/git")
        );
        assert_eq!(
            absolute_path(PathBuf::from("/tmp/maid")).unwrap(),
            PathBuf::from("/tmp/maid")
        );
    }

    #[test]
    fn absolutizes_path_like_agent_commands() {
        let current_dir = env::current_dir().unwrap();

        assert_eq!(normalize_command(None, "codex").unwrap(), "codex");
        assert_eq!(
            normalize_command(Some("codex-test".to_string()), "codex").unwrap(),
            "codex-test"
        );
        assert_eq!(
            normalize_command(Some("./bin/codex-test".to_string()), "codex").unwrap(),
            current_dir
                .join("./bin/codex-test")
                .to_string_lossy()
                .to_string()
        );
    }
}
