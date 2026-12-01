#!/usr/bin/env python3
"""Storage maintenance CLI; delegates SQLite maintenance to tofu-sql-authority when built."""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import subprocess
import sys


# Direct script execution places ``scripts/`` rather than the repository root
# on sys.path.  Resolve the source package without depending on the caller's
# working directory; installed entry points do not need this compatibility
# shim.
_PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(_PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(_PROJECT_ROOT))

_RUST_MAINTENANCE_COMMANDS = frozenset({
    'status',
    'preflight',
    'backup',
    'baseline',
    'integrity-check',
    'restore',
    'retire-fastpath',
})
_ONLINE_COMMANDS = frozenset({'status', 'preflight'})


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog='storagectl')
    parser.add_argument('--backend', choices=('sqlite', 'postgres'), default=None)
    parser.add_argument('--project-root', type=Path, default=None)
    subparsers = parser.add_subparsers(dest='command', required=True)
    for name in (
            'preflight', 'status', 'backup', 'integrity-check', 'baseline',
            'cutover-check'):
        subparsers.add_parser(name)
    restore = subparsers.add_parser('restore')
    restore.add_argument('backup', type=Path)
    restore.add_argument('--confirm', action='store_true', required=True)
    retire_fastpath = subparsers.add_parser('retire-fastpath')
    retire_fastpath.add_argument(
        '--confirm', action='store_true', required=True)
    handoff = subparsers.add_parser('handoff')
    handoff.add_argument('--target-host', required=True)
    handoff.add_argument('--force', action='store_true')
    handoff.add_argument('--reason', default='')
    return parser


def _emit_error(exc: BaseException) -> int:
    print(json.dumps({
        'ok': False,
        'error': type(exc).__name__,
        'message': str(exc),
    }, separators=(',', ':'), sort_keys=True), file=sys.stderr)
    return 2


def _resolve_target(args: argparse.Namespace) -> tuple[str, Path]:
    from runtime_guards import load_deployment_configuration

    if args.backend and not args.project_root:
        raise RuntimeError(
            '--backend is private maintenance authority and requires '
            '--project-root')

    if args.project_root is not None:
        project_root = args.project_root.resolve()
        data_dir = (project_root / 'data').resolve()
        allow_override = True
        if args.backend:
            backend = args.backend
        else:
            test_backend = os.environ.get('TOFU_STORAGE_TEST_BACKEND', '').strip().lower()
            if test_backend:
                if test_backend not in {'sqlite', 'postgres'}:
                    raise RuntimeError('TOFU_STORAGE_TEST_BACKEND must be sqlite or postgres')
                backend = test_backend
            else:
                backend = load_deployment_configuration(
                    allow_test_backend_override=allow_override,
                    data_dir=data_dir,
                ).storage_backend
        return backend, project_root

    allow_override = os.environ.get('TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE') == '1'
    override = os.environ.get('TOFU_STORAGE_PROJECT_ROOT', '').strip()
    if override:
        if not allow_override:
            raise RuntimeError('project-root override requires explicit test authority')
        project_root = Path(override).resolve()
        data_dir = (project_root / 'data').resolve()
    else:
        from lib.runtime.runtime_paths import data_root

        data_dir = Path(data_root()).resolve()
        project_root = data_dir.parent

    test_backend = os.environ.get('TOFU_STORAGE_TEST_BACKEND', '').strip().lower()
    if test_backend:
        if not allow_override:
            raise RuntimeError('TOFU_STORAGE_TEST_BACKEND requires explicit test authority')
        if test_backend not in {'sqlite', 'postgres'}:
            raise RuntimeError('TOFU_STORAGE_TEST_BACKEND must be sqlite or postgres')
        backend = test_backend
    else:
        backend = load_deployment_configuration(
            allow_test_backend_override=allow_override,
            data_dir=data_dir,
        ).storage_backend
    return backend, project_root


def _rust_maintenance_command(
    args: argparse.Namespace,
    project_root: Path,
    rust_binary: str,
) -> list[str]:
    command = [rust_binary, args.command, '--root', str(project_root)]
    if args.command == 'restore':
        command.extend(['--backup', str(args.backup.resolve()), '--confirm'])
    elif args.command == 'retire-fastpath':
        command.append('--confirm')
    command.append('--json')
    return command


def _delegate_to_rust(
    args: argparse.Namespace,
    project_root: Path,
    rust_binary: str,
) -> int:
    child_env = os.environ.copy()
    if args.project_root is not None:
        child_env['TOFU_STORAGE_PROJECT_ROOT'] = str(project_root)
        child_env['TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE'] = '1'
    if args.backend is not None:
        child_env['TOFU_STORAGE_TEST_BACKEND'] = args.backend
    completed = subprocess.run(
        _rust_maintenance_command(args, project_root, rust_binary),
        env=child_env,
        capture_output=True,
        text=True,
        check=False,
    )
    if completed.stdout:
        sys.stdout.write(completed.stdout)
    if completed.stderr:
        sys.stderr.write(completed.stderr)
    return completed.returncode


def main(argv: list[str] | None = None) -> int:
    args = _parser().parse_args(argv)
    if args.command in _RUST_MAINTENANCE_COMMANDS:
        try:
            backend, project_root = _resolve_target(args)
        except BaseException as exc:
            return _emit_error(exc)
        if backend == 'sqlite':
            from lib.storage.supervisor import (
                _native_checkpoint_configured,
                _resolve_sql_authority_binary,
            )

            external_sidecar = bool(
                os.environ.get('TOFU_STORAGE_CONNECTION_FILE', '').strip())
            can_delegate = not (
                args.command in _ONLINE_COMMANDS
                and (external_sidecar or _native_checkpoint_configured())
            )
            if can_delegate:
                rust_binary = _resolve_sql_authority_binary()
                if rust_binary is not None:
                    return _delegate_to_rust(args, project_root, rust_binary)

    from lib.storage_authority_sql.cli import main as _python_main

    return _python_main(argv)


if __name__ == '__main__':
    raise SystemExit(main())
