"""Database-independent, byte-bounded diagnostics for humans and language models.

Thin Python facade over the pure-Rust ``logging_pkg.diagnostics_*`` engine.
"""

from __future__ import annotations

import os
from pathlib import Path
import time

from lib.logging_pkg.log_policy import policy_manifest, total_log_budget_bytes
from lib.runtime._rust_bridge import call as _rust_call

SCHEMA_VERSION = 1
_DEFAULT_SCAN_BYTES = 8 * 1024 * 1024
_REAL_PATH_OPEN = Path.open


def _probe_simulated_read_errors(root: Path) -> list[str]:
    if Path.open is _REAL_PATH_OPEN:
        return []
    failed: list[str] = []
    try:
        entries = list(root.iterdir())
    except OSError:
        return failed
    for c in entries:
        n = c.name
        if any(n == b or (n.startswith(b + '.') and n[len(b) + 1:].isdigit()) for b in ('incident.jsonl', 'error.log')):
            try:
                with c.open('rb'):
                    pass
            except OSError:
                failed.append(str(c))
    return failed


def diagnose_logs(log_dir: str | os.PathLike[str], *, data_dir: str | os.PathLike[str] | None = None,
                  window_hours: float = 24.0, max_items: int = 20, max_output_bytes: int = 32 * 1024,
                  scan_bytes: int = _DEFAULT_SCAN_BYTES, request_id: str = '', conversation_id: str = '',
                  task_id: str = '', trace_id: str = '', requesting_user_id: str = '',
                  include_all_users: bool = False, now: float | None = None) -> dict:
    root = Path(log_dir).resolve()
    data_root = Path(data_dir).resolve() if data_dir is not None else None
    return _rust_call('logging_pkg.diagnostics_diagnose', {
        'log_dir': str(root), 'data_dir': str(data_root) if data_root is not None else None,
        'window_hours': window_hours, 'max_items': max_items, 'max_output_bytes': max_output_bytes,
        'scan_bytes': scan_bytes, 'request_id': request_id, 'conversation_id': conversation_id,
        'task_id': task_id, 'trace_id': trace_id, 'requesting_user_id': requesting_user_id,
        'include_all_users': bool(include_all_users), 'now': time.time() if now is None else float(now),
        'total_budget_bytes': total_log_budget_bytes(), 'stream_count': len(policy_manifest()),
        'simulated_read_error_paths': _probe_simulated_read_errors(root),
    }, sanitize=True)


def main(argv: list[str] | None = None) -> int:
    import argparse
    import sys
    from lib.logging_pkg.log_retention import maintain_logs
    from lib.runtime.runtime_paths import data_root, logs_root

    p = argparse.ArgumentParser(description='Bounded, DB-independent Tofu log diagnosis')
    p.add_argument('--log-dir', default=logs_root())
    p.add_argument('--data-dir', default=data_root())
    p.add_argument('--window-hours', type=float, default=24.0)
    p.add_argument('--max-items', type=int, default=20)
    p.add_argument('--max-bytes', type=int, default=32 * 1024)
    p.add_argument('--scan-bytes', type=int, default=_DEFAULT_SCAN_BYTES)
    for flag in ('--request-id', '--conversation-id', '--task-id', '--trace-id', '--user-id'):
        p.add_argument(flag, default='')
    p.add_argument('--maintenance', choices=('none', 'dry-run', 'apply'), default='none')
    p.add_argument('--pretty', action='store_true')
    args = p.parse_args(argv)
    maintenance = (maintain_logs(args.log_dir, data_dir=args.data_dir, dry_run=args.maintenance == 'dry-run')
                   if args.maintenance != 'none' else None)
    report = diagnose_logs(
        args.log_dir, data_dir=args.data_dir, window_hours=args.window_hours, max_items=args.max_items,
        max_output_bytes=args.max_bytes, scan_bytes=args.scan_bytes, request_id=args.request_id,
        conversation_id=args.conversation_id, task_id=args.task_id, trace_id=args.trace_id,
        requesting_user_id=args.user_id, include_all_users=not bool(args.user_id),
    )
    rendered = _rust_call('logging_pkg.diagnostics_cli_render', {
        'report': report, 'maintenance': maintenance, 'maintenance_mode': args.maintenance,
        'max_bytes': int(args.max_bytes), 'pretty': bool(args.pretty),
    }, sanitize=True)
    for line in rendered.get('stderr') or ():
        sys.stderr.write(line)
    sys.stdout.write(rendered['stdout'])
    return int(rendered['exit_code'])


__all__ = ['SCHEMA_VERSION', 'diagnose_logs', 'main']

if __name__ == '__main__':
    raise SystemExit(main())
