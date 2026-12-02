"""lib/production/work_unit.py — WorkUnit projection for production tasks (Rust-backed)."""

from __future__ import annotations

from typing import Optional

from lib.runtime._rust_bridge import call as _rust_call

WORK_UNIT_STATUSES = (
    'queued', 'running', 'retrying', 'done', 'degraded', 'failed', 'aborted')

STAGE_EVENT_TYPES = frozenset((
    'stage_started', 'stage_done', 'stage_retry', 'stage_skipped', 'stage_failed'))

_TASK_FIELDS = (
    'id', 'kind', 'status', 'meta', 'topic', 'direction',
    'artifact_quality', 'error', 'result', 'events', 'conv_id')
_COMPACT_FIELDS = (
    'id', 'kind', 'status', 'meta', 'topic', 'direction', 'artifact_quality', 'error')


def project_stages(events: Optional[list]) -> tuple[list, int]:
    res = _rust_call('production.work_unit.project_stages', {'events': events}, sanitize=True)
    return res['stages'], res['total']


def project_work_unit(task: dict, *, events: Optional[list] = None,
                      compact: bool = False) -> Optional[dict]:
    if not isinstance(task, dict):
        return None
    keys = _COMPACT_FIELDS if compact else _TASK_FIELDS
    slim = {k: task[k] for k in keys if k in task and not (k == 'events' and events is not None)}
    return _rust_call('production.work_unit.project_work_unit', {
        'task': slim, 'has_events': events is not None,
        'events': events if (events is not None and not compact) else None,
        'compact': bool(compact),
    }, sanitize=True)


__all__ = ['STAGE_EVENT_TYPES', 'WORK_UNIT_STATUSES', 'project_stages', 'project_work_unit']
