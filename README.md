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
