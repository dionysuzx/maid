![Maid banner](assets/maid-banner-v2.jpg)

Maid is a GitHub bot that reviews pull requests and answers mentions with local
coding agents (Antigravity, Claude Code and Codex), posting every agent's reply in one comment.

## Setup

Run Maid on Linux with Rust, `git`, `just`, `nvim`, `gh` logged in as the bot
account, and the agent CLIs (`agy`, `claude`, `codex`) logged in for
non-interactive use.

Maid and its tests require Bubblewrap (`bwrap`) with `--tmp-overlay` support,
user namespaces and unprivileged OverlayFS mounts. Tested with Bubblewrap
0.11.1. Maid checks the mounts at startup and stops if they fail.

```sh
just init    # creates ~/.maid/config.toml
just config  # edit it; config.example.toml documents every option
just start   # then: just status, just logs, just stop
```

## Deploy configuration from GitHub

In a trusted repository, commit your TOML as `declarative-infra/config.toml`.
Start with [config.example.toml](config.example.toml) or copy your existing
`~/.maid/config.toml`. Keep credentials out of Git. Anyone who can push to the
selected branch can run commands on the host through agent settings.

Set the source once in the Maid checkout's ignored `.env` for `just`, or export
the same variables when launching the binary directly.

```sh
MAID_CONFIG_REPO=owner/private-infra
MAID_CONFIG_REF=main
MAID_CONFIG_USER=reader
```

Only the repository is required. The branch defaults to `main`. For a trusted
test branch, set its name as the ref. The reader defaults to the active
GitHub CLI account. Maid still uses `gh auth token` for the configured bot.
Restart once after changing the source. Without these variables Maid reads
the local TOML at startup.

Maid fetches the file on startup and every minute via the GitHub Contents API.
Startup requires a readable, valid file. During operation a failed fetch or
invalid change leaves the running configuration in place. Maid applies changes
between polls after active reviews finish. Check `just logs` for
`applied GitHub config`. Revert the config commit to roll back.

Changes to the bot identity or credentials, Git directory, or metrics listener
require a restart. A push containing any of these changes is held in full.

## What survives a review

Each agent runs in its own Bubblewrap process and mount namespaces. Even tools
that ignore `TMPDIR` get private `/tmp`, `/var/tmp` and `/dev/shm`. The XDG cache
lives in `/tmp/cache`. Writes to the home directory and bare Git repository
use disposable overlays. These mounts use memory and swap while the run is
active. Allow for all parallel agents when sizing concurrency.

- When the agent exits or Maid dies, the kernel stops remaining helpers and
  releases the mounts. Existing files in the host's temporary directories
  are left alone.
- Maid keeps the checkout and Codex result under `git_dir/runs` until it reads
  the answer. It removes leftover runs on startup and reuses `git_dir/repos`.
- The active CLI's existing state directory stays writable for logins and
  session history. These are `~/.gemini`, `~/.claude` and `~/.codex` respectively
  for Antigravity, Claude and Codex. Use dedicated absolute directories for
  `CLAUDE_CONFIG_DIR` or `CODEX_HOME` if overriding the defaults.

Use a trusted account for Maid. Agents can still read host files, inherit
environment variables, use the network and access host sockets. Bubblewrap
here controls where files accumulate. It does not protect secrets from agents.
