#!/usr/bin/env python3
"""Settle a stopped SQLite authority's in-flight Turns before offline import.

Responsibility: the offline importer refuses a source with running Attempts or
populated Turn projection checkpoints ("settle or recover source attempts
before offline import"). Boot recovery deliberately leaves a live
``conversation-attempt:`` attempt to its own resume owner, so a source stopped
mid-Turn keeps that state. This operator tool settles it with the same
transaction the recovery path uses, against a source *no process is serving*.

Entry: ``python3 scripts/tofudb_settle_source.py --db ABSOLUTE --execute``.
Without ``--execute`` it only proves it can take the writer lock and reports
what it would settle. It never deletes user content: each running Turn becomes
``interrupted`` with its exact folded projection, an attempt event and one
conversation revision, exactly as ``turn.recover`` does.

Safety: refuses a relative path, a directory holding ``.server.lock`` (stop the
server first) and a database another writer owns. The ``BEGIN IMMEDIATE`` write
lock is held across each bounded chunk, so no second writer can interleave.
"""
from __future__ import annotations

import argparse
import json
import sqlite3
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from lib.storage_authority_sql.operations_pkg._turns_lifecycle import _turn_recover  # noqa: E402


class SettlementRefused(RuntimeError):
    """The source cannot be settled safely; nothing was written."""


class _SessionShim:
    """The session surface ``turn.recover`` reads and writes, over one connection."""

    backend = 'sqlite'
    turn_projection_cache = None

    def __init__(self, connection: sqlite3.Connection) -> None:
        self._connection = connection

    def fetch_one(self, sql: str, params: tuple = ()):
        return self._connection.execute(sql, params).fetchone()

    def fetch_all(self, sql: str, params: tuple = ()):
        return self._connection.execute(sql, params).fetchall()

    def execute(self, sql: str, params: tuple = ()) -> int:
        return self._connection.execute(sql, params).rowcount


def _counts(connection: sqlite3.Connection) -> dict:
    def count(sql: str) -> int:
        return int(connection.execute(sql).fetchone()[0])

    return {
        'runningAttempts': count(
            "SELECT COUNT(*) FROM storage_generation_attempts "
            "WHERE status IN ('pending','running')"),
        'runningConversationAttempts': count(
            "SELECT COUNT(*) FROM storage_generation_attempts "
            "WHERE status IN ('pending','running') "
            "AND COALESCE(task_id,'') LIKE 'conversation-attempt:%'"),
        'runningTurns': count(
            "SELECT COUNT(*) FROM storage_conversation_turns "
            "WHERE status IN ('pending','running')"),
        'projectionCheckpoints': count(
            "SELECT COUNT(*) FROM storage_turn_projection_checkpoints"),
    }


def settle_source(path: Path, *, execute: bool, max_rows: int = 8) -> dict:
    if not path.is_absolute():
        raise SettlementRefused('--db requires an absolute path')
    if not path.is_file():
        raise SettlementRefused(f'no SQLite authority at {path}')
    if (path.parent / '.server.lock').is_file():
        raise SettlementRefused(
            f'{path.parent / ".server.lock"} exists; stop the server before settling a source')
    connection = sqlite3.connect(str(path), timeout=2.0, isolation_level=None)
    connection.row_factory = sqlite3.Row
    try:
        try:
            connection.execute('BEGIN IMMEDIATE')
        except sqlite3.OperationalError as exc:
            raise SettlementRefused(
                f'another writer owns {path}: {exc}') from exc
        before = _counts(connection)
        if not execute:
            connection.execute('ROLLBACK')
            return {'ok': True, 'executed': False, 'before': before, 'after': before, 'settled': 0}
        settled = 0
        previous_remaining = None
        while True:
            result = _turn_recover(_SessionShim(connection), {
                'include_conversation_attempts': True,
                'max_rows': max_rows,
                'max_bytes': 8 * 1024 * 1024,
            })
            recovered = int(result.get('recovered') or 0)
            remaining = int(result.get('remaining') or 0)
            connection.execute('COMMIT')
            settled += recovered
            if remaining <= 0:
                break
            if recovered <= 0 or (
                    previous_remaining is not None and remaining >= previous_remaining):
                raise SettlementRefused(
                    f'no durable progress; {remaining} attempt(s) remain')
            previous_remaining = remaining
            connection.execute('BEGIN IMMEDIATE')
        connection.execute('PRAGMA wal_checkpoint(TRUNCATE)')
        after = _counts(connection)
    except BaseException:
        if connection.in_transaction:
            connection.execute('ROLLBACK')
        raise
    finally:
        connection.close()
    return {'ok': after['runningAttempts'] == 0 and after['projectionCheckpoints'] == 0,
            'executed': True, 'before': before, 'after': after, 'settled': settled}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument('--db', required=True, type=Path,
                        help='absolute path to the stopped SQLite authority (tofu.db)')
    parser.add_argument('--execute', action='store_true',
                        help='write the settlement; without it, only prove the lock and report')
    parser.add_argument('--max-rows', type=int, default=8,
                        help='bounded Turns per transaction (the recovery default)')
    args = parser.parse_args(argv)
    try:
        report = settle_source(args.db.expanduser(), execute=args.execute,
                               max_rows=args.max_rows)
    except (SettlementRefused, sqlite3.Error) as exc:
        print(json.dumps({'ok': False, 'error': type(exc).__name__, 'message': str(exc)},
                         separators=(',', ':')), file=sys.stderr)
        return 2
    print(json.dumps(report, separators=(',', ':'), sort_keys=True))
    return 0 if report['ok'] else 3


if __name__ == '__main__':
    raise SystemExit(main())
