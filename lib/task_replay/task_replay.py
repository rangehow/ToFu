"""Versioned cursor replay pages shared by task runtimes and durable logs (Rust-backed)."""

from __future__ import annotations

from contextlib import nullcontext
from dataclasses import dataclass
from typing import Any, Iterable

from lib.log import get_logger
from lib.orchestration.wire_formats import TASK_REPLAY_FORMAT
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)
TASK_REPLAY_NOT_FOUND = 'not_found'
TASK_REPLAY_EVENT_TYPE_FIELD = 'type'
TASK_REPLAY_EVENT_SEQUENCE_FIELD = 'seq'
TASK_REPLAY_EVENTS_FIELD = 'events'
TASK_REPLAY_EVENT_REQUIRED_FIELDS = (TASK_REPLAY_EVENT_TYPE_FIELD, TASK_REPLAY_EVENT_SEQUENCE_FIELD)
TASK_REPLAY_UNKNOWN_EVENT_TYPES = 'allow'
TASK_REPLAY_TERMINAL_EVENT_TYPES = ('done', 'error', 'aborted')
TASK_REPLAY_TERMINAL_STATUSES = ('done', 'error', 'aborted', 'interrupted')
TASK_REPLAY_STATUS_FIELD = 'status'
TASK_REPLAY_NEXT_CURSOR_FIELD = 'next_cursor'
TASK_REPLAY_TERMINAL_FIELD = 'done'
TASK_REPLAY_CAUGHT_UP_FIELD = 'caught_up'
TASK_REPLAY_CURSOR_FIELD = 'cursor'
TASK_REPLAY_CURSOR_REQUESTED_FIELD = 'requested'
TASK_REPLAY_CURSOR_NEXT_FIELD = 'next'
TASK_REPLAY_CURSOR_RESET_FIELD = 'reset'
TASK_REPLAY_QUERY_FIELD = 'cursor'
TASK_REPLAY_QUERY_MINIMUM = 0
TASK_REPLAY_QUERY_DEFAULT = 0
TASK_REPLAY_HTTP_PAGE_MAX_EVENTS = 128
TASK_REPLAY_HTTP_PAGE_MAX_EVENT_BYTES = 1024 * 1024
TASK_REPLAY_PAGE_FIELDS = (
    'format', 'ok', TASK_REPLAY_EVENTS_FIELD, TASK_REPLAY_NEXT_CURSOR_FIELD,
    TASK_REPLAY_STATUS_FIELD, TASK_REPLAY_TERMINAL_FIELD, TASK_REPLAY_CURSOR_FIELD,
)


def safe_replay_cursor(value: Any) -> int:
    return int(_tail_call('task_replay.safe_replay_cursor', {'value': value}, sanitize=True, strict=False))


def task_replay_request_contract() -> dict:
    return _tail_call('task_replay.request_contract', {})


@dataclass(frozen=True)
class TaskReplayPage:
    events: list[dict]
    next_cursor: int
    run_status: str
    done: bool
    requested_cursor: int = 0
    cursor_reset: bool = False
    ok: bool = True
    error: Any = None

    @property
    def status(self) -> str:
        return self.run_status

    @property
    def first_cursor(self) -> int:
        return max(0, int(self.next_cursor) - len(self.events))

    @property
    def frames(self) -> list[tuple[int, dict]]:
        seqs = _tail_call(
            'task_replay.page_frames_sequences',
            {
                'seqs': [
                    e.get(TASK_REPLAY_EVENT_SEQUENCE_FIELD) if isinstance(e, dict) else None
                    for e in self.events
                ],
                'next_cursor': int(self.next_cursor),
            },
            sanitize=True,
            strict=False,
        )
        return list(zip(seqs, self.events))

    def payload(self, extras: dict | None = None) -> dict:
        out = _tail_call(
            'task_replay.page_payload',
            {
                'events': [],
                'next_cursor': int(self.next_cursor),
                'run_status': self.run_status,
                'done': self.done,
                'requested_cursor': int(self.requested_cursor),
                'cursor_reset': self.cursor_reset,
                'ok': self.ok,
                'error': self.error,
                'extras': extras,
            },
            sanitize=True,
            strict=False,
        )
        if not (extras and TASK_REPLAY_EVENTS_FIELD in extras):
            out[TASK_REPLAY_EVENTS_FIELD] = self.events
        return out


def project_bounded_replay_payload(
    payload: dict,
    *,
    max_events: int = TASK_REPLAY_HTTP_PAGE_MAX_EVENTS,
    max_event_bytes: int = TASK_REPLAY_HTTP_PAGE_MAX_EVENT_BYTES,
) -> dict:
    if not isinstance(payload, dict):
        raise TypeError('replay payload must be a dict')
    return _tail_call(
        'task_replay.project_bounded_replay_payload',
        {'payload': payload, 'max_events': int(max_events), 'max_event_bytes': int(max_event_bytes)},
        sanitize=True,
        strict=False,
    )


def _page_from_window_result(snapshot: list | tuple, win: dict, omitted_sequence: int | None) -> TaskReplayPage:
    start, end = int(win['start']), int(win['end'])
    events = list(snapshot[start:end]) if type(snapshot) is tuple else snapshot[start:end]
    if omitted_sequence is not None:
        events = [event for event in events if event.get('seq') != omitted_sequence]
    return TaskReplayPage(
        events=events,
        next_cursor=int(win['next_cursor']),
        run_status=win['run_status'],
        done=bool(win['done']),
        requested_cursor=int(win['requested_cursor']),
        cursor_reset=bool(win['cursor_reset']),
    )


def _memory_replay_page_from_window(
    snapshot: list | tuple,
    cursor: Any,
    *,
    status: str,
    done: bool,
    base_cursor: int = 0,
    visible_cursor: int | None = None,
    omitted_sequence: int | None = None,
) -> TaskReplayPage:
    win = _tail_call(
        'task_replay.compute_replay_window',
        {
            'snapshot_len': len(snapshot),
            'cursor': cursor,
            'base_cursor': base_cursor,
            'visible_cursor': visible_cursor,
            'status': status,
            'done': done,
        },
        sanitize=True,
        strict=False,
    )
    return _page_from_window_result(snapshot, win, omitted_sequence)


def memory_replay_page(
    events: Iterable[dict],
    cursor: Any,
    *,
    status: str,
    done: bool,
    base_cursor: int = 0,
    visible_cursor: int | None = None,
    omitted_sequence: int | None = None,
) -> TaskReplayPage:
    return _memory_replay_page_from_window(
        list(events), cursor, status=status, done=done, base_cursor=base_cursor,
        visible_cursor=visible_cursor, omitted_sequence=omitted_sequence)


def _events_meta(task: dict, snapshot: list | tuple) -> dict:
    first_seq = (
        snapshot[0].get(TASK_REPLAY_EVENT_SEQUENCE_FIELD)
        if snapshot and isinstance(snapshot[0], dict) else None
    )
    return {
        'first_seq': first_seq,
        'snapshot_len': len(snapshot),
        'event_base_seq': task.get('_eventBaseSeq'),
        'event_next_seq': task.get('_eventNextSeq'),
    }


def task_event_base_cursor(task: dict, events: Iterable[dict] | None = None) -> int:
    source = (task.get('events') or []) if events is None else events
    snapshot = source if isinstance(source, (list, tuple)) else list(source)
    return int(_tail_call('task_replay.event_base_cursor', _events_meta(task, snapshot), sanitize=True, strict=False))


def task_memory_replay_page(task: dict, cursor: Any) -> TaskReplayPage:
    lock = task.get('events_lock')
    with (lock if lock is not None else nullcontext()):
        raw_events = task.get('events') or []
        snapshot = raw_events if (lock is not None and type(raw_events) in (list, tuple)) else list(raw_events)
        win = _tail_call(
            'task_replay.task_memory_window',
            {
                **_events_meta(task, snapshot),
                'status': task.get('status'),
                'visible_cursor': task.get('_eventVisibilityCursor'),
                'delivery_revoked': bool(task.get('_eventDeliveryRevoked')),
                'terminal_persistence_pending': bool(task.get('_terminalPersistencePending')),
                'cursor': cursor,
            },
            sanitize=True,
            strict=False,
        )
        return _page_from_window_result(snapshot, win, task.get('_eventVisibilityOmittedSequence'))


def public_task_view(task: dict) -> dict:
    cfg = task.get('config')
    events_meta = None
    if 'events' in task:
        lock = task.get('events_lock')
        with (lock if lock is not None else nullcontext()):
            raw = task.get('events')
            retained = raw if isinstance(raw, (list, tuple)) else []
            events_meta = _events_meta(task, retained)
    plan = _tail_call(
        'task_replay.public_task_view_plan',
        {
            'keys': [str(k) for k in task.keys()],
            'config_keys': [str(k) for k in cfg.keys()] if isinstance(cfg, dict) else None,
            'has_messages': 'messages' in task,
            'messages_len': len(task['messages']) if isinstance(task.get('messages'), list) else 0,
            'has_events': 'events' in task,
            'events_meta': events_meta,
        },
        sanitize=True,
        strict=False,
    )
    out = {k: task[k] for k in plan['keep_keys'] if k in task}
    if plan['config_keep_keys'] is not None:
        keep_cfg = set(plan['config_keep_keys'])
        out['config'] = {ck: cv for ck, cv in cfg.items() if str(ck) in keep_cfg}
    elif 'config' in task:
        out['config'] = cfg
    if plan['msg_count'] is not None:
        out['msg_count'] = plan['msg_count']
    if plan['event_replay'] is not None:
        out['event_replay'] = plan['event_replay']
    return out


def sse_last_event_id_to_cursor(value: Any) -> int | None:
    return _tail_call('task_replay.sse_last_event_id_to_cursor', {'value': value}, sanitize=True, strict=False)


def sse_resume_serviceable(last_event_id: Any, *, base_cursor: int, next_cursor: int) -> bool:
    return bool(_tail_call(
        'task_replay.sse_resume_serviceable',
        {'last_event_id': last_event_id, 'base_cursor': int(base_cursor), 'next_cursor': int(next_cursor)},
        sanitize=True,
        strict=False,
    ))


def missing_replay_page(cursor: Any, *, error: Any = TASK_REPLAY_NOT_FOUND) -> TaskReplayPage:
    requested = safe_replay_cursor(cursor)
    return TaskReplayPage(
        events=[], next_cursor=requested, run_status='', done=True,
        requested_cursor=requested, ok=False, error=error,
    )


def task_replay_http_status(payload: Any) -> int:
    is_dict = isinstance(payload, dict)
    return int(_tail_call(
        'task_replay.http_status',
        {'is_dict': is_dict, 'ok': payload.get('ok') if is_dict else None, 'error': payload.get('error') if is_dict else None},
        sanitize=True,
        strict=False,
    ))


def task_terminal_event_type(status: Any) -> str:
    return str(_tail_call('task_replay.terminal_event_type', {'status': status}, sanitize=True, strict=False))


def task_replay_contract() -> dict:
    return _tail_call('task_replay.contract', {})


def task_replay_contract_schema() -> dict:
    from lib.orchestration.contract_schema import contract_snapshot_schema
    return contract_snapshot_schema(task_replay_contract())


def task_replay_cursor_schema() -> dict:
    return _tail_call('task_replay.cursor_schema', {})


def task_replay_event_schema() -> dict:
    from lib.orchestration.events import runtime_event_contract
    event_contract = runtime_event_contract()
    return _tail_call(
        'task_replay.event_schema',
        {'event_types': list(event_contract['types']), 'event_schema': event_contract['schema']},
        sanitize=True,
        strict=False,
    )


def task_replay_response_schema(
    *,
    missing: bool = False,
    snapshot_schema: dict | None = None,
    extra_properties: dict | None = None,
    extra_required: tuple[str, ...] = (),
    message_required: bool = False,
) -> dict:
    from lib.orchestration.events import runtime_event_contract
    from lib.orchestration.run_status import run_status_contract
    event_contract = runtime_event_contract()
    return _tail_call(
        'task_replay.response_schema',
        {
            'missing': bool(missing),
            'live': False,
            'run_statuses': list(run_status_contract()['statuses']),
            'event_types': list(event_contract['types']),
            'event_schema': event_contract['schema'],
            'snapshot_schema': snapshot_schema,
            'extra_properties': extra_properties,
            'extra_required': list(extra_required),
            'message_required': bool(message_required),
        },
        sanitize=True,
        strict=False,
    )


def live_task_replay_response_schema(*, missing: bool = False) -> dict:
    from lib.orchestration.events import runtime_event_contract
    from lib.orchestration.run_status import run_status_contract
    event_contract = runtime_event_contract()
    return _tail_call(
        'task_replay.response_schema',
        {
            'missing': bool(missing),
            'live': not missing,
            'run_statuses': list(run_status_contract()['statuses']),
            'event_types': list(event_contract['types']),
            'event_schema': event_contract['schema'],
        },
        sanitize=True,
        strict=False,
    )


__all__ = [
    'TASK_REPLAY_FORMAT', 'TASK_REPLAY_NOT_FOUND',
    'TASK_REPLAY_EVENT_TYPE_FIELD', 'TASK_REPLAY_EVENT_SEQUENCE_FIELD',
    'TASK_REPLAY_EVENTS_FIELD', 'TASK_REPLAY_EVENT_REQUIRED_FIELDS',
    'TASK_REPLAY_UNKNOWN_EVENT_TYPES', 'TASK_REPLAY_TERMINAL_EVENT_TYPES',
    'TASK_REPLAY_TERMINAL_STATUSES', 'TaskReplayPage',
    'TASK_REPLAY_STATUS_FIELD', 'TASK_REPLAY_NEXT_CURSOR_FIELD',
    'TASK_REPLAY_TERMINAL_FIELD', 'TASK_REPLAY_CURSOR_FIELD',
    'TASK_REPLAY_CAUGHT_UP_FIELD', 'TASK_REPLAY_CURSOR_REQUESTED_FIELD',
    'TASK_REPLAY_CURSOR_NEXT_FIELD', 'TASK_REPLAY_CURSOR_RESET_FIELD',
    'TASK_REPLAY_PAGE_FIELDS', 'TASK_REPLAY_QUERY_FIELD',
    'TASK_REPLAY_QUERY_MINIMUM', 'TASK_REPLAY_QUERY_DEFAULT',
    'safe_replay_cursor', 'memory_replay_page', 'missing_replay_page',
    'task_event_base_cursor', 'task_memory_replay_page', 'public_task_view',
    'sse_last_event_id_to_cursor', 'sse_resume_serviceable',
    'task_replay_http_status', 'task_terminal_event_type',
    'task_replay_request_contract', 'task_replay_contract',
    'task_replay_contract_schema', 'task_replay_cursor_schema',
    'task_replay_event_schema', 'task_replay_response_schema',
    'live_task_replay_response_schema',
]
