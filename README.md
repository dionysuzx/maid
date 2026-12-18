![Maid banner](assets/maid-banner-v2.jpg)

Maid is a GitHub bot that reviews pull requests and answers mentions with local
coding agents (Antigravity, Claude Code and Codex), posting every agent's reply in one comment.

## Setup

Run Maid on Linux with Rust, `git`, `just`, `nvim`, `gh` logged in as the bot
account, and the agent CLIs (`agy`, `claude`, `codex`) logged in for
non-interactive use.

Maid and its tests require Bubblewrap (`bwrap`) with `--overlay` support,
user namespaces and unprivileged OverlayFS mounts. Use a disk-backed
`/var/tmp` that supports OverlayFS upper directories. Tested with Bubblewrap
0.11.1 and ext4. Maid checks storage and mounts before polling.

Cleanup uses GNU `rm`, GNU `find` and `chmod` from `/usr/bin`. The depth
regression test also uses `prlimit` from util-linux.

```sh
just init    # creates ~/.maid/config.toml
just config  # edit it; config.example.toml documents every option
just start   # then: just status, just logs, just stop
```

## How quickly Maid picks up work

Maid checks each repository in `auto_review_repos` directly with the bot's
existing GitHub credentials. No GitHub App, repository changes, webhook
receiver or admin access is needed. Maid checks open PRs, issue and PR
conversation comments, and inline review comments. The comment's last update
must fall within `github_notification_window_hours`, including on startup.

For both repository polling and notifications, Maid checks the comment
author and latest editor against `master_accounts`. It uses the bot's GitHub
GraphQL access to verify the exact text and check for a prior 👍 reaction
in one read. Maid skips edits from unknown or untrusted editors. If GitHub
cannot verify the comment or its text changed during discovery, Maid waits
for a later poll before acting.

Each endpoint targets a three-second interval for the first minute after
startup or repository activity, then five seconds while idle. Maid reuses
GitHub's ETags and keeps the last page in memory so it can retry work when
a review slot opens. Each listing covers the first 50 entries. Maid keeps
checking notifications across repositories at GitHub's requested interval
and searches for public PRs by configured author once a minute.

All requests, including unchanged checks, share `github_api_requests_per_hour`.
The default is 3600 (one request per second). Existing explicit settings
still apply. At 1200, three requests take at least nine seconds of budget.
A repository needs three checks per pass, or four with requested reviewers
and `continuous_review = false`. The startup log shows `minimum_pass_seconds`
for all configured repositories together. More repositories, API backoffs, and busy
workers can increase latency. Once Maid finds eligible work, it prioritizes
the checks and 👀 reaction over further discovery. The reaction indicates
that a review slot is available and Maid is starting work.

## Watch agents in Rex

To open one background tab per agent for both reviews and mentions, run the
local Rex server as Maid's user and put `rex` on the daemon's `PATH`. Enable
the following section in the active Maid config. Omitting it keeps direct
execution and requires no Rex installation.

```toml
[rex]
enabled = true
session = "maid"
cleanup_delay_seconds = 43_200
failure_cleanup_delay_seconds = 86_400
```

Maid checks the local user socket at `$XDG_RUNTIME_DIR/rex/server.sock`
before polling. It opens the session on the first run and reuses it even
after the last tab closes. Give the session a unique label. An unreachable
server or duplicate label fails the check. If a tab cannot open during a
review, that agent fails without retrying outside Rex.

Each tab, such as `owner/repo#42 · codex`, runs a Maid worker that launches
the usual headless CLI inside Bubblewrap. The tab shows elapsed time and the
final answer or error. The worker reports progress to Rex through its
[Program Status Protocol](https://www.superlogical.com/rex/docs/build/program-status).
Closing a tab during the review cancels just that agent. Other agents can
still contribute to the GitHub comment. If the daemon disconnects during
the review, the worker stops the agent.

After a successful Claude or Codex run, the worker sends the result over
a private Unix socket and automatically resumes that conversation in the
same tab. This requires `/usr/bin/setsid` from util-linux. Follow-ups use
Claude's manual permission mode or Codex's workspace-write sandbox with
on-request approvals. The CLI may ask you to trust a new checkout or sign
in. Maid posts only the original answer and releases the review slot
without waiting for the interactive session.

An untouched tab expires after 12 hours by default. **Your first keystroke
keeps the tab until you exit the CLI or close the tab.** The interactive
session reuses the checkout, Git index and disk-backed overlays in a new
Bubblewrap process. Export changes before exiting. The checkout and private
Git refs are temporary, even if you commit. Budget disk space and memory for
each open CLI.

Failures stay visible for 24 hours by default. Antigravity, runs without a
resumable session ID and failed launches keep a result tab with no running
agent. Set either delay to zero for immediate closure. A zero success delay
also disables interactive resume.

When Rex reports that the session is full, Maid closes the tab for the
oldest successful run and retries once. If no successful tab qualifies,
Maid closes the oldest failed tab instead. Maid skips in-progress reviews,
tabs you've taken over, manually opened tabs and windows with multiple
panes. If no tab qualifies, the new agent fails and the others continue.

Anyone with input access to the Rex session can use the agent account. The
worker uses Maid's `PATH`, `HOME`, `CODEX_HOME` and `CLAUDE_CONFIG_DIR`.
Other environment variables come from the Rex server.

Run `cargo test --locked --test rex -- --ignored` to exercise the integration
with an isolated Rex server, Bubblewrap and fixture agent commands.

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

Each agent runs in its own Bubblewrap process and mount namespaces. Maid
allocates a private directory under `/var/tmp/maid-scratch-<uid>` for each
run. It backs the agent's `/tmp`, `/var/tmp`, XDG cache and writes to the home
and bare Git overlays. OverlayFS requires this storage to live outside the
directories it overlays, including the home directory. Only `/dev/shm`
remains memory-backed among the agent's temporary directories.

- When the last agent process for a run exits, Maid deletes its scratch
  directory. After a crash, the next startup removes abandoned
  directories. File locks protect active runs from other Maid processes.
  Allow enough free disk space for all simultaneous runs. Maid sets no quota.
- Maid keeps the checkout and Codex result under `git_dir/runs` until it reads
  the answer or the resumed CLI exits, whichever comes last. It preserves
  active Rex checkouts across daemon restarts and reuses `git_dir/repos`.
- The active CLI's existing state directory stays writable for logins and
  session history. These are `~/.gemini`, `~/.claude` and `~/.codex` respectively
  for Antigravity, Claude and Codex. Use dedicated absolute directories for
  `CLAUDE_CONFIG_DIR` or `CODEX_HOME` if overriding the defaults.

Use a trusted account for Maid. Agents can still read host files, inherit
environment variables, use the network and access host sockets. Bubblewrap
here controls where files accumulate. It does not protect secrets from agents.

## Pin the Linux daemon

Each push to `main` builds one Linux x86-64 release tagged `build-<full commit>`.
Pull requests run the build without publishing. Select a release by copying its
`release` asset into the trusted config repo. This file pins both the source
commit and the SHA-256 of the exact executable. Protect writes to this branch
like access to the host.

```sh
# In the private config checkout, set TAG to the selected build-… tag.
gh release download "$TAG" --repo dionysuzx/maid --pattern release \
  --output declarative-infra/release --clobber
git add declarative-infra/release
git commit -m "Deploy $TAG"
git push
```

The systemd user timer checks the pin once a minute. It verifies the binary
before switching, gives the current poll and reviews up to 30 minutes to finish,
and waits for startup checks
including the sandbox and metrics listener. If startup fails, the updater
switches back to the previous binary and retries the pin on the next tick.
Revert the pin commit to roll back. Older binaries stay in `~/.maid/releases`.
Only builds with systemd readiness support can be pinned.

Config and executable updates are independent. For a new TOML field, deploy
the compatible build first. Remove the field before rolling back to an older
build. Both versions need access to valid config at startup.

### One-time installation

Requires Python 3.11+, a systemd user manager, a recent GitHub CLI, and the
default `~/.maid` layout. Commit the first pin before installing. From the Maid
checkout, create `~/.maid/deployment.env` with the `MAID_CONFIG_*` settings above
and a literal `PATH` containing the agent CLIs, gh and system binaries.
Keep credentials in gh. Check that the old daemon is idle before stopping it.

```sh
install -Dm755 deploy/update.py ~/.maid/update.py
install -Dm644 -t ~/.config/systemd/user deploy/maid*.service deploy/maid-update.timer
systemctl --user daemon-reload
just stop
systemctl --user start maid-update.service
systemctl --user enable maid.service
systemctl --user enable --now maid-update.timer
```

Enable lingering for unattended startup. Use `just status`, `just logs` and
`just update` to inspect the service or check the pin immediately. Stop the
timer as well as the service during maintenance. To return to source builds,
disable both units with `systemctl --user disable --now maid-update.timer maid.service`.
