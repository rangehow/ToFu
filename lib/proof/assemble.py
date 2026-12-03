"""Proof bundle assembly for one owned task (Rust-backed)."""

from __future__ import annotations

import time

from .contract import limit
from .errors import _call_proof
from .evidence import (
    collect_request_round_digest,
    enumerate_request_rounds,
    read_turn_trace_document,
)


def assemble_task_proof(task_id: str, *, owner_user_id: int, max_rounds: int | None = None) -> dict | None:
    """Assemble one proof bundle for ``task_id``."""
    _call_proof('proof.validate_owner', {'owner_user_id': owner_user_id})
    from lib.tasks_pkg.durable_chat_replay import load_durable_chat_task
    snapshot = load_durable_chat_task(task_id, user_id=owner_user_id)
    if snapshot is None:
        return None

    cap = limit('maxRounds') if max_rounds is None else int(max_rounds)
    trace_document = read_turn_trace_document(task_id, owner_user_id)
    round_rows = enumerate_request_rounds(task_id)
    round_digests = (
        [collect_request_round_digest(task_id, owner_user_id, row['roundNum'], row['turn'])
         for row in round_rows[:cap]]
        if round_rows is not None else []
    )
    return _call_proof(
        'proof.assemble_bundle',
        {
            'task_id': task_id,
            'owner_user_id': owner_user_id,
            'assembled_at_ms': int(time.time() * 1000),
            'max_rounds': cap,
            'snapshot': {
                'status': snapshot.status,
                'content': snapshot.content,
                'thinking': snapshot.thinking,
                'error': snapshot.error,
                'metadata': snapshot.metadata if isinstance(snapshot.metadata, dict) else {},
            },
            'trace_document': trace_document,
            'round_rows': round_rows,
            'round_digests': round_digests,
        },
    )
