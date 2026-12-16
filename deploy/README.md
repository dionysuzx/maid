# Deploying Maid

Maid can follow its config, and optionally its executable, from a trusted GitHub
repository. Anyone who can push to that branch can run commands on the host, so
protect it like the host itself, and keep credentials out of it.

## Config from GitHub

Commit your config as `declarative-infra/config.toml`, then point Maid at the
repository in the checkout's ignored `.env`:

```sh
MAID_CONFIG_REPO=owner/private-infra
MAID_CONFIG_REF=main
MAID_CONFIG_USER=reader
```

Only the repository is required. The branch defaults to `main`, and the `gh`
account that reads it defaults to the active one.

Restart once. Maid then checks every minute and applies changes after active
reviews finish, logging `applied GitHub config`. If a fetch fails or a change is
invalid, the running config stays in place, but Maid can't start without a valid
one. Revert the commit to roll back.

Changing `bot_login`, its credentials, `git_dir` or `metrics_bind_address` needs
a restart. Until then, Maid holds back everything else in that push too.

## Pinned releases

Each push to `main` publishes a Linux x86-64 build tagged `build-<full commit>`.
To deploy one, commit its `release` asset, which pins the commit and SHA-256:

```sh
# In the config repository, with TAG set to the chosen build-… tag.
gh release download "$TAG" --repo dionysuzx/maid --pattern release \
  --output declarative-infra/release --clobber
git add declarative-infra/release
git commit -m "Deploy $TAG"
git push
```

A systemd timer checks the pin every minute, verifies the binary, and gives
active reviews up to 30 minutes to finish before switching. If the new build
fails to start, it restores the previous one and retries on the next check.
Revert the commit to roll back.

When a build adds a config field, deploy the build before the field, and remove
the field before rolling the build back.

### Install once

Needs Python 3.11+, a systemd user manager, a recent `gh`, and the default
`~/.maid` directory.

1. Commit the first pin.
2. Create `~/.maid/deployment.env` with the `MAID_CONFIG_*` settings above and a
   literal `PATH` that covers the agent CLIs, `gh` and system binaries.
3. Once the running daemon is idle, run this from the Maid checkout:

```sh
install -Dm755 deploy/update.py ~/.maid/update.py
install -Dm644 -t ~/.config/systemd/user deploy/maid*.service deploy/maid-update.timer
systemctl --user daemon-reload
just stop
systemctl --user start maid-update.service
systemctl --user enable maid.service
systemctl --user enable --now maid-update.timer
```

Enable lingering so Maid starts without a login. `just status` and `just logs`
now follow the service, and `just update` checks the pin immediately.

For maintenance, stop `maid-update.timer` as well as `maid.service`. To go back
to source builds, run
`systemctl --user disable --now maid-update.timer maid.service`.
