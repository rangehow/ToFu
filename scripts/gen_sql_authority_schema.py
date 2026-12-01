#!/usr/bin/env python3
"""Render or check ``contracts/sql_authority_schema_v1.json`` from ``schema.py``.

Authority: ``lib/storage_authority_sql/schema.py`` owns the backend-parity SQL
schema. This script projects its SQLite-relevant DDL and migration tables into
``contracts/sql_authority_schema_v1.json`` for ``packages/tofu-sql-authority``
(``src/schema.rs``), and ``--check`` fails when the generated JSON drifts.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import sys

REPOSITORY_ROOT = Path(__file__).resolve().parents[1]
if str(REPOSITORY_ROOT) not in sys.path:
    sys.path.insert(0, str(REPOSITORY_ROOT))

from lib.storage_authority_sql import schema  # noqa: E402
from lib.swarm.message_contract import NAMESPACE as SWARM_MAILBOX_NAMESPACE  # noqa: E402

CONTRACT_PATH = REPOSITORY_ROOT / "contracts" / "sql_authority_schema_v1.json"


def _sqlite_swarm_post_migration_indexes() -> list[str]:
    run_selector = schema.swarm_mailbox_json_expression(
        "sqlite", "binding", "swarmRunId"
    )
    key_selector = schema.swarm_mailbox_json_expression(
        "sqlite", "binding", "swarmKey"
    )
    return [
        "CREATE INDEX IF NOT EXISTS idx_swarm_lifecycle_key ON swarm_run_lifecycle(swarm_key)",
        "CREATE INDEX IF NOT EXISTS idx_swarm_sessions_run ON swarm_sessions(task_id)",
        (
            "CREATE INDEX IF NOT EXISTS idx_swarm_mailbox_run "
            f"ON storage_records(({run_selector})) "
            f"WHERE namespace = '{SWARM_MAILBOX_NAMESPACE}'"
        ),
        (
            "CREATE INDEX IF NOT EXISTS idx_swarm_mailbox_disposed_key "
            f"ON storage_records(({key_selector})) "
            f"WHERE {schema.swarm_disposed_mailbox_predicate('sqlite')}"
        ),
    ]


def _document() -> dict:
    return {
        "format": "tofu.sql-authority-schema.v1",
        "generatedBy": "scripts/gen_sql_authority_schema.py",
        "source": "lib/storage_authority_sql/schema.py",
        "schemaVersion": schema.SCHEMA_VERSION,
        "tables": list(schema._TABLES),
        "migrations": {
            str(version): list(statements)
            for version, statements in sorted(schema._MIGRATIONS.items())
        },
        "chunkSchema": list(schema.CHUNK_SCHEMA),
        "postMigrationIndexes": [
            *schema._POST_MIGRATION_INDEXES,
            *_sqlite_swarm_post_migration_indexes(),
        ],
        "deferredIndexes": list(schema._DEFERRED_INDEXES),
        "retiredTables": [name for name, _ in schema._RETIRED_TABLE_PROBES],
    }


def _rendered() -> str:
    return json.dumps(_document(), indent=1, ensure_ascii=False) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Generate or check contracts/sql_authority_schema_v1.json"
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Verify contracts/sql_authority_schema_v1.json matches schema.py",
    )
    args = parser.parse_args(argv)
    rendered = _rendered()
    if args.check:
        if not CONTRACT_PATH.is_file():
            print(f"missing {CONTRACT_PATH}", file=sys.stderr)
            return 1
        existing = CONTRACT_PATH.read_text(encoding="utf-8")
        if existing != rendered:
            print(
                f"{CONTRACT_PATH} is out of date with lib/storage_authority_sql/schema.py; "
                "run scripts/gen_sql_authority_schema.py",
                file=sys.stderr,
            )
            return 1
        print(
            f"ok: {CONTRACT_PATH.relative_to(REPOSITORY_ROOT)} "
            f"(schemaVersion={schema.SCHEMA_VERSION})"
        )
        return 0

    tmp_path = CONTRACT_PATH.with_name(
        f".{CONTRACT_PATH.name}.tmp.{os.getpid()}"
    )
    try:
        tmp_path.write_text(rendered, encoding="utf-8")
        os.replace(tmp_path, CONTRACT_PATH)
    finally:
        if tmp_path.exists():
            tmp_path.unlink(missing_ok=True)
    print(
        f"wrote {CONTRACT_PATH.relative_to(REPOSITORY_ROOT)} "
        f"(schemaVersion={schema.SCHEMA_VERSION})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
