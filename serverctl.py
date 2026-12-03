#!/usr/bin/env python3
"""Retired Python lifecycle entrypoint — a pure exec shim for ``tofu ctl``.

Every operational command now belongs to ``packages/tofu-cli``:
``start``/``stop``/``restart``/``status``/``doctor``/``logs``/``reload`` to
``tofu ctl`` and the artifact preflight to ``tofu ctl prepare-frontend``.
This file contains no manager client, approval gate, frontend builder or
engine preparation logic: it resolves the compiled ``tofu`` binary, translates
the historical CLI spelling, and ``execv``s it in this same process (no Python
parent survives, no Python child is spawned).

Retained CLI spelling and diagnostics:
    python serverctl.py start|stop|restart|status|doctor|logs|reload ...
    python serverctl.py prepare-frontend --parts all|frontend|storage-engine
    python serverctl.py --version
    python serverctl.py --help

Build the binary with:
    cargo build --release -p tofu-cli --bin tofu
"""
from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path

# The checkout this file belongs to is the project it controls.
PROJECT = os.path.realpath(os.path.dirname(os.path.abspath(__file__)))
BUILD_HINT = 'cargo build --release -p tofu-cli --bin tofu'

_INSTANCE_ACTIONS = frozenset({
    'start', 'stop', 'restart', 'ensure', 'install-recovery', 'prepare-frontend',
})


class ManagerUnavailable(RuntimeError):
    pass


class ManagerServesAnotherProject(RuntimeError):
    """Compatibility import surface for older callers; no manager logic lives here."""

    def __init__(self, projects: list[str]):
        self.projects = list(projects)
        super().__init__(
            f'the lifecycle manager serves {", ".join(self.projects)}, not {PROJECT}. '
            'Nothing was changed. Give this checkout its own manager port '
            '(TOFU_SUPERVISOR_PORT) and server PORT.'
        )


class InheritedInstanceEnvironment(RuntimeError):
    """Compatibility import surface for older callers; no manager logic lives here."""

    def __init__(self, inherited_project: str):
        self.inherited_project = inherited_project
        super().__init__(
            f'this environment belongs to the Tofu instance of {inherited_project} '
            f'(TOFU_PROJECT_PATH), not {PROJECT}. Its port, storage connection, heartbeat and '
            'process role would reach that instance. Nothing was changed. Start this checkout '
            'from a clean environment with its own PORT and TOFU_SUPERVISOR_PORT.'
        )


def refuse_inherited_instance_environment(environment: dict[str, str] | None = None) -> None:
    """Raise when *environment* carries another checkout's ``TOFU_PROJECT_PATH``.

    The Rust CLI repeats this check at its own boundary; this early copy keeps
    the historical ``Refused:`` diagnostic before binary discovery.
    """
    env = os.environ if environment is None else environment
    inherited = (env.get('TOFU_PROJECT_PATH') or '').strip()
    if inherited and os.path.realpath(inherited) != PROJECT:
        raise InheritedInstanceEnvironment(os.path.realpath(inherited))


def resolve_tofu_binary(
    base_dir: str | Path = PROJECT,
    environ: dict[str, str] | None = None,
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


def _version_text() -> str:
    try:
        version = (Path(PROJECT) / 'VERSION').read_text(encoding='utf-8').strip()
    except OSError:
        version = 'unknown'
    return f'Tofu {version or "unknown"}'


def _cli_passthrough_env() -> dict[str, str]:
    """Build subprocess env preserving documented Rust CLI knobs."""
    env = dict(os.environ)
    for key, value in (
        ('TOFU_SUPERVISOR_HOST', os.environ.get('TOFU_SUPERVISOR_HOST')),
        ('TOFU_SUPERVISOR_PORT', os.environ.get('TOFU_SUPERVISOR_PORT')),
        ('TOFU_PUBLIC_HOST', os.environ.get('TOFU_PUBLIC_HOST')),
        ('TOFU_PUBLIC_URL', os.environ.get('TOFU_PUBLIC_URL')),
        ('TOFU_PUBLISHED_PORT', os.environ.get('TOFU_PUBLISHED_PORT')),
        ('TOFU_STARTUP_PROGRESS', os.environ.get('TOFU_STARTUP_PROGRESS')),
    ):
        if value:
            env[key] = value
    return env


def _print_help() -> None:
    print(
        'usage: python serverctl.py <ACTION> [OPTIONS]\n\n'
        'Manage Tofu through the Rust `tofu ctl` lifecycle controller.\n\n'
        'Actions: start stop restart status reload logs health doctor ensure\n'
        '         install-recovery login-url support-bundle prepare-frontend\n\n'
        'This Python file is a retirement shim only; it execs the compiled\n'
        'binary and contains no manager, approval or preparation logic.\n'
        f'Build: {BUILD_HINT}\n'
        'Run `tofu ctl --help` for the full option reference.'
    )


def _build_tofu_ctl_argv(binary: str, raw: list[str]) -> list[str]:
    if not raw or raw[0] in ('-h', '--help'):
        return [binary, 'ctl', '--help']
    action = raw[0]
    rest = raw[1:]
    cmd = [binary, 'ctl', '--project', PROJECT, '--check-inherited-env', action]
    wants_help = any(arg in ('-h', '--help') for arg in rest)
    if not wants_help:
        if action == 'start':
            cmd.append('--ensure')
        elif action in ('stop', 'restart'):
            cmd.extend(['--ensure', '--require-approval'])
    cmd.extend(rest)
    return cmd


def main(argv: list[str] | None = None) -> int:
    raw = list(sys.argv[1:] if argv is None else argv)

    if raw in (['--version'], ['-V']):
        print(_version_text())
        return 0
    if raw and raw[0] in ('-h', '--help'):
        _print_help()
        return 0

    if raw and raw[0] in _INSTANCE_ACTIONS | {'install'}:
        try:
            refuse_inherited_instance_environment()
        except InheritedInstanceEnvironment as exc:
            print(f'Refused: {exc}', file=sys.stderr)
            return 2

    try:
        binary = resolve_tofu_binary(PROJECT)
    except RuntimeError as exc:
        print(str(exc), file=sys.stderr)
        return 1

    cmd = _build_tofu_ctl_argv(binary, raw)
    env = _cli_passthrough_env()
    if argv is None:
        os.execve(binary, cmd, env)
    return int(subprocess.call(cmd, env=env))


if __name__ == '__main__':
    raise SystemExit(main())
