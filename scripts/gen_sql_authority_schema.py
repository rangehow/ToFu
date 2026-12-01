#!/usr/bin/env python3
"""Validate or render ``contracts/sql_authority_schema_v1.json``.

Authority: ``contracts/sql_authority_schema_v1.json`` is the self-contained SQL
authority schema contract consumed by ``packages/tofu-sql-authority``
(``src/schema.rs``). Normal and ``--check`` modes validate the JSON contract
directly without importing ``lib.storage_authority_sql``. Pass
``--from-python`` explicitly to compare or regenerate from the legacy Python
PostgreSQL sidecar schema module.
"""

from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import sys
from typing import Any

REPOSITORY_ROOT = Path(__file__).resolve().parents[1]
if str(REPOSITORY_ROOT) not in sys.path:
    sys.path.insert(0, str(REPOSITORY_ROOT))

CONTRACT_PATH = REPOSITORY_ROOT / "contracts" / "sql_authority_schema_v1.json"
CONTRACT_FORMAT = "tofu.sql-authority-schema.v1"


def _validate_string_list(document: dict[str, Any], key: str, *, allow_empty: bool = False) -> list[str]:
    value = document.get(key)
    if not isinstance(value, list) or (not allow_empty and not value):
        raise ValueError(f"{key} must be a non-empty list of strings" if not allow_empty else f"{key} must be a list of strings")
    if not all(isinstance(item, str) and item.strip() for item in value):
        raise ValueError(f"{key} entries must be non-empty strings")
    return list(value)


def _validate_document(document: Any) -> dict[str, Any]:
    if not isinstance(document, dict):
        raise ValueError("schema contract must be a JSON object")
    if document.get("format") != CONTRACT_FORMAT:
        raise ValueError(f"unexpected format {document.get('format')!r}; expected {CONTRACT_FORMAT!r}")
    if document.get("generatedBy") != "scripts/gen_sql_authority_schema.py":
        raise ValueError(f"unexpected generatedBy {document.get('generatedBy')!r}")
    source = document.get("source")
    if not isinstance(source, str) or not source.strip():
        raise ValueError("source must be a non-empty string")
    version = document.get("schemaVersion")
    if type(version) is not int or version < 1:
        raise ValueError("schemaVersion must be a positive integer")
    tables = _validate_string_list(document, "tables")
    migrations_raw = document.get("migrations")
    if not isinstance(migrations_raw, dict):
        raise ValueError("migrations must be a JSON object")
    migrations: dict[str, list[str]] = {}
    for raw_version, statements in sorted(migrations_raw.items(), key=lambda pair: int(pair[0])):
        if not isinstance(raw_version, str) or not raw_version.isdigit():
            raise ValueError(f"invalid migration version key {raw_version!r}")
        if not isinstance(statements, list) or not all(isinstance(s, str) and s.strip() for s in statements):
            raise ValueError(f"migrations[{raw_version!r}] must be a list of non-empty strings")
        migrations[raw_version] = list(statements)
    chunk_schema = _validate_string_list(document, "chunkSchema")
    post_indexes = _validate_string_list(document, "postMigrationIndexes", allow_empty=True)
    deferred_indexes = _validate_string_list(document, "deferredIndexes", allow_empty=True)
    retired_tables = _validate_string_list(document, "retiredTables", allow_empty=True)
    return {
        "format": CONTRACT_FORMAT,
        "generatedBy": "scripts/gen_sql_authority_schema.py",
        "source": source,
        "schemaVersion": version,
        "tables": tables,
        "migrations": migrations,
        "chunkSchema": chunk_schema,
        "postMigrationIndexes": post_indexes,
        "deferredIndexes": deferred_indexes,
        "retiredTables": retired_tables,
    }


def _document_from_contract() -> dict[str, Any]:
    if not CONTRACT_PATH.is_file():
        raise FileNotFoundError(f"missing {CONTRACT_PATH}")
    loaded = json.loads(CONTRACT_PATH.read_text(encoding="utf-8"))
    return _validate_document(loaded)


def _sqlite_swarm_post_migration_indexes(schema: Any) -> list[str]:
    from lib.swarm.message_contract import NAMESPACE as SWARM_MAILBOX_NAMESPACE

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


def _document_from_python() -> dict[str, Any]:
    from lib.storage_authority_sql import schema

    return _validate_document({
        "format": CONTRACT_FORMAT,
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
            *_sqlite_swarm_post_migration_indexes(schema),
        ],
        "deferredIndexes": list(schema._DEFERRED_INDEXES),
        "retiredTables": [name for name, _ in schema._RETIRED_TABLE_PROBES],
    })


def _document(*, from_python: bool = False) -> dict[str, Any]:
    return _document_from_python() if from_python else _document_from_contract()


def _rendered(*, from_python: bool = False) -> str:
    return json.dumps(_document(from_python=from_python), indent=1, ensure_ascii=False) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Validate or render contracts/sql_authority_schema_v1.json"
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Verify contracts/sql_authority_schema_v1.json is valid and canonically formatted",
    )
    parser.add_argument(
        "--from-python",
        action="store_true",
        help="Regenerate or cross-check against legacy lib/storage_authority_sql/schema.py",
    )
    args = parser.parse_args(argv)
    try:
        document = _document(from_python=args.from_python)
    except (OSError, ValueError) as exc:
        print(f"invalid {CONTRACT_PATH}: {exc}", file=sys.stderr)
        return 1
    rendered = json.dumps(document, indent=1, ensure_ascii=False) + "\n"
    if args.check:
        if not CONTRACT_PATH.is_file():
            print(f"missing {CONTRACT_PATH}", file=sys.stderr)
            return 1
        existing = CONTRACT_PATH.read_text(encoding="utf-8")
        if existing != rendered:
            origin = (
                "lib/storage_authority_sql/schema.py"
                if args.from_python
                else "canonical JSON contract formatting"
            )
            print(
                f"{CONTRACT_PATH} is out of date with {origin}; "
                "run scripts/gen_sql_authority_schema.py",
                file=sys.stderr,
            )
            return 1
        print(
            f"ok: {CONTRACT_PATH.relative_to(REPOSITORY_ROOT)} "
            f"(schemaVersion={document['schemaVersion']})"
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
        f"(schemaVersion={document['schemaVersion']})"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
