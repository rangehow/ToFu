#!/usr/bin/env python3
"""Settle a stopped SQLite authority's in-flight Turns before offline import.

Responsibility: the offline importer refuses a source with running Attempts or
populated Turn projection checkpoints ("settle or recover source attempts
before offline import"). Boot recovery deliberately leaves a live
``conversation-attempt:`` attempt to its own resume owner, so a source stopped
mid-Turn keeps that state. This CLI settles it with the same transaction the
recovery path uses, against a source *no process is serving*.

Entry: ``python3 scripts/tofudb_settle_source.py --db ABSOLUTE --execute``.
Without ``--execute`` it only proves it can take the writer lock and reports
what it would settle. It never deletes user content: each running Turn becomes
``interrupted`` with its exact folded projection, an attempt event and one
conversation revision, exactly as ``turn.recover`` does.

The settling implementation lives in
``lib/storage_authority_sql/migration/source_settlement.py`` so the Settings →
Database migration can settle its own snapshot copy through the same authority.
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

from lib.storage_authority_sql.migration.source_settlement import (  # noqa: E402
    SettlementRefused,
    settle_source,
)

__all__ = ['SettlementRefused', 'settle_source', 'main']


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
