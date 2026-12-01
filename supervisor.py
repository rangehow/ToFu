#!/usr/bin/env python3
"""supervisor.py — thin exec shim delegating to the Rust ``tofu-manager`` binary.

Phase 2 cutover retired the Python lifecycle daemon. This file remains as:
  1. the checkout ownership sentinel watched by ``tofu-manager`` and
     ``supervisor.sh`` (``packages/tofu-manager/src/ownership.rs``), and
  2. a compatibility entry point for systemd units and ``python3 supervisor.py``
     invocations, which ``os.execv`` directly into ``tofu-manager manager``.
"""
from __future__ import annotations

from collections.abc import Mapping
import os
from pathlib import Path
import shutil
import sys

BASE_DIR = Path(__file__).resolve().parent
BUILD_HINT = 'cargo build --release -p tofu-manager'


def resolve_manager_binary(
    base_dir: Path = BASE_DIR,
    environ: Mapping[str, str] | None = None,
) -> str:
    """Resolve the compiled Rust ``tofu-manager`` executable or fail closed."""
    env = os.environ if environ is None else environ
    override = str(env.get('TOFU_MANAGER_BINARY') or '').strip()
    if override:
        if override == 'python':
            raise RuntimeError(
                'TOFU_MANAGER_BINARY=python is no longer supported: the Python '
                'supervisor daemon was retired in Phase 2. Build the Rust '
                f'manager with `{BUILD_HINT}` or point TOFU_MANAGER_BINARY at '
                'a compiled tofu-manager binary.'
            )
        candidate = Path(override)
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
        raise RuntimeError(
            f'TOFU_MANAGER_BINARY={override!r} is not an executable file. '
            f'Build the Rust manager with `{BUILD_HINT}`.'
        )

    for candidate in (
        base_dir / 'target' / 'release' / 'tofu-manager',
        base_dir / 'packages' / 'tofu-manager' / 'target' / 'release' / 'tofu-manager',
    ):
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)

    from_path = shutil.which('tofu-manager', path=env.get('PATH'))
    if from_path and os.path.isfile(from_path) and os.access(from_path, os.X_OK):
        return from_path

    raise RuntimeError(
        'Rust lifecycle manager binary `tofu-manager` not found. '
        f'Build it with `{BUILD_HINT}` (or set TOFU_MANAGER_BINARY).'
    )


def main(argv: list[str] | None = None) -> None:
    args = sys.argv[1:] if argv is None else list(argv)
    try:
        binary = resolve_manager_binary()
    except RuntimeError as exc:
        sys.stderr.write(f'{exc}\n')
        raise SystemExit(1) from None
    os.execv(binary, [binary, 'manager', '--source-root', str(BASE_DIR), *args])


if __name__ == '__main__':
    main()
