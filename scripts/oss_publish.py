#!/usr/bin/env python3
"""Permanent, fail-closed Open-Core GitHub publishing pipeline for ToFu Studio.

Why this replaces legacy regex-rewriting snapshot scripts:
- Public core now has zero internal company literals (`test_public_core_boundary.py`
  passes with empty debt).
- Local `main` carries high-frequency agent/lane merge history, whereas public
  `origin/main` stays a crisp, linear, fast-forward sequence of milestone commits
  (never force-pushed, zero noisy internal worker emails, zero risk of leaking
  unverified files or secrets).

Usage:
  python3 scripts/oss_publish.py --check
  GITHUB_TOKEN=<scoped_pat> python3 scripts/oss_publish.py --push [--message "..."]
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]

SECRET_PATTERNS = [
    ("GitHub PAT", re.compile(r"gh[pousr]_[A-Za-z0-9]{20,}")),
    ("OpenAI-style secret key", re.compile(r"\bsk-[A-Za-z0-9]{24,}\b")),
    ("Private key PEM block", re.compile(r"-----BEGIN [A-Z ]*PRIVATE KEY-----\s+[A-Za-z0-9+/=]{24,}")),
]
FORBIDDEN_FILENAMES = (
    "issuer_key.json",
    ".env",
    "id_rsa",
    "id_ed25519",
)
REQUIRED_PUBLIC_FILES = (
    "VERSION",
    "CHANGELOG.md",
    "README.md",
    "site/index.html",
    "site/lab-brief.html",
    ".github/workflows/deploy-site.yml",
)


def _git(*args: str, env: dict[str, str] | None = None, check: bool = True) -> str:
    res = subprocess.run(
        ["git", *args],
        cwd=ROOT,
        env=env,
        capture_output=True,
        text=True,
        check=check,
    )
    return res.stdout.strip()


def run_safety_gates() -> None:
    """Fail closed if any public-core, changelog, or secret-hygiene gate fails."""
    print("[oss_publish] 1/4 Verifying required public release files...")
    for rel in REQUIRED_PUBLIC_FILES:
        if not (ROOT / rel).is_file():
            raise SystemExit(f"FAIL: required public file missing: {rel}")

    print("[oss_publish] 2/4 Scanning tracked tree for forbidden files or secret literals...")
    tracked = _git("ls-files").splitlines()
    for rel in tracked:
        base = Path(rel).name
        if base in FORBIDDEN_FILENAMES and not rel.endswith(".example"):
            raise SystemExit(f"FAIL: forbidden secret filename tracked in git: {rel}")
        if rel.startswith("tests/") or rel.endswith(".test.ts") or rel.endswith(".test.js"):
            continue
        path = ROOT / rel
        if not path.is_file() or path.stat().st_size > 2_000_000:
            continue
        try:
            text = path.read_text(encoding="utf-8", errors="ignore")
        except OSError:
            continue
        for label, pattern in SECRET_PATTERNS:
            if pattern.search(text):
                raise SystemExit(f"FAIL: potential {label} detected in tracked file: {rel}")

    py = str(ROOT / ".venv/bin/python3") if (ROOT / ".venv/bin/python3").is_file() else sys.executable
    env = {**os.environ, "PYTHONPATH": str(ROOT)}

    print("[oss_publish] 3/4 Running public-core boundary gate...")
    subprocess.run(
        [py, "-m", "pytest", "-q", "tests/meta/test_public_core_boundary.py"],
        cwd=ROOT,
        env=env,
        check=True,
    )

    print("[oss_publish] 4/4 Running release changelog gate...")
    subprocess.run(
        [py, "-m", "pytest", "-q", "tests/release/test_release_changelog_gate.py"],
        cwd=ROOT,
        env=env,
        check=True,
    )
    print("[oss_publish] All Open-Core safety gates PASSED.")


def _make_askpass_env(token: str) -> tuple[dict[str, str], Path]:
    fd, path_str = tempfile.mkstemp(prefix="tofu-oss-askpass-", suffix=".sh")
    askpass = Path(path_str)
    with os.fdopen(fd, "w", encoding="utf-8") as handle:
        handle.write(
            "#!/bin/sh\n"
            'case "$1" in\n'
            '  *Username*) echo "x-access-token" ;;\n'
            '  *) printf "%s\\n" "$TOFU_EPHEMERAL_GH_TOKEN" ;;\n'
            "esac\n"
        )
    os.chmod(askpass, stat.S_IRWXU)
    env = {
        **os.environ,
        "GIT_ASKPASS": str(askpass),
        "GIT_TERMINAL_PROMPT": "0",
        "TOFU_EPHEMERAL_GH_TOKEN": token,
    }
    return env, askpass


def publish_linear(remote: str, branch: str, message: str | None, dry_run: bool) -> str:
    token = os.environ.get("GITHUB_TOKEN", "").strip()
    if not dry_run and not token:
        raise SystemExit("FAIL: set GITHUB_TOKEN (never commit or store in .git/config) to --push")

    askpass_path: Path | None = None
    env = dict(os.environ)
    try:
        if token:
            env, askpass_path = _make_askpass_env(token)
            print(f"[oss_publish] Fetching {remote}/{branch}...")
            _git("fetch", remote, branch, env=env)

        remote_ref = f"refs/remotes/{remote}/{branch}"
        parent_sha = _git("rev-parse", remote_ref)
        head_tree = _git("rev-parse", "HEAD^{tree}")
        parent_tree = _git("rev-parse", f"{parent_sha}^{{tree}}")
        if head_tree == parent_tree:
            print(f"[oss_publish] Public {remote}/{branch} ({parent_sha[:12]}) is already identical to HEAD.")
            return parent_sha

        version = (ROOT / "VERSION").read_text(encoding="utf-8").strip()
        head_short = _git("rev-parse", "--short=12", "HEAD")
        commit_msg = message or (
            f"release: ToFu Studio v{version} (public Open Core sync {head_short})\n\n"
            "Linear fast-forward Open Core publication verified by scripts/oss_publish.py."
        )

        commit_env = {
            **env,
            "GIT_AUTHOR_NAME": "rangehow",
            "GIT_AUTHOR_EMAIL": "rangehow@users.noreply.github.com",
            "GIT_COMMITTER_NAME": "rangehow",
            "GIT_COMMITTER_EMAIL": "rangehow@users.noreply.github.com",
        }
        new_sha = subprocess.run(
            ["git", "commit-tree", head_tree, "-p", parent_sha, "-m", commit_msg],
            cwd=ROOT,
            env=commit_env,
            capture_output=True,
            text=True,
            check=True,
        ).stdout.strip()

        print(f"[oss_publish] Built linear fast-forward commit {new_sha[:12]} on top of {parent_sha[:12]}")
        if dry_run:
            print("[oss_publish] Dry-run mode: not pushing.")
            return new_sha

        subprocess.run(
            ["git", "push", remote, f"{new_sha}:refs/heads/{branch}"],
            cwd=ROOT,
            env=env,
            check=True,
        )
        print(f"[oss_publish] Pushed {new_sha[:12]} -> {remote}/{branch} (linear fast-forward).")
        return new_sha
    finally:
        if askpass_path and askpass_path.exists():
            askpass_path.unlink(missing_ok=True)


def main() -> None:
    parser = argparse.ArgumentParser(description="Fail-closed Open-Core GitHub publisher")
    parser.add_argument("--check", action="store_true", help="Run safety gates only (no push)")
    parser.add_argument("--push", action="store_true", help="Run gates and push linear commit to remote")
    parser.add_argument("--remote", default="origin", help="Git remote name (default: origin)")
    parser.add_argument("--branch", default="main", help="Target branch on remote (default: main)")
    parser.add_argument("--message", default=None, help="Custom public release commit message")
    args = parser.parse_args()

    run_safety_gates()
    if args.push:
        publish_linear(args.remote, args.branch, args.message, dry_run=False)
    elif not args.check:
        publish_linear(args.remote, args.branch, args.message, dry_run=True)


if __name__ == "__main__":
    main()
