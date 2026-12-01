"""Evidence-driven lesson trust: Worker verdicts settle on acceptance (Rust-backed)."""

from __future__ import annotations

import os
from datetime import datetime, timezone

from lib.json_store import read_json, update_json_atomic
from lib.log import get_logger
from lib.memory import _rust_bridge as _rb
from lib.memory.contracts import validate_memory_id

logger = get_logger(__name__)

VERDICT_LEDGER_SUBPATH = os.path.join('memories', 'verdicts')


def _ledger_path(conversation_id: str) -> str:
    from lib.memory.storage import _dirs
    name = validate_memory_id(conversation_id, field='conversation_id')
    return os.path.join(_dirs._server_data_dir(), VERDICT_LEDGER_SUBPATH, f'{name}.json')


def _now() -> str:
    return datetime.now(timezone.utc).isoformat(timespec='seconds').replace('+00:00', 'Z')


def record_verdict(memory_id, verdict, *, project_path, extra_paths, conversation_id,
                   turn_id) -> dict:
    """Record one pending verdict of this Worker Turn; returns the lesson it names."""
    from lib.memory.storage import get_memory
    lesson = None
    if isinstance(memory_id, str):
        try:
            validated_id = validate_memory_id(memory_id)
            lesson = get_memory(validated_id, project_path=project_path, extra_paths=extra_paths)
        except ValueError:
            lesson = None
    entry = _rb.call('verification', {
        'action': 'prepare_verdict_entry',
        'memory_id': memory_id,
        'verdict': verdict,
        'lesson': lesson,
        'project_path': project_path or '',
        'extra_paths': list(extra_paths or []),
        'conversation_id': conversation_id or '',
        'turn_id': turn_id or '',
    })
    path = _ledger_path(conversation_id)
    os.makedirs(os.path.dirname(path), exist_ok=True)
    update_json_atomic(
        path,
        lambda ledger: _rb.call('verification', {
            'action': 'add_verdict_to_ledger',
            'ledger': dict(ledger or {}),
            'turn_id': turn_id,
            'entry': entry,
        }),
        default={},
    )
    assert lesson is not None
    return lesson


def pending_verdicts(conversation_id: str) -> dict:
    """The ledger of one Worker conversation: Turn id -> pending verdicts."""
    return read_json(_ledger_path(conversation_id), default={}) or {}


def settle_accepted_result(conversation_id: str, turn_id: str, *, accepted_by: dict) -> list[dict]:
    """Apply the verdicts of one accepted Worker Turn; return what each became."""
    from lib.memory.storage import get_memory, is_active_lesson, update_memory, verify_memory
    if not conversation_id or not turn_id:
        return []
    path = _ledger_path(conversation_id)
    rows = (read_json(path, default={}) or {}).get(turn_id) or []
    outcomes = []
    for row in rows:
        memory_id = row['memory_id']
        roots = (row.get('project_path') or None, row.get('extra_paths') or [])
        if row['result'] == 'confirmed':
            stamp = _rb.call('verification', {
                'action': 'build_accepted_verification',
                'conversation_id': conversation_id,
                'turn_id': turn_id,
                'evidence': row['evidence'],
                'accepted_by': accepted_by,
            })
            verified = verify_memory(memory_id, stamp, project_path=roots[0], extra_paths=roots[1])
            outcome = 'verified' if verified else 'stale'
        else:
            current = get_memory(memory_id, project_path=roots[0], extra_paths=roots[1])
            if current is None or not is_active_lesson(current):
                outcome = 'stale'
            else:
                update_memory(
                    memory_id,
                    {'status': 'disproved', 'status_reason': 'disproved',
                     'superseded_by': {'evidence': row['evidence']}},
                    project_path=roots[0], extra_paths=roots[1],
                    provenance={'source_class': 'agent_report', 'conversation_id': conversation_id,
                                'turn_id': turn_id, 'at': _now()})
                outcome = 'disproved'
        outcomes.append({'memory_id': memory_id, 'result': row['result'], 'outcome': outcome})

    def drop(ledger):
        ledger = dict(ledger or {})
        if turn_id not in ledger:
            return None
        ledger.pop(turn_id)
        return ledger

    if rows:
        update_json_atomic(path, drop, default={})
    return outcomes


__all__ = ['VERDICT_LEDGER_SUBPATH', 'pending_verdicts', 'record_verdict',
           'settle_accepted_result']
