"""Storage-side optional request-list projection backed by pure Rust."""

from __future__ import annotations

from lib.server_boot._tail_bridge import call as _tail_call
from lib.task_replay.generated_request_inspector_projection import SNAPSHOT_FIELDS


def project_request_inspector_event(event):
    if not isinstance(event, dict):
        return event
    res = _tail_call(
        'task_replay.project_request_inspector_event',
        {'event': event, 'snapshot_fields': list(SNAPSHOT_FIELDS)},
        sanitize=True,
        strict=False,
    )
    return res['event'] if res['projected'] else event
