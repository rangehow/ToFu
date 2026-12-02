"""Request Inspector — server-authoritative per-task request fold (single-path Rust).

Thin Python storage/cache shell around pure-Rust `tofu-tasks-core`
`request_inspector.*` domain engine.
"""

from __future__ import annotations

import sys
import threading
import weakref

from lib.log import get_logger, task_log_tag
from lib.orchestration.message_compat import is_flow_event_type
from lib.task_replay.generated_request_inspector_projection import PROJECTION as _LIST_PROJECTION
from lib.tasks_pkg._core_rust_bridge import call as _rust_call
from lib.tasks_pkg.snapshot_delta import DELTA_MARKER, shared_prefix_len

logger = get_logger(__name__)

_SNAPSHOT = 'messages_snapshot'
_ROUND_USAGE = 'round_usage'
_WIRE_PROJECTION = 'tool_wire_projection'

_EVENTS_CACHE: dict[tuple, tuple] = {}
_EVENTS_CACHE_LOCK = threading.RLock()
_EVENTS_CACHE_TTL_S = 3.0
_EVENTS_CACHE_TTL_SETTLED_S = 300.0
_EVENTS_CACHE_MAX = 16

_HISTORY_SLICE_EVENTS = 20_000
_HISTORY_SLICE_BYTES = 16 * 1024 * 1024
_HISTORY_SLICE_SECONDS = 2.0

_TERMINAL_TASK_STATUSES = frozenset({
    'done', 'completed', 'complete', 'success', 'error', 'failed', 'failure',
    'aborted', 'interrupted', 'cancelled', 'canceled', 'stopped',
})
_FOLD_CHILD_MERGE_MAX = 32
_WIRE_FEED_TASK_LIMIT = 100
_WIRE_FEED_MESSAGE_CAP = 2000


class RequestInspectorReadError(RuntimeError):
    """The event authority failed; absence of a round was not established."""


class _InspectorEventRows(list):
    """Event prefix and its read-bound witness share one cache identity."""

    def __init__(self, rows=(), *, read_bound=None):
        super().__init__(rows)
        self.read_bound = read_bound


def _event_read_bound(events, task_id):
    bound = getattr(events, 'read_bound', None)
    return dict(bound, taskId=task_id) if bound else None


class _SnapshotEventReplay:
    """Compact verified snapshots bound to one immutable event read."""

    def __init__(self, events):
        from lib.tasks_pkg.snapshot_delta import SnapshotReplayIndex
        self.events = events
        self.index = SnapshotReplayIndex(events)

    def event_rows(self, positions=None):
        return _InspectorEventRows(
            (
                dict(row, payload=self.index.payload(position))
                if position in self.index.records else row
                for position, row in enumerate(self.events)
                if row.get('type') != _SNAPSHOT or positions is None or position in positions
            ),
            read_bound=getattr(self.events, 'read_bound', None),
        )

    def cache_components(self):
        return (self.events, self.index)


class _HistoryReadPending:
    """Only a weak busy witness stays cached while a worker grows its replay."""

    def __init__(self, scan):
        self.reference = weakref.ref(scan)

    def busy(self):
        scan = self.reference()
        return scan is not None and scan.lock.locked()

    def cache_components(self):
        return (self.reference,)


def _cache_budget_bytes():
    from runtime_guards import resolve_resource_budget
    return resolve_resource_budget(
        'TOFU_TASK_INSPECTOR_CACHE_MAX_MIB', minimum=4, maximum=65536,
    ) * 1024 * 1024


def _retained_bytes(value, maximum):
    from lib.tasks_pkg.request_inspector_history import SnapshotHistoryRead
    from lib.tasks_pkg.snapshot_delta import SnapshotReplayState, _MessagePrefix

    pending = [value]
    seen = set()
    total = 0
    while pending:
        current = pending.pop()
        identity = id(current)
        if identity in seen:
            continue
        seen.add(identity)
        total += sys.getsizeof(current)
        if isinstance(current, dict):
            pending.extend(current.keys())
            pending.extend(current.values())
        elif isinstance(current, (tuple, list, set, frozenset)):
            pending.extend(current)
            if isinstance(current, _InspectorEventRows):
                pending.append(current.read_bound)
        elif isinstance(current, (
            _SnapshotEventReplay, SnapshotReplayState, SnapshotHistoryRead,
            _HistoryReadPending, _MessagePrefix,
        )):
            pending.extend(current.cache_components())
            if isinstance(current, _MessagePrefix) and current.hasher is not None:
                total += 256
        if total > maximum:
            return maximum + 1
    return total


def _cache_store(key, value, now, ttl, *, source=None):
    budget = _cache_budget_bytes()
    size = _retained_bytes(value, budget)
    with _EVENTS_CACHE_LOCK:
        for old_key, entry in list(_EVENTS_CACHE.items()):
            if (
                now - entry[0] >= entry[3]
                and not (isinstance(entry[1], _HistoryReadPending) and entry[1].busy())
            ):
                _EVENTS_CACHE.pop(old_key, None)
        if size > budget:
            return
        if source is not None and _EVENTS_CACHE.get(source[0]) is not source[1]:
            return
        _EVENTS_CACHE.pop(key, None)
        while _EVENTS_CACHE and (
            len(_EVENTS_CACHE) >= _EVENTS_CACHE_MAX
            or sum(entry[4] for entry in _EVENTS_CACHE.values()) + size > budget
        ):
            eligible = [
                item for item, retained in _EVENTS_CACHE.items()
                if not (isinstance(retained[1], _HistoryReadPending) and retained[1].busy())
            ]
            if not eligible:
                return
            oldest = min(eligible, key=lambda item: _EVENTS_CACHE[item][0])
            _EVENTS_CACHE.pop(oldest)
        entry = (now, value, True, ttl, size)
        _EVENTS_CACHE[key] = entry
        return entry


def _read_events(task_id: str, rebuild: bool = True, *, payload_projection='full') -> tuple[list, bool]:
    if not task_id:
        return [], True
    if payload_projection not in ('full', _LIST_PROJECTION) or (rebuild and payload_projection != 'full'):
        raise ValueError('Snapshot reconstruction requires the full event payload')
    if rebuild:
        replay, ok = _read_snapshot_replay(task_id)
        return (replay.event_rows(), True) if ok else ([], False)
    import time
    now = time.time()
    key = (task_id, False if payload_projection == 'full' else payload_projection)
    with _EVENTS_CACHE_LOCK:
        hit = _EVENTS_CACHE.get(key)
        if hit is not None and now - hit[0] < hit[3]:
            return hit[1], hit[2]
        if payload_projection != 'full':
            raw = _EVENTS_CACHE.get((task_id, False))
            if raw is not None and now - raw[0] < raw[3]:
                return raw[1], raw[2]
        derived = _EVENTS_CACHE.get((task_id, True))
        if (
            derived and now - derived[0] < derived[3]
            and isinstance(derived[1], _SnapshotEventReplay)
        ):
            return derived[1].events, True
    ttl = _EVENTS_CACHE_TTL_S if _task_may_append(task_id) else _EVENTS_CACHE_TTL_SETTLED_S
    reading = (task_id, 'reading', payload_projection)
    witness = _cache_store(reading, object(), now, ttl)
    try:
        options = {} if payload_projection == 'full' else {'payload_projection': payload_projection}
        rows, ok = _read_events_uncached(task_id, rebuild=False, **options)
        if not ok:
            return [], False
        if witness is not None:
            stored_key = (
                (task_id, False)
                if payload_projection != 'full' and all(
                    row['type'] != _SNAPSHOT or DELTA_MARKER not in row['payload']
                    for row in rows
                )
                else key
            )
            _cache_store(stored_key, rows, now, ttl, source=(reading, witness))
        return rows, True
    finally:
        with _EVENTS_CACHE_LOCK:
            if _EVENTS_CACHE.get(reading) is witness:
                _EVENTS_CACHE.pop(reading, None)


def _read_snapshot_replay(task_id, *, source_events=None):
    events, ok = (
        (source_events, True)
        if source_events is not None
        else _read_events(task_id, rebuild=False)
    )
    if not ok:
        return None, False
    import time
    with _EVENTS_CACHE_LOCK:
        hit = _EVENTS_CACHE.get((task_id, True))
        if (
            hit and time.time() - hit[0] < hit[3]
            and isinstance(hit[1], _SnapshotEventReplay) and hit[1].events is events
        ):
            return hit[1], True
        base = _EVENTS_CACHE.get((task_id, False))
    try:
        replay = _SnapshotEventReplay(events)
    except Exception as exc:
        logger.warning(
            '[RequestInspector] snapshot index failed task=%s: %s',
            task_log_tag(task_id),
            exc,
        )
        return None, False
    if base is not None and base[1] is events:
        _cache_store((task_id, True), replay, base[0], base[3], source=((task_id, False), base))
    return replay, True


def _read_snapshot_events(task_id, *, rounds=None, turn='', kind=None, last=False):
    events, ok = _read_events(task_id, rebuild=False)
    if not ok:
        return [], False
    if getattr(events, 'read_bound', None):
        selected, complete = _read_long_snapshot_events(
            task_id, rounds=rounds, turn=turn, kind=kind, last=last,
        )
        return (selected, True) if complete else (events, False)
    replay, ok = _read_snapshot_replay(task_id, source_events=events)
    if not ok:
        return [], False
    meta_rows = [
        {
            'type': row.get('type'),
            'payload': {
                'kind': row['payload'].get('kind'),
                'roundNum': row['payload'].get('roundNum'),
                'turn': row['payload'].get('turn'),
                'label': row['payload'].get('label'),
            } if row.get('type') == _SNAPSHOT and isinstance(row.get('payload'), dict) else {},
            '_resolvedKind': (
                _snapshot_kind(row['payload'])
                if row.get('type') == _SNAPSHOT and isinstance(row.get('payload'), dict) else ''
            ),
        }
        for row in replay.events
    ]
    positions = set(_rust_call(
        'request_inspector.select_snapshot_positions',
        {
            'events': meta_rows,
            'rounds': sorted(rounds) if rounds is not None else None,
            'turn': turn or '',
            'kind': kind,
            'last': bool(last),
        },
        sanitize=True,
    ))
    return replay.event_rows(positions), True


def _read_long_snapshot_events(task_id, *, rounds, turn, kind, last):
    import time
    from lib.storage import get_storage_client
    from lib.tasks_pkg.request_inspector_history import SnapshotHistoryRead, read_source_guard

    key = (
        task_id, 'history',
        tuple(sorted(rounds)) if rounds is not None else None,
        turn, kind, last,
    )
    scan = None
    entry = None
    acquired = False
    try:
        client = get_storage_client()
        guard = read_source_guard(client, task_id)
        now = time.time()
        ttl = _EVENTS_CACHE_TTL_S if _task_may_append(task_id) else _EVENTS_CACHE_TTL_SETTLED_S
        with _EVENTS_CACHE_LOCK:
            entry = _EVENTS_CACHE.get(key)
            if entry is not None and isinstance(entry[1], _HistoryReadPending):
                current = entry[1].reference()
                if current is not None and current.guard == guard and entry[1].busy():
                    return [], False
            if (
                entry is not None and now - entry[0] < entry[3]
                and isinstance(entry[1], SnapshotHistoryRead)
                and entry[1].guard == guard
            ):
                scan = entry[1]
            if scan is None:
                scan = SnapshotHistoryRead(
                    task_id, guard, rounds=rounds, turn=turn, kind=kind, last=last,
                )
            acquired = scan.lock.acquire(blocking=False)
            if not acquired:
                return [], False
            entry = _cache_store(key, _HistoryReadPending(scan), now, ttl)
            if entry is None:
                return [], False
        complete = scan.advance(
            client, kind_of=_snapshot_kind, measure=_retained_bytes,
            work_budget=_cache_budget_bytes(), event_budget=_HISTORY_SLICE_EVENTS,
            byte_budget=_HISTORY_SLICE_BYTES,
            deadline=time.monotonic() + _HISTORY_SLICE_SECONDS,
        )
        if read_source_guard(client, task_id) != guard:
            raise ValueError('Event source changed during snapshot replay')
        if complete:
            scan.index.finish()
        if entry is not None:
            _cache_store(key, scan, time.time(), ttl, source=(key, entry))
        return (scan.event_rows(), True) if complete else ([], False)
    except Exception as exc:
        with _EVENTS_CACHE_LOCK:
            current = _EVENTS_CACHE.get(key)
            if (
                current is not None and isinstance(current[1], _HistoryReadPending)
                and current[1].reference() is scan
            ):
                _EVENTS_CACHE.pop(key, None)
        logger.warning(
            '[RequestInspector] long snapshot read failed task=%s: %s',
            task_log_tag(task_id),
            exc,
        )
        return [], False
    finally:
        if acquired:
            scan.lock.release()
        with _EVENTS_CACHE_LOCK:
            current = _EVENTS_CACHE.get(key)
            if current is not None and current is entry and isinstance(current[1], _HistoryReadPending):
                _EVENTS_CACHE.pop(key, None)


def _task_may_append(task_id: str) -> bool:
    try:
        from lib.tasks_pkg.manager.runtime import chat_task_runtime
        rec = chat_task_runtime.get(task_id)
    except Exception as exc:
        logger.debug(
            '[RequestInspector] task liveness probe failed task=%s (choosing live TTL): %s',
            task_id, exc,
        )
        return True
    if rec is None:
        return False
    status = str(rec.get('status') or '').lower()
    if not status:
        return True
    return status not in _TERMINAL_TASK_STATUSES


def invalidate_task_cache(task_id: str) -> None:
    if task_id:
        with _EVENTS_CACHE_LOCK:
            for key in list(_EVENTS_CACHE):
                if key[0] == task_id:
                    _EVENTS_CACHE.pop(key, None)


def _read_events_uncached(task_id: str, *, rebuild: bool, payload_projection='full') -> tuple[list, bool]:
    try:
        from lib.orchestration.message_compat import FLOW_EVENT_PREFIXES
        from lib.storage import get_storage_client
        from lib.task_replay.task_event_contract import STRUCTURAL_EVENT_TYPES
        from lib.tasks_pkg.request_inspector_history import is_event_page_size_error

        structural = _InspectorEventRows()
        after = -1
        scanned = 0
        page_limit = 1000
        client = get_storage_client()
        type_filter = {
            'types': sorted(STRUCTURAL_EVENT_TYPES),
            'type_prefixes': list(FLOW_EVENT_PREFIXES),
        }
        if payload_projection != 'full':
            type_filter['payload_projection'] = payload_projection
        while True:
            try:
                rows = client.query(
                    'event.list',
                    {
                        'task_id': task_id,
                        'after_sequence': after,
                        'limit': page_limit,
                        **type_filter,
                    },
                ) or []
            except Exception as exc:
                if is_event_page_size_error(exc) and page_limit > 1:
                    page_limit = max(1, page_limit // 2)
                    continue
                raise
            if not rows:
                break
            scanned += len(rows)
            for row in rows:
                sequence = int(row.get('sequence', 0))
                if sequence <= after:
                    raise ValueError('event cursor did not advance')
                after = sequence
                payload = row.get('event') or {}
                event_type = payload.get('type') or ''
                if event_type not in STRUCTURAL_EVENT_TYPES and not is_flow_event_type(event_type):
                    continue
                structural.append({
                    'event_id': int(row.get('sequence', 0)),
                    'type': event_type,
                    'payload': payload,
                    'ts_ms': int(row.get('created_at_ms') or 0),
                })
            if len(rows) < page_limit:
                break
            if len(structural) >= 10_000 or scanned >= 200_000:
                more = client.query(
                    'event.list',
                    {'task_id': task_id, 'after_sequence': after, 'limit': 1, **type_filter},
                ) or []
                if more:
                    if int(more[0].get('sequence', 0)) <= after:
                        raise ValueError('event lookahead cursor did not advance')
                    structural.read_bound = {
                        'reason': 'event-limit' if len(structural) >= 10_000 else 'scan-limit',
                        'afterSequence': after,
                        'structuralCount': len(structural),
                        'scannedCount': scanned,
                    }
                break
        if rebuild:
            structural = _rebuild_snapshot_rows(structural)
        return structural, True
    except Exception as e:
        logger.warning(
            '[RequestInspector] Sidecar event read failed task=%s: %s',
            task_log_tag(task_id), e,
        )
        return [], False


def _rebuild_snapshot_rows(rows: list) -> list:
    snap_idx = [
        i for i, r in enumerate(rows)
        if r.get('type') == _SNAPSHOT or (
            r.get('type') == _WIRE_PROJECTION
            and isinstance((r.get('payload') or {}).get('contextLineage'), dict)
        )
    ]
    if not snap_idx:
        return rows
    try:
        from lib.tasks_pkg.snapshot_delta import rebuild_snapshots
        rebuilt = rebuild_snapshots([rows[i] for i in snap_idx])
    except Exception as e:
        logger.warning(
            '[RequestInspector] snapshot rebuild failed (serving rows as stored): %s', e,
        )
        return rows
    for i, payload in zip(snap_idx, rebuilt):
        rows[i] = dict(rows[i], payload=payload)
    return rows


def _snapshot_kind(payload: dict) -> str:
    kind = payload.get('kind')
    if kind in ('request', 'state'):
        return kind
    return _rust_call('request_inspector.snapshot_kind', {'payload': payload}, sanitize=True)


def _snapshot_message_count(payload: dict) -> int:
    return int(_rust_call(
        'request_inspector.snapshot_message_count', {'payload': payload}, sanitize=True,
    ))


def _snapshot_tools_count(payload: dict) -> int:
    return int(_rust_call(
        'request_inspector.snapshot_tools_count', {'payload': payload}, sanitize=True,
    ))


def _snapshot_tail(payload: dict, full_prev: dict) -> list:
    if DELTA_MARKER in payload:
        return [m for m in (payload.get('newMessages') or []) if isinstance(m, dict)]
    messages = payload.get('messages')
    if not isinstance(messages, list):
        return []
    turn = payload.get('turn') or ''
    prev = full_prev.get(turn)
    k = shared_prefix_len(prev, messages) if prev is not None else 0
    full_prev[turn] = messages
    return [m for m in messages[k:] if isinstance(m, dict)]


def _tool_call_names(messages: list) -> list:
    return _rust_call(
        'request_inspector.tool_call_names', {'messages': messages}, sanitize=True,
    )


def _called_in_round(payload: dict, kind: str) -> int | None:
    return _rust_call(
        'request_inspector.called_in_round',
        {'payload': payload, 'kind': kind},
        sanitize=True,
    )


def _child_snapshot_sources(task_id: str) -> tuple[list, bool, bool]:
    if (not task_id) or ('#agent:' in task_id):
        return ([], True, False)
    try:
        from lib.storage import get_storage_client
        summary = get_storage_client().query(
            'event.inspector_summary', {'task_ids': [task_id]}, deadline=30,
        ) or {}
    except Exception as e:
        logger.warning('[RequestInspector] child discovery failed task=%s: %s', task_log_tag(task_id), e)
        return [], False, False
    res = _rust_call('lifecycle_and_delivery.inspector_child_sources', {
        'task_id': task_id,
        'summary_records': list(summary.get('records') or []),
        'max_children': _FOLD_CHILD_MERGE_MAX,
    }, sanitize=True)
    return (res['child_ids'], True, bool(res['truncated']))


def inspector_child_belongs_to_parent(child_task_id: str, parent_task_id: str) -> bool:
    if not isinstance(child_task_id, str) or not isinstance(parent_task_id, str):
        return False
    syntax = _rust_call('lifecycle_and_delivery.inspector_child_belongs', {
        'child_task_id': child_task_id, 'parent_task_id': parent_task_id, 'summary_records': None,
    })
    if not syntax['valid_syntax']:
        return False
    try:
        from lib.storage import get_storage_client
        summary = get_storage_client().query(
            'event.inspector_summary', {'task_ids': [parent_task_id]}, deadline=30,
        ) or {}
    except Exception as e:
        logger.warning('[RequestInspector] child authorization failed task=%s: %s', task_log_tag(child_task_id), e)
        return False
    return bool(_rust_call('lifecycle_and_delivery.inspector_child_belongs', {
        'child_task_id': child_task_id,
        'parent_task_id': parent_task_id,
        'summary_records': list(summary.get('records') or []),
    }, sanitize=True)['belongs'])


def _wire_projection_payload(payload: dict) -> dict:
    return _rust_call(
        'request_inspector.wire_projection_payload', {'payload': payload}, sanitize=True,
    )


def _join_attempt_wire(attempts: list, projections: list) -> None:
    updated = _rust_call(
        'request_inspector.join_attempt_wire',
        {'attempts': attempts, 'projections': projections},
        sanitize=True,
    )
    attempts[:] = updated


def _fold_event_rows(events: list) -> tuple[list, bool]:
    tagged = [
        (
            {**e, '_resolvedKind': _snapshot_kind(e['payload'])}
            if e.get('type') == _SNAPSHOT and isinstance(e.get('payload'), dict)
            else e
        )
        for e in events
    ]
    res = _rust_call('request_inspector.fold_event_rows', {'events': tagged}, sanitize=True)
    return res['requests'], bool(res['flow_seen'])


def fold_request_log(task_id: str) -> dict:
    events, read_ok = _read_events(task_id, rebuild=False, payload_projection=_LIST_PROJECTION)
    read_bounds = [_event_read_bound(events, task_id)]
    requests, flow_seen = _fold_event_rows(events)
    events_available = bool(events)
    child_ids, discovery_ok, child_limit_reached = _child_snapshot_sources(task_id)
    read_ok = read_ok and discovery_ok
    child_batches = []
    for child_id in child_ids:
        child_events, child_ok = _read_events(child_id, rebuild=False, payload_projection=_LIST_PROJECTION)
        read_bounds.append(_event_read_bound(child_events, child_id))
        read_ok = read_ok and child_ok
        events_available = events_available or bool(child_events)
        child_requests, child_flow = _fold_event_rows(child_events)
        flow_seen = flow_seen or child_flow
        child_batches.append({'child_id': child_id, 'requests': child_requests})
    return _rust_call('lifecycle_and_delivery.inspector_assemble_fold_log', {
        'task_id': task_id,
        'requests': requests,
        'child_batches': child_batches,
        'events_available': events_available,
        'read_ok': read_ok,
        'read_bounds': read_bounds,
        'child_limit_reached': child_limit_reached,
        'flow_seen': flow_seen,
    }, sanitize=True)


def _latest_snapshot(events: list, round_num, turn: str, kind: str):
    best = None
    for e in events:
        p = e['payload']
        if e['type'] != _SNAPSHOT or _snapshot_kind(p) != kind:
            continue
        if str(p.get('roundNum')) != str(round_num):
            continue
        if turn and (p.get('turn') or '') != turn:
            continue
        best = (e, p)
    return best


def get_request_payload(
    task_id: str,
    round_num,
    turn: str = '',
    kind: str = 'request',
    user_id: int | None = None,
    fold: bool = False,
) -> dict | None:
    if kind not in ('request', 'state'):
        return None
    rounds = {str(round_num)}
    if fold:
        try:
            previous = int(round_num) - 1
            if previous >= 1:
                rounds.add(str(previous))
        except (TypeError, ValueError):
            pass
    events, read_ok = _read_snapshot_events(task_id, rounds=rounds, turn=turn, kind=kind)
    if not read_ok:
        raise RequestInspectorReadError('round event read failed')
    tagged = [
        (
            {**e, '_resolvedKind': _snapshot_kind(e['payload'])}
            if e.get('type') == _SNAPSHOT and isinstance(e.get('payload'), dict)
            else e
        )
        for e in events
    ]
    out = _rust_call(
        'request_inspector.build_request_payload',
        {
            'task_id': task_id,
            'round_num': round_num,
            'turn': turn or '',
            'kind': kind,
            'events': tagged,
            'fold': bool(fold),
        },
        sanitize=True,
    )
    if out is None:
        return None
    if user_id is not None and kind == 'request':
        try:
            from lib.storage import get_storage_client
            archives = get_storage_client().query(
                'raw_archive.list',
                {
                    'user_id': int(user_id),
                    'task_id': task_id,
                    'round_num': int(round_num),
                    'limit': 32,
                },
                deadline=30,
            ) or {}
            out['rawArchives'] = list(archives.get('archives') or [])
        except (TypeError, ValueError, OverflowError):
            out['rawArchives'] = []
        except Exception as exc:
            logger.warning(
                '[RequestInspector] raw archive list failed task=%s round=%s: %s',
                task_log_tag(task_id), round_num, exc,
            )
            out['rawArchives'] = []
    return out


def get_raw_archive_chunk(
    task_id: str,
    archive_id: str,
    part: str,
    *,
    user_id: int,
    offset: int = 0,
    limit: int = 256 * 1024,
) -> dict:
    from lib.storage import get_storage_client
    offset = max(0, int(offset))
    result = get_storage_client().query(
        'raw_archive.read',
        {
            'user_id': int(user_id),
            'task_id': task_id,
            'archive_id': archive_id,
            'part': part,
            'offset': offset,
            'limit': max(1, min(1024 * 1024, int(limit))),
        },
        deadline=30,
    )
    if isinstance(result, dict):
        return {**result, 'archiveId': archive_id, 'state': 'retained'}
    return {
        'archive': None,
        'archiveId': archive_id,
        'part': part,
        'state': 'expired',
        'offset': offset,
        'nextOffset': offset,
        'hasMore': False,
        'availableBytes': 0,
        'dataBase64': '',
    }


def _wire_message_text(msg: dict) -> str:
    return _rust_call('request_inspector.wire_message_text', {'msg': msg}, sanitize=True)


def _wire_turn_preview(messages: list) -> str:
    return _rust_call(
        'request_inspector.wire_turn_preview', {'messages': messages}, sanitize=True,
    )


def _last_snapshot_payload(events: list) -> dict | None:
    return _rust_call(
        'request_inspector.last_snapshot_payload', {'events': events}, sanitize=True,
    )


def get_conv_inspector_wire(conv_id: str, *, user_id: int) -> dict:
    page = list_conv_tasks(conv_id, user_id=user_id, limit=_WIRE_FEED_TASK_LIMIT)
    grouped = _rust_call(
        'request_inspector.group_wire_turns',
        {'rows': page.get('tasks') or []},
        sanitize=True,
    )
    turn_entries: list[dict] = []
    for item in grouped:
        turn_id = item['turnId']
        auth = item['auth']
        entry: dict = {
            'turnId': turn_id,
            'taskId': auth['taskId'],
            'createdAt': auth.get('createdAt') or 0,
            'live': bool(auth.get('live')),
            'status': str(auth.get('status') or ''),
            'readError': bool(auth.get('readError', False)),
            'snapshotReadFailed': False,
            'readBound': None,
            'messages': None,
            'childDiscoveryFailed': False,
            'childLimit': False,
            'children': [],
        }
        if auth.get('hasEvents') or auth.get('live'):
            events, read_ok = _read_snapshot_events(auth['taskId'], last=True)
            entry['readBound'] = _event_read_bound(events, auth['taskId'])
            if not read_ok:
                entry['snapshotReadFailed'] = True
            else:
                snap = _last_snapshot_payload(events)
                if snap is not None:
                    entry['messages'] = snap['messages']
        if entry['messages']:
            child_ids, discovery_ok, child_limit = _child_snapshot_sources(auth['taskId'])
            entry['childDiscoveryFailed'] = not discovery_ok
            entry['childLimit'] = bool(child_limit)
            for child_id in child_ids:
                child_events, child_ok = _read_snapshot_events(child_id, last=True)
                child_rec: dict = {
                    'taskId': child_id,
                    'readBound': _event_read_bound(child_events, child_id),
                    'readFailed': not child_ok,
                    'messages': None,
                }
                if child_ok:
                    child_snap = _last_snapshot_payload(child_events)
                    if child_snap is not None:
                        child_rec['messages'] = child_snap['messages']
                entry['children'].append(child_rec)
        turn_entries.append(entry)
    return _rust_call(
        'request_inspector.fold_conv_wire_assemble',
        {
            'conv_id': conv_id,
            'page_read_error': bool(page.get('readError')),
            'page_has_more': bool(page.get('hasMore')),
            'turn_entries': turn_entries,
        },
        sanitize=True,
    )


def list_conv_tasks(
    conv_id: str,
    *,
    user_id: int,
    limit: int = 30,
    before: int | None = None,
) -> dict:
    limit = min(max(1, int(limit or 30)), 100)
    read_error = False
    live_tasks: list[dict] = []
    if before is None:
        try:
            from lib.tasks_pkg.manager.runtime import chat_task_runtime
            live_tasks = [
                {
                    'id': t['id'], 'status': t.get('status'),
                    'created_at': t.get('created_at', 0), 'turn_id': t.get('turn_id'),
                    'messages': t.get('messages') if isinstance(t.get('messages'), list) else None,
                }
                for t in chat_task_runtime.snapshot_owned(user_id=user_id)
                if t.get('convId') == conv_id
            ]
        except Exception as e:
            logger.debug('[RequestInspector] live registry read failed: %s', e)
            read_error = True
    durable_records: list[dict] = []
    durable_has_more = False
    try:
        from lib.storage import get_storage_client
        trace_payload = {'conversation_id': conv_id, 'user_id': user_id, 'limit': limit}
        if before is not None:
            trace_payload['before_created_at'] = int(before)
        trace_page = get_storage_client().query('turn.timing_trace.list', trace_payload, deadline=30) or {}
        durable_has_more = bool(trace_page.get('has_more'))
        durable_records = list(trace_page.get('records') or [])
    except Exception as e:
        logger.warning('[RequestInspector] durable attempt discovery failed for conv=%s: %s', conv_id or '', e)
        read_error = True

    fetch_limit = min(1000, max(limit * 4, limit + 1, 60))
    legacy_records: list[dict] = []
    try:
        from lib.storage import get_storage_client
        result = get_storage_client().query(
            'task_results.summary_list',
            {'conv_id': conv_id, 'limit': fetch_limit, 'user_id': user_id,
             'scan_limit': 10_000, 'order_by': 'created_at_desc'},
            deadline=30,
        ) or {}
        if result.get('capped'):
            logger.warning('[RequestInspector] task summary scan hit its 10000-row work cap for conv=%s', conv_id or '')
        legacy_records = list(result.get('records') or [])
    except Exception as e:
        logger.warning('[RequestInspector] task_results read failed for conv=%s: %s', conv_id or '', e)
        read_error = True

    merged = _rust_call('lifecycle_and_delivery.inspector_merge_conv_tasks', {
        'limit': limit, 'before': int(before) if before is not None else None,
        'live_tasks': live_tasks, 'durable_records': durable_records,
        'durable_has_more': durable_has_more, 'legacy_records': legacy_records,
        'fetch_limit': fetch_limit,
    }, sanitize=True)
    tasks = merged['tasks']
    summary_records: list[dict] = []
    if merged['parent_ids']:
        try:
            from lib.storage import get_storage_client
            summary = get_storage_client().query(
                'event.inspector_summary', {'task_ids': merged['parent_ids']}, deadline=30,
            ) or {}
            summary_records = list(summary.get('records') or [])
        except Exception as e:
            logger.warning('[RequestInspector] event summary read failed conv=%s: %s', conv_id or '', e)
            read_error = True
            for task in tasks:
                task['readError'] = True
    tasks = _rust_call(
        'request_inspector.merge_task_summary_records',
        {'tasks': tasks, 'summary_records': summary_records}, sanitize=True,
    )
    out: dict = {'convId': conv_id, 'tasks': tasks, 'hasMore': bool(merged['has_more'])}
    if read_error:
        out['readError'] = True
    return out


__all__ = [
    'fold_request_log',
    'get_conv_inspector_wire',
    'get_request_payload',
    'list_conv_tasks',
    'inspector_child_belongs_to_parent',
    'invalidate_task_cache',
]
