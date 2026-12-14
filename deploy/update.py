#!/usr/bin/env python3
"""Reconcile one verified release. systemd serializes runs of this oneshot."""
import hashlib
import os
from pathlib import Path
import re
import subprocess
import tempfile


def desired_pin():
    repo = os.environ["MAID_CONFIG_REPO"]
    branch = os.environ.get("MAID_CONFIG_REF", "main")
    env = os.environ.copy()
    if user := env.get("MAID_CONFIG_USER"):
        env["GH_TOKEN"] = subprocess.check_output(
            ["gh", "auth", "token", "--hostname", "github.com", "--user", user],
            text=True, timeout=90,
        ).strip()
    return subprocess.check_output(
        ["gh", "api", "--hostname", "github.com", "-X", "GET",
         f"repos/{repo}/contents/declarative-infra/release",
         "-H", "Accept: application/vnd.github.raw+json", "-f", f"ref=refs/heads/{branch}"],
        text=True, timeout=30, env=env,
    )


def download(commit, target):
    subprocess.run(
        ["gh", "release", "download", f"build-{commit}", "--repo", "dionysuzx/maid",
         "--pattern", "maid-linux-x86_64", "--output", target],
        check=True, timeout=180,
    )


def restart():
    subprocess.run(["systemctl", "--user", "restart", "maid.service"], check=True)


def select(link, binary):
    with tempfile.TemporaryDirectory(dir=link.parent) as stage:
        replacement = Path(stage) / "link"
        replacement.symlink_to(binary)
        replacement.replace(link)


def recover(home, activate):
    # An interruption can leave current pointing at an unconfirmed binary.
    # Restore before contacting GitHub, even if the pin is now unavailable.
    confirmed = home / "confirmed"
    current = home / "current"
    pending = home / "pending"
    if not pending.exists():
        return
    if confirmed.is_symlink():
        select(current, confirmed.readlink())
        activate()
    pending.unlink()


def reconcile(home, pin, fetch, activate):
    match = re.fullmatch(r"([0-9a-f]{40}) ([0-9a-f]{64})\n?", pin)
    if not match:
        raise ValueError("expected a full commit and SHA-256 digest")
    commit, digest = match.groups()
    current = home / "current"
    confirmed = home / "confirmed"
    previous = confirmed.readlink() if confirmed.is_symlink() else None
    releases = home / "releases"
    releases.mkdir(exist_ok=True)
    binary = releases / f"{commit}-{digest}"
    if previous == binary and binary.is_file():
        return
    with tempfile.TemporaryDirectory(dir=home) as stage:
        candidate = Path(stage) / "maid"
        if not binary.is_file():
            fetch(commit, candidate)
        with (binary if binary.is_file() else candidate).open("rb") as stream:
            if hashlib.file_digest(stream, "sha256").hexdigest() != digest:
                raise ValueError("release checksum mismatch")
        if candidate.exists():
            candidate.chmod(0o755)
            candidate.replace(binary)

        pending = home / "pending"
        pending.touch()
        select(current, binary)
        try:
            activate()
            select(confirmed, binary)
        except Exception:
            if previous is None:
                current.unlink()
                pending.unlink()
            else:
                recover(home, activate)
            raise
        pending.unlink()
        print(f"Running Maid {commit}", flush=True)


def update(home, read_pin, fetch, activate):
    try:
        recover(home, activate)
    except subprocess.CalledProcessError as err:
        # A newer build may be the only one compatible with the current config.
        print(f"Recovery failed ({err}), checking for a replacement", flush=True)
    reconcile(home, read_pin(), fetch, activate)


if __name__ == "__main__":
    update(Path.home() / ".maid", desired_pin, download, restart)
