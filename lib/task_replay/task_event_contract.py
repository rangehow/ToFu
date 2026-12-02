"""Canonical storage vocabulary for durable task-event streams."""

from __future__ import annotations

from lib.server_boot._tail_bridge import call as _tail_call

EVENT_READ_GUARD_CONTRACT = 'event-read-guard/v1'
EVENT_READ_GUARD_SCOPED_CONTRACT = 'event-read-guard/v2'
EVENT_READ_GUARD_MAX_TYPES = 64
TASK_STREAM_KIND = 'task'
PROJECT_BRAIN_STREAM_KIND = 'project_brain'
TASK_EVENT_STREAMING_RETENTION_MS = 6 * 60 * 60 * 1000
TASK_EVENT_STRUCTURAL_RETENTION_MS = 1 * 24 * 60 * 60 * 1000
STREAM_KINDS = frozenset({TASK_STREAM_KIND, PROJECT_BRAIN_STREAM_KIND})
STRUCTURAL_EVENT_TYPES = frozenset({
    'messages_snapshot', 'tool_wire_projection', 'round_usage',
    'round_start', 'round_end', 'flow_iteration',
})
TERMINAL_EVENT_TYPES = frozenset({'done', 'error', 'aborted', 'interrupted'})
ATTEMPT_EVIDENCE_REFERENCE_KEY = 'eventRef'


def attempt_evidence_reference(body):
    """``(task_id, sequence)`` named by an attempt-event payload, or ``None``."""
    if not isinstance(body, dict):
        return None
    ref = body.get(ATTEMPT_EVIDENCE_REFERENCE_KEY)
    if not isinstance(ref, dict):
        return None
    res = _tail_call('task_replay.attempt_evidence_reference', {'ref': ref}, sanitize=True, strict=False)
    return (res[0], res[1]) if res is not None else None


__all__ = [
    'ATTEMPT_EVIDENCE_REFERENCE_KEY', 'EVENT_READ_GUARD_CONTRACT',
    'EVENT_READ_GUARD_SCOPED_CONTRACT', 'EVENT_READ_GUARD_MAX_TYPES',
    'PROJECT_BRAIN_STREAM_KIND', 'STREAM_KINDS', 'STRUCTURAL_EVENT_TYPES',
    'TASK_EVENT_STREAMING_RETENTION_MS', 'TASK_EVENT_STRUCTURAL_RETENTION_MS',
    'TASK_STREAM_KIND', 'TERMINAL_EVENT_TYPES', 'attempt_evidence_reference',
]
