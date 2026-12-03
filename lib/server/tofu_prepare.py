"""Thin client for the Rust ``tofu ctl prepare-frontend`` preflight.

The retired ``serverctl.py`` no longer owns artifact preparation. Python
modules that still run inside the legacy Quart application boundary (update
handling, in-place restart control and boot assembly) call the compiled CLI
here and receive the same ready/refused string contract as before.

This module contains no manager HTTP request, approval gate, build lock or
engine logic; those are Rust-owned by ``packages/tofu-cli``.
"""
from __future__ import annotations

import os
import shutil
import subprocess
from pathlib import Path

BUILD_HINT = 'cargo build --release -p tofu-cli --bin tofu'
# Composed outer budget for the whole artifact preparation chain. The Rust
# command owns the per-stage deadlines; this only prevents a lost child from
# pinning the legacy Python caller forever.
PREPARATION_TIMEOUT_SECONDS = 2100.0


def _project_root(project: str | Path | None) -> Path:
    if project is not None:
        return Path(project).resolve()
    return Path(__file__).resolve().parents[2]


def resolve_tofu_binary(
    base_dir: str | Path | None = None,
    environ: dict[str, str] | None = None,
) -> str:
    """Resolve the compiled Rust ``tofu`` executable or fail closed."""
    root = _project_root(base_dir)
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


def _run_prepare(
    operation: str,
    *,
    project: str | Path | None,
    parts: str,
    uncertified_engine_override: dict | None = None,
) -> str:
    root = _project_root(project)
    try:
        binary = resolve_tofu_binary(root)
    except RuntimeError as exc:
        return str(exc)
    argv = [
        binary, 'ctl', '--project', str(root), 'prepare-frontend',
        '--operation', operation, '--parts', parts,
    ]
    if uncertified_engine_override:
        import json
        argv.extend(['--uncertified-engine-override',
                     json.dumps(uncertified_engine_override, sort_keys=True)])
    child_env = dict(os.environ)
    node_override = os.environ.get('TOFU_NODE')
    if node_override:
        child_env['TOFU_NODE'] = node_override
    try:
        completed = subprocess.run(
            argv, cwd=root, env=child_env, stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
            timeout=PREPARATION_TIMEOUT_SECONDS, check=False,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        return f'frontend preflight could not run: {exc}'
    if completed.returncode == 0:
        return ''
    detail = (completed.stdout or '').strip()
    if 'Frontend preflight failed: ' in detail:
        detail = detail.split('Frontend preflight failed: ', 1)[1]
    return detail[-8000:] or f'frontend preflight failed (exit {completed.returncode})'


def prepare_source_frontend_artifact(
    operation: str, *, capture_output: bool = False,
) -> str:
    del capture_output  # the Rust command relays its own bounded output
    return _run_prepare(operation, project=None, parts='frontend')


def prepare_native_engine_artifact(
    operation: str, *, project: str | Path | None = None,
    uncertified_engine_override: dict | None = None,
) -> str:
    root = _project_root(project)
    try:
        from tofu_dotenv import read_dotenv_values
        before = read_dotenv_values(root / '.env')
    except OSError:
        before = {}
    error = _run_prepare(
        operation, project=root, parts='storage-engine',
        uncertified_engine_override=uncertified_engine_override,
    )
    if error:
        return error
    try:
        from tofu_dotenv import read_dotenv_values
        after = read_dotenv_values(root / '.env')
    except OSError:
        return ''
    for key in ('TOFUDB_EXPECTED_SHA256', 'TOFUDB_BIN'):
        value = after.get(key)
        if not value:
            continue
        if key not in os.environ or os.environ.get(key) == before.get(key):
            os.environ[key] = value
    return ''
