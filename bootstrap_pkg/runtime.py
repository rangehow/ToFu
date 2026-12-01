"""Shared runtime shim: .env loader + compiled Rust ``tofu`` binary discovery.

Wave 7A retired the Python EventBus, SSE status server, and LLM diagnosis client
into ``packages/tofu-cli`` (``tofu bootstrap`` / ``tofu status-page``).
"""
from __future__ import annotations

from collections.abc import Mapping
import os
from pathlib import Path
import shutil
import subprocess

from tofu_dotenv import load_dotenv_file

from .env_reexec import BASE_DIR

BUILD_HINT = 'cargo build --release -p tofu-cli --bin tofu'


def resolve_tofu_binary(
    base_dir: Path | str = BASE_DIR,
    environ: Mapping[str, str] | None = None,
) -> str:
    """Resolve the compiled Rust ``tofu`` executable or fail closed."""
    root = Path(base_dir)
    env = os.environ if environ is None else environ
    manager_override = str(env.get('TOFU_MANAGER_BINARY') or '').strip()
    if manager_override and manager_override != 'python':
        sibling = Path(manager_override).with_name('tofu')
        if sibling.is_file() and os.access(sibling, os.X_OK):
            return str(sibling)
    for candidate in (
        root / 'target' / 'release' / 'tofu',
        root / 'target' / 'debug' / 'tofu',
        root / 'packages' / 'tofu-cli' / 'target' / 'release' / 'tofu',
        root / 'packages' / 'tofu-cli' / 'target' / 'debug' / 'tofu',
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    from_path = shutil.which('tofu', path=env.get('PATH'))
    if from_path and os.path.isfile(from_path) and os.access(from_path, os.X_OK):
        return from_path
    raise RuntimeError(
        f'Unified Rust CLI binary `tofu` not found. Build it with `{BUILD_HINT}`.'
    )


def run_tofu(
    args: list[str],
    *,
    base_dir: Path | str = BASE_DIR,
    input_text: str | None = None,
    env: Mapping[str, str] | None = None,
    timeout: float | None = None,
) -> subprocess.CompletedProcess[str]:
    binary = resolve_tofu_binary(base_dir, environ=env)
    return subprocess.run(
        [binary, *args],
        input=input_text,
        env=None if env is None else dict(env),
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def _load_dotenv() -> None:
    """Load .env file via the canonical parser."""
    load_dotenv_file(os.path.join(BASE_DIR, '.env'))
