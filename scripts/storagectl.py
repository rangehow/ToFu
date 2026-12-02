#!/usr/bin/env python3
"""Storage maintenance CLI; delegates all SQLite maintenance exclusively to Rust tofu-sql-authority."""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
import os
from pathlib import Path
import socket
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
    'cutover-check',
    'handoff',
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


def _maintenance_timeout_seconds(command: str) -> int:
    from runtime_guards import storage_backup_timeout_seconds

    return storage_backup_timeout_seconds() if command == 'backup' else 3600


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
    elif args.command == 'handoff':
        command.extend(['--target-host', str(args.target_host)])
        if args.force:
            command.append('--force')
        if args.reason:
            command.extend(['--reason', str(args.reason)])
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


def _online(project_root: Path, backend: str, command: str) -> dict:
    from lib.storage import StorageSupervisor

    with StorageSupervisor(
        project_root=project_root,
        backend=backend,
        startup_timeout=30,
    ) as supervisor:
        if command == 'status':
            return supervisor.client.health()
        if command == 'preflight':
            return supervisor.client.maintenance('system.preflight', deadline=30)
        if command == 'integrity-check':
            return supervisor.client.maintenance('system.integrity_check', deadline=60)
        if command == 'backup':
            return supervisor.client.maintenance(
                'system.backup',
                deadline=float(_maintenance_timeout_seconds(command)),
            )
        if command == 'baseline':
            return supervisor.client.maintenance('system.baseline', deadline=3600)
    raise RuntimeError('unknown online maintenance command')


def _handoff_non_sqlite(
    project_root: Path,
    backend: str,
    target_host: str,
    force: bool,
    reason: str,
) -> dict:
    from lib.storage.preflight import ProjectLease

    if force and not reason.strip():
        raise RuntimeError('forced handoff requires an audit reason')
    data_dir = project_root / 'data'
    data_dir.mkdir(parents=True, exist_ok=True)
    lease = ProjectLease(
        data_dir,
        owner_kind='offline_maintenance',
        owner_label='Storage handoff',
    )
    lease.acquire()
    try:
        record = {
            'at': datetime.now(timezone.utc).isoformat(),
            'from_host': socket.gethostname(),
            'target_host': target_host,
            'backend': backend,
            'forced': bool(force),
            'reason': reason.strip() if force else '',
            'actor_pid': os.getpid(),
        }
        audit = data_dir / 'storage-handoff-audit.jsonl'
        with audit.open('a', encoding='utf-8') as stream:
            stream.write(json.dumps(record, separators=(',', ':')) + '\n')
            stream.flush()
            os.fsync(stream.fileno())
        return {'ok': True, 'handoff': record}
    finally:
        lease.release()


def _run_non_rust_maintenance(
    args: argparse.Namespace,
    project_root: Path,
    backend: str,
) -> dict:
    if args.command == 'cutover-check':
        from lib.storage.storage_boundary import cutover_report

        return cutover_report(project_root)
    if args.command in {'preflight', 'status', 'backup', 'integrity-check', 'baseline'}:
        return _online(project_root, backend, args.command)
    if args.command == 'restore':
        raise RuntimeError(
            'external PostgreSQL restore is platform-managed and cannot run '
            'through an application maintenance process')
    if args.command == 'retire-fastpath':
        raise RuntimeError('fastpath retirement applies only to SQLite')
    if args.command == 'handoff':
        return _handoff_non_sqlite(
            project_root, backend, args.target_host, args.force, args.reason)
    raise RuntimeError(f'unknown storage maintenance command: {args.command}')


def main(argv: list[str] | None = None) -> int:
    args = _parser().parse_args(argv)
    try:
        backend, project_root = _resolve_target(args)
        if backend == 'sqlite':
            external_sidecar = bool(
                os.environ.get('TOFU_STORAGE_CONNECTION_FILE', '').strip())
            if args.command in _ONLINE_COMMANDS and external_sidecar:
                result = _online(project_root, backend, args.command)
                print(json.dumps(result, separators=(',', ':'), sort_keys=True))
                return 0
            from lib.storage.supervisor import _resolve_sql_authority_binary

            rust_binary = _resolve_sql_authority_binary()
            if rust_binary is None:
                raise RuntimeError(
                    'SQLite storage maintenance requires the compiled Rust '
                    'tofu-sql-authority binary; build packages/tofu-sql-authority '
                    'or place tofu-sql-authority on PATH')
            return _delegate_to_rust(args, project_root, rust_binary)
        result = _run_non_rust_maintenance(args, project_root, backend)
        print(json.dumps(result, separators=(',', ':'), sort_keys=True))
        return 0
    except BaseException as exc:
        return _emit_error(exc)


if __name__ == '__main__':
    raise SystemExit(main())
