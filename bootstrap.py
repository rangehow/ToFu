#!/usr/bin/env python3
"""Retired Python bootstrap entrypoint — a pure exec shim for ``tofu bootstrap``.

The Rust launcher in ``packages/tofu-cli`` owns dependency diagnosis, bounded
repair, the status page, SIGKILL watchdog and dotenv preflight. This file
contains no launcher, installer, provider or re-exec logic: it resolves the
compiled ``tofu`` binary, preserves the historical CLI diagnostics, and
``execv``s it in this same process (no Python parent survives, no Python child
is spawned).

Usage:
    python bootstrap.py
    python bootstrap.py --version
    python bootstrap.py --help

Build the binary with:
    cargo build --release -p tofu-cli --bin tofu
"""
from __future__ import annotations

import os
import shutil
import sys
from pathlib import Path

BASE_DIR = os.path.realpath(os.path.dirname(os.path.abspath(__file__)))
BUILD_HINT = 'cargo build --release -p tofu-cli --bin tofu'


def resolve_tofu_binary(
    base_dir: str | Path = BASE_DIR,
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
        version = (Path(BASE_DIR) / 'VERSION').read_text(encoding='utf-8').strip()
    except OSError:
        version = 'unknown'
    return f'Tofu {version or "unknown"}'


def _print_help() -> None:
    print(
        'usage: python bootstrap.py\n\n'
        'Start Tofu with automatic dependency diagnosis and bounded repair.\n'
        'Server configuration is read from the environment and project .env.\n'
        'This repair launcher does not accept server command-line options.\n\n'
        'For normal managed startup, prefer: tofu-server serve\n'
        'For lifecycle diagnostics, run:  python serverctl.py doctor\n'
        'For this help, run:              python bootstrap.py --help\n\n'
        'This Python file is a retirement shim only; it execs the compiled\n'
        f'binary `tofu bootstrap`. Build: {BUILD_HINT}'
    )


def main(argv: list[str] | None = None) -> int:
    raw = list(sys.argv[1:] if argv is None else argv)
    if any(argument in ('-h', '--help') for argument in raw):
        _print_help()
        return 0
    if raw in (['--version'], ['-V']):
        print(_version_text())
        return 0
    if raw:
        print(
            'bootstrap.py: server command-line options are not supported; '
            'use `tofu-server serve [OPTIONS]`, or put persistent '
            'settings such as PORT in the project .env.',
            file=sys.stderr,
        )
        return 2

    try:
        binary = resolve_tofu_binary(BASE_DIR)
    except RuntimeError as exc:
        print(str(exc), file=sys.stderr)
        return 1
    os.environ.setdefault('TOFU_PROJECT_PATH', BASE_DIR)
    if argv is None:
        os.execv(binary, [binary, 'bootstrap'])
    return 127  # unreachable in the executable path


if __name__ == '__main__':
    raise SystemExit(main())
