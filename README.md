<!--
Agents: keep this file under 35 lines. It says what Maid is, how to start it and
where to look next. It has been cut back many times, so don't grow it again.
Put new detail where it belongs instead:
  config options      -> config.example.toml
  deployment, systemd -> deploy/README.md
  how and why it works -> comments beside the code
-->
![Maid banner](assets/maid-banner-v2.jpg)

Maid is a GitHub bot that reviews pull requests and answers mentions with local
coding agents (Antigravity, Claude Code and Codex), posting every agent's reply in one comment.

## Setup

Needs Linux with Rust, `git`, `just`, `nvim`, `gh` logged in as the bot account,
and the agent CLIs (`agy`, `claude`, `codex`) logged in for non-interactive use.
Agents run in Bubblewrap (`bwrap` with `--overlay`), which needs user namespaces
and a disk-backed `/var/tmp`.

```sh
just init    # creates ~/.maid/config.toml
just config  # edit it; config.example.toml documents every option
just start   # then: just status, just logs, just stop
```

The sandbox clears away files agents leave behind. It does not hide secrets:
agents can read host files and use the network, so use an account you trust them with.

To load config from GitHub or run pinned releases under systemd, see [deploy](deploy/README.md).
