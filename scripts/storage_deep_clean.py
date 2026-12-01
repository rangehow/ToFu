#!/usr/bin/env python3
"""One-shot deep clean for the SQLite storage authority.

Delegates exclusively to the compiled Rust ``tofu-sql-authority deep-clean``
subcommand (fail-closed if the binary is absent; zero direct SQLite or
``lib.storage_authority_sql`` imports).

Modes:
  - ``--analyze``: read-only size, payload, and capacity-gated maintenance report.
  - ``--offline --confirm``: stopped-server retention, codec backfill, deferred
    index transition, and verified-copy ``VACUUM INTO`` (or ``--low-space`` /
    ``--no-vacuum``), with optional ``--retire-legacy-conversation-mirrors``.
  - ``--retire-rollback <basename> --confirm``: stopped-server retirement of
    one exact retained pre-compact rollback artifact.
"""

from __future__ import annotations

import argparse
import json
import math
from pathlib import Path
import subprocess
import sys
from typing import Any


_PROJECT_ROOT = Path(__file__).resolve().parents[1]
if str(_PROJECT_ROOT) not in sys.path:
    sys.path.insert(0, str(_PROJECT_ROOT))


def _resolve_rust_binary() -> str:
    from lib.storage.supervisor import _resolve_sql_authority_binary

    rust_binary = _resolve_sql_authority_binary()
    if rust_binary is None:
        raise RuntimeError(
            'SQLite storage deep-clean requires the compiled Rust '
            'tofu-sql-authority binary; build packages/tofu-sql-authority '
            'or place tofu-sql-authority on PATH')
    return rust_binary


def _validate_ttl_days(ttl_days: float) -> float:
    if (isinstance(ttl_days, bool)
            or not isinstance(ttl_days, (int, float))
            or not math.isfinite(float(ttl_days))
            or float(ttl_days) <= 0.0):
        raise ValueError('ttl_days must be a positive finite number')
    return float(ttl_days)


def _invoke_rust_deep_clean(args: list[str]) -> dict[str, Any]:
    rust_binary = _resolve_rust_binary()
    completed = subprocess.run(
        [rust_binary, 'deep-clean', *args, '--json'],
        capture_output=True,
        text=True,
        check=False,
    )
    if completed.returncode != 0:
        error_kind = ''
        message = ''
        raw_err = (completed.stderr or '').strip()
        if raw_err:
            try:
                parsed = json.loads(raw_err)
            except ValueError:
                parsed = None
            if isinstance(parsed, dict):
                error_kind = str(parsed.get('error') or '')
                message = str(parsed.get('message') or '')
        diagnostic = message or raw_err or 'tofu-sql-authority deep-clean failed'
        if error_kind == 'ValueError':
            raise ValueError(diagnostic)
        if error_kind == 'FileNotFoundError':
            raise FileNotFoundError(diagnostic)
        raise RuntimeError(diagnostic)
    payload = json.loads(completed.stdout)
    if not isinstance(payload, dict):
        raise RuntimeError('invalid deep-clean response from tofu-sql-authority')
    return payload


def analyze(project_root: Path, *, ttl_days: float = 1.0) -> dict[str, Any]:
    """Read-only header, payload, retention, and capacity-gated maintenance report."""
    ttl = _validate_ttl_days(ttl_days)
    return _invoke_rust_deep_clean([
        '--analyze',
        '--root', str(Path(project_root).resolve()),
        '--ttl-days', str(ttl),
    ])


def offline_compact(
    project_root: Path,
    *,
    ttl_days: float = 1.0,
    vacuum: bool = True,
    low_space: bool = False,
    retire_legacy_conversation_mirrors: bool = False,
) -> dict[str, Any]:
    """Lease-owned offline retention, codec backfill, and physical compaction."""
    ttl = _validate_ttl_days(ttl_days)
    if not vacuum and low_space:
        raise ValueError('--low-space cannot be combined with --no-vacuum')
    args = [
        '--offline',
        '--confirm',
        '--root', str(Path(project_root).resolve()),
        '--ttl-days', str(ttl),
    ]
    if not vacuum:
        args.append('--no-vacuum')
    if low_space:
        args.append('--low-space')
    if retire_legacy_conversation_mirrors:
        args.append('--retire-legacy-conversation-mirrors')
    return _invoke_rust_deep_clean(args)


def retire_rollback(project_root: Path, basename: str) -> dict[str, Any]:
    """Retire one exact deep-clean recovery point in an offline lease window."""
    if not isinstance(basename, str) or not basename.strip():
        raise ValueError('rollback basename must be a non-empty filename')
    return _invoke_rust_deep_clean([
        '--retire-rollback', basename,
        '--confirm',
        '--root', str(Path(project_root).resolve()),
    ])


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--project-root', type=Path, default=_PROJECT_ROOT)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument('--analyze', action='store_true',
                      help='read-only size report (safe on the live authority)')
    mode.add_argument('--offline', action='store_true',
                      help='retention + compaction pass; authority must be stopped')
    mode.add_argument(
        '--retire-rollback', metavar='BASENAME',
        help='delete one exact pre-compact rollback; authority must be stopped')
    parser.add_argument('--ttl-days', type=float, default=1.0,
                        help='settled-attempt transport retention horizon '
                             'for the offline pass (default: 1 day)')
    reclaim = parser.add_mutually_exclusive_group()
    reclaim.add_argument('--no-vacuum', action='store_true',
                         help='delete + migrate deferred indexes in place; '
                              'skip physical page compaction')
    reclaim.add_argument(
        '--low-space', action='store_true',
        help='bounded in-place incremental reclaim; requires an independent '
             'backup and retains no on-volume rollback copy')
    parser.add_argument(
        '--retire-legacy-conversation-mirrors', action='store_true',
        help='after per-conversation semantic verification, retire frozen '
             'pre-Sidecar mirrors during physical reclaim')
    parser.add_argument('--confirm', action='store_true',
                        help='required for --offline and --retire-rollback')
    args = parser.parse_args(argv)

    try:
        if args.analyze:
            if args.retire_legacy_conversation_mirrors:
                raise RuntimeError(
                    'legacy mirror retirement is valid only with --offline')
            report = analyze(args.project_root, ttl_days=args.ttl_days)
        elif args.retire_rollback:
            if not args.confirm:
                raise RuntimeError('--retire-rollback requires --confirm')
            if args.no_vacuum or args.low_space:
                raise RuntimeError(
                    'rollback retirement does not accept reclaim-mode flags')
            if args.retire_legacy_conversation_mirrors:
                raise RuntimeError(
                    'rollback retirement does not accept legacy mirror flags')
            report = retire_rollback(args.project_root, args.retire_rollback)
        else:
            if not args.confirm:
                raise RuntimeError('--offline requires --confirm')
            report = offline_compact(
                args.project_root, ttl_days=args.ttl_days,
                vacuum=not args.no_vacuum, low_space=args.low_space,
                retire_legacy_conversation_mirrors=(
                    args.retire_legacy_conversation_mirrors),
            )
        print(json.dumps(report, indent=2, sort_keys=True))
        return 0
    except BaseException as exc:
        print(json.dumps({'ok': False, 'error': type(exc).__name__,
                          'message': str(exc)}, sort_keys=True),
              file=sys.stderr)
        return 2


if __name__ == '__main__':
    raise SystemExit(main())
