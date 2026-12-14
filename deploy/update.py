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


def reconcile(home, pin, fetch, activate):
    match = re.fullmatch(r"([0-9a-f]{40}) ([0-9a-f]{64})\n?", pin)
    if not match:
        raise ValueError("expected a full commit and SHA-256 digest")
    commit, digest = match.groups()
    current = home / "current"
    previous = current.readlink() if current.is_symlink() else None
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

        def select(path):
            link = Path(stage) / "link"
            link.symlink_to(path)
            link.replace(current)

        select(binary)
        try:
            activate()
        except Exception:
            if previous is None:
                current.unlink()
            else:
                select(previous)
                activate()
            raise
        print(f"Running Maid {commit}", flush=True)


if __name__ == "__main__":
    reconcile(Path.home() / ".maid", desired_pin(), download, restart)
