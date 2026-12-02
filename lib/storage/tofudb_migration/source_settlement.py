"""Settle a stopped SQLite authority's in-flight Turns before offline import.

Responsibility: the offline importer refuses a source with running Attempts or
populated Turn projection checkpoints ("settle or recover source attempts
before offline import"). Boot recovery deliberately leaves a live
``conversation-attempt:`` attempt to its own resume owner, so a source stopped
mid-Turn keeps that state. This module delegates settlement to the compiled
Rust ``tofu-sql-authority settle-source`` subcommand, which executes the
authoritative ``turn.recover`` transaction against a source no process is
serving.
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess

from lib.storage.supervisor import _resolve_sql_authority_binary


class SettlementRefused(RuntimeError):
    """The source cannot be settled safely; nothing was written."""


def settle_source(
    path: Path,
    *,
    execute: bool,
    max_rows: int = 8,
    binary: str | Path | None = None,
) -> dict:
    source_path = Path(path)
    if not source_path.is_absolute():
        raise SettlementRefused('--db requires an absolute path')
    if not source_path.is_file():
        raise SettlementRefused(f'no SQLite authority at {source_path}')
    if (source_path.parent / '.server.lock').is_file():
        raise SettlementRefused(
            f'{source_path.parent / ".server.lock"} exists; stop the server before settling a source'
        )
    resolved = str(binary) if binary is not None else _resolve_sql_authority_binary()
    if not resolved:
        raise SettlementRefused(
            'source settlement requires the compiled Rust tofu-sql-authority '
            'binary; build packages/tofu-sql-authority or place tofu-sql-authority on PATH'
        )
    argv = [resolved, 'settle-source', '--db', str(source_path), '--max-rows', str(int(max_rows)), '--json']
    if execute:
        argv.append('--execute')
    completed = subprocess.run(
        argv,
        env=os.environ.copy(),
        capture_output=True,
        text=True,
        check=False,
    )
    if completed.returncode != 0:
        raw = completed.stderr.strip() or completed.stdout.strip()
        message = raw
        try:
            payload = json.loads(raw)
            if isinstance(payload, dict) and payload.get('message'):
                message = str(payload['message'])
        except ValueError:
            pass
        raise SettlementRefused(message or f'settle-source failed rc={completed.returncode}')
    try:
        parsed = json.loads(completed.stdout)
    except ValueError as exc:
        raise SettlementRefused(f'invalid JSON from tofu-sql-authority settle-source: {exc}') from exc
    if not isinstance(parsed, dict):
        raise SettlementRefused('unexpected response from tofu-sql-authority settle-source')
    return parsed
