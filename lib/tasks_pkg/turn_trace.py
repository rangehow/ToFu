"""Turn trace — server-authoritative per-task timing fold (single-path Rust).

Thin Python storage/cache/logging shell around pure-Rust `tofu-tasks-core`
`turn_trace.*` domain engine.
"""

from __future__ import annotations

from collections.abc import Mapping
import time

from lib.agent_core.events import Phase  # noqa: F401
from lib.conversation_sync.settled_rows import settle
from lib.log import get_logger, task_log_tag
from lib.orchestration.message_compat import is_flow_event_type
from lib.tasks_pkg._core_rust_bridge import call as _rust_call
from lib.tasks_pkg.turn_trace_spans import (  # noqa: F401
    TraceSpanFold,
    _close,
    _safe_nonnegative_int,
    _safe_seconds_to_ms,
    _span,
)
from lib.turn_trace_contract import (  # noqa: F401
    CLIENT_OBSERVATION_KINDS,
    TOOL_EXECUTION_BUDGETS_MS as _TOOL_BUDGETS_MS,
    TRACE_CONTRACT_VERSION,
    TRACE_MAX_CLIENT_OBSERVATIONS,
    TRACE_MAX_COUNTER,
    TRACE_MAX_GAPS,
    TRACE_MAX_PERSISTED_BYTES,
    TRACE_MAX_SPANS,
    TRACE_MAX_STATUS_ENTRIES,
    _bounded_trace_rows,
    _bounded_trace_text,
    _sanitize_trace_value,
    append_client_trace_observation,
    compact_trace_document,
    merge_client_trace_evidence,
)

logger = get_logger(__name__)

_CONSTANTS = _rust_call('turn_trace.constants', {})

TRACE_SOURCES = frozenset({
    'event-log', 'live-projection', 'turn-snapshot', 'attempt-receipts',
})
_TASK_STATUS_HISTORY_KEY = '_timingStatusHistory'
_TASK_STATUS_DROPPED_KEY = '_timingStatusDroppedCount'
_TASK_STATUS_SEQUENCE_KEY = '_timingStatusSequence'
_TRACE_TERMINAL_TYPES = frozenset({'done', 'error', 'aborted', 'interrupted'})
_STATUS_CLEAR_TYPES = frozenset({'delta', *_TRACE_TERMINAL_TYPES})
_PHASE_TRACE_RULE: dict[str, str] = dict(_CONSTANTS['phase_trace_rule'])
_KIND_BUDGETS_MS: dict[str, int | None] = dict(_CONSTANTS['kind_budgets_ms'])
_STARTUP_STAGE_BY_DETAIL_KEY: dict[str, str] = dict(_CONSTANTS['startup_stage_by_detail_key'])
_TRACE_PAYLOAD_TYPES: frozenset[str] = frozenset({
    'round_start', 'round_end', 'phase',
    'tool_start', 'tool_progress', 'tool_result', 'tool_complete',
    'workspace_admission_wait',
    'compaction', 'compaction_done',
    'write_approval_request',
    'round_usage', 'retry_reset', 'model_fallback',
    'model_request_start', 'model_request_complete',
    'step_start', 'step_complete',
    'memory_prefetch',
    'done', 'error', 'aborted', 'interrupted',
})
_BUCKET_PRIORITY: tuple[tuple[str, str], ...] = tuple(
    (k, b) for k, b in _CONSTANTS['bucket_priority']
)
_WAIT_SPLIT_FIELDS: tuple[tuple[str, str], ...] = tuple(
    (k, f) for k, f in _CONSTANTS['wait_split_fields']
)
_ORCHESTRATION_SPLIT_FIELDS: tuple[tuple[str, str], ...] = tuple(
    (k, f) for k, f in _CONSTANTS['orchestration_split_fields']
)
_KIND_PRIORITY: tuple[tuple[str, str], ...] = tuple((kind, kind) for kind, _ in _BUCKET_PRIORITY)
_ROUND_AGGREGATE_COLUMNS: tuple[str, ...] = tuple(_CONSTANTS['round_aggregate_columns'])
_SPAN_OVERLAP_CLOSE_TYPES = frozenset({
    'phase', 'delta', 'tool_start', 'round_start', 'round_end',
    'model_request_start', 'compaction_done', 'step_start', 'step_complete',
    'done', 'error',
})

# ── Sidecar-authoritative row read ──

_TRACE_CACHE: dict[str, tuple] = {}
_TRACE_CACHE_TTL_S = 3.0
_TRACE_CACHE_MAX = 8


def invalidate_trace_cache(task_id: str) -> None:
    if task_id:
        _TRACE_CACHE.pop(task_id, None)


class TurnTraceEventReadError(RuntimeError):
    """The event authority failed; absence of trace events was not established."""


TRACE_COVERAGE_EVENT_READ_FAILED = 'event-read-failed'
_READ_FAILURE_DETAIL_MAX_CHARS = 400
TRACE_MAX_EVENT_ROWS = 200_000


class _TraceRows(list):
    """List-compatible read seam carrying honest bounded-read evidence."""
    truncated = False


def _read_trace_rows(task_id: str) -> list:
    if not task_id:
        return []
    now = time.monotonic()
    hit = _TRACE_CACHE.get(task_id)
    if hit is not None and (now - hit[0]) < _TRACE_CACHE_TTL_S:
        return hit[1]
    rows = _read_trace_rows_uncached(task_id)
    if len(_TRACE_CACHE) >= _TRACE_CACHE_MAX:
        try:
            oldest = min(_TRACE_CACHE.items(), key=lambda kv: kv[1][0])[0]
            _TRACE_CACHE.pop(oldest, None)
        except ValueError:
            _TRACE_CACHE.clear()
    _TRACE_CACHE[task_id] = (now, rows)
    return rows


def _read_trace_rows_uncached(task_id: str) -> list:
    try:
        from lib.storage import get_storage_client
        from lib.tasks_pkg.request_inspector_history import is_event_page_size_error

        out = _TraceRows()
        after = -1
        scanned = 0
        page_limit = 1000
        client = get_storage_client()
        while True:
            try:
                rows = client.query(
                    'event.list',
                    {
                        'task_id': task_id,
                        'after_sequence': after,
                        'limit': page_limit,
                        'payload_types': sorted(_TRACE_PAYLOAD_TYPES),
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
                payload = row.get('event') or {}
                event_type = payload.get('type') or ''
                projected_payload = {} if event_type == 'delta' else payload
                if (
                    event_type == 'delta'
                    or event_type in _TRACE_PAYLOAD_TYPES
                    or is_flow_event_type(event_type)
                ):
                    out.append({
                        'event_id': int(row.get('sequence', 0)),
                        'type': event_type,
                        'payload': projected_payload,
                        'ts_ms': int(row.get('created_at_ms') or 0),
                    })
            after = int(rows[-1].get('sequence', after))
            if len(rows) < page_limit:
                break
            if scanned >= TRACE_MAX_EVENT_ROWS:
                latest = client.query('event.latest', {'task_id': task_id, 'metadata_only': True})
                out.truncated = bool(latest and int(latest['sequence']) > after)
                if out.truncated:
                    boundaries = client.query('event.list', {
                        'task_id': task_id,
                        'after_sequence': after,
                        'limit': 1000,
                        'types': sorted(_TRACE_TERMINAL_TYPES),
                    }) or []
                    if latest:
                        boundaries.append(latest)
                    known = {row['event_id'] for row in out}
                    for boundary in boundaries:
                        sequence = int(boundary['sequence'])
                        if sequence in known:
                            continue
                        payload = boundary.get('event') or {}
                        out.append({
                            'event_id': sequence,
                            'type': payload.get('type') or '',
                            'payload': payload if payload.get('type') in _TRACE_TERMINAL_TYPES else {},
                            'ts_ms': int(boundary.get('created_at_ms') or 0),
                        })
                        known.add(sequence)
                break
        out.sort(key=lambda row: row['event_id'])
        return out
    except Exception as e:
        from lib.agent_core.storage_errors import describe_storage_failure

        detail = describe_storage_failure(e)
        if len(detail) > _READ_FAILURE_DETAIL_MAX_CHARS:
            detail = detail[:_READ_FAILURE_DETAIL_MAX_CHARS] + '...'
        logger.warning('[TurnTrace] Sidecar event read failed task=%s %s', task_id, detail)
        raise TurnTraceEventReadError(f'Turn Trace event read failed: {detail}') from e


def _elapsed(span):
    if span.get('tStart') is None or span.get('tEnd') is None:
        return None
    return max(0, span['tEnd'] - span['tStart'])


def observe_task_trace_event(task, event, *, observed_at_ms=None):
    if not isinstance(task, dict) or not isinstance(event, Mapping):
        return
    event_type = str(event.get('type') or '')
    if (
        event_type != 'phase'
        and event_type not in _STATUS_CLEAR_TYPES
        and event_type != 'compaction_done'
    ):
        return
    now = int(observed_at_ms if observed_at_ms is not None else time.time() * 1000)
    history = task.get(_TASK_STATUS_HISTORY_KEY)
    if not isinstance(history, list):
        history = []
        task[_TASK_STATUS_HISTORY_KEY] = history
    res = _rust_call(
        'turn_trace.observe_event',
        {
            'history': [dict(entry) if isinstance(entry, Mapping) else entry for entry in history],
            'sequence': int(task.get(_TASK_STATUS_SEQUENCE_KEY) or 0),
            'dropped': int(task.get(_TASK_STATUS_DROPPED_KEY) or 0),
            'event': dict(event),
            'observed_at_ms': now,
        },
        sanitize=True,
    )
    next_history = [
        settle(entry) if isinstance(entry, dict) and entry.get('tEnd') is not None else entry
        for entry in res['history']
    ]
    history[:] = next_history
    if res['sequence']:
        task[_TASK_STATUS_SEQUENCE_KEY] = int(res['sequence'])
    if res['dropped']:
        task[_TASK_STATUS_DROPPED_KEY] = int(res['dropped'])


def task_status_history(task):
    if not isinstance(task, Mapping):
        return [], 0
    history = task.get(_TASK_STATUS_HISTORY_KEY)
    if not isinstance(history, list):
        return [], max(0, int(task.get(_TASK_STATUS_DROPPED_KEY) or 0))
    detached = [
        _sanitize_trace_value(entry)
        for entry in history[-TRACE_MAX_STATUS_ENTRIES:]
        if isinstance(entry, Mapping)
    ]
    dropped = max(0, int(task.get(_TASK_STATUS_DROPPED_KEY) or 0))
    dropped += max(0, len(history) - len(detached))
    return detached, dropped


def _apply_budget(span):
    updated = _rust_call(
        'turn_trace.apply_budget',
        {
            'span': span,
            'tool_budgets': dict(_TOOL_BUDGETS_MS),
            'kind_budgets': dict(_KIND_BUDGETS_MS),
        },
        sanitize=True,
    )
    span.clear()
    span.update(updated)


def _union_length(intervals):
    return _rust_call('turn_trace.union_length', {'intervals': [list(iv) for iv in intervals]})


def _disjoint_attribution(spans, t0, t1):
    return _rust_call('turn_trace.disjoint_attribution', {
        'spans': list(spans),
        't0': int(t0),
        't1': int(t1),
    })


def trace_kind_attribution(trace):
    t0, total = trace.get('tStart'), trace.get('totalMs')
    if type(t0) is not int or type(total) is not int:
        return {}
    return _disjoint_attribution(trace.get('spans') or [], t0, t0 + total)


def _disjoint_summary(spans, t0, t1, attribution=None):
    return _rust_call('turn_trace.disjoint_summary', {
        'spans': list(spans),
        't0': int(t0),
        't1': int(t1),
        'attribution': attribution,
    })


def _round_aggregates(spans, t0, t_end):
    return _rust_call(
        'turn_trace.round_aggregates',
        {'spans': list(spans), 't0': int(t0), 't_end': int(t_end)},
        sanitize=True,
    )


def _first_token_summary(spans):
    res = _rust_call('turn_trace.first_token_summary', {'spans': list(spans)}, sanitize=True)
    return int(res[0]), int(res[1])


def _trace_gaps(spans, t0, t1):
    return _rust_call(
        'turn_trace.trace_gaps',
        {'spans': list(spans), 't0': int(t0), 't1': int(t1)},
        sanitize=True,
    )


def project_running_trace_status(projection, task):
    next_projection = dict(projection or {})
    task_id = str(task.get('id') or task.get('taskId') or '')
    previous = next_projection.get('timingTrace')
    if isinstance(previous, Mapping) and str(previous.get('taskId') or '') != task_id:
        next_projection.pop('timingTrace', None)
        previous = None
    history, dropped = task_status_history(task)
    if not history and not dropped:
        return next_projection
    trace = dict(previous) if isinstance(previous, Mapping) else {}
    trace.update({
        'version': TRACE_CONTRACT_VERSION,
        'taskId': task_id,
        'running': True,
        'status': 'running',
        'statusHistory': history,
    })
    if dropped:
        trace['statusDroppedCount'] = dropped
    next_projection['timingTrace'] = compact_trace_document(
        trace, source=trace.get('source') or 'live-projection',
    )
    return next_projection


def _event_read_failed_trace(
    task_id,
    pending_event,
    *,
    now_ms,
    status_history,
    status_dropped_count,
):
    return _rust_call(
        'turn_trace.event_read_failed_trace',
        {
            'task_id': str(task_id or ''),
            'pending_event': dict(pending_event) if isinstance(pending_event, Mapping) else None,
            'now_ms': int(now_ms),
            'status_history': list(status_history or []),
            'status_dropped_count': int(status_dropped_count or 0),
        },
        sanitize=True,
    )


def finalize_trace_projection(
    projection,
    task,
    raw_event,
    *,
    now_ms,
    pending_sequence=None,
):
    task_id = str(task.get('id') or task.get('taskId') or '')
    history, dropped = task_status_history(task)
    ledger = {}
    read_failed = False
    try:
        document = fold_task_trace(
            task_id,
            now_ms=now_ms,
            pending_event=raw_event,
            pending_sequence=pending_sequence,
            status_history=history or None,
            status_dropped_count=dropped,
            ledger_out=ledger,
        )
    except TurnTraceEventReadError:
        read_failed = True
        document = _event_read_failed_trace(
            task_id,
            raw_event,
            now_ms=now_ms,
            status_history=history,
            status_dropped_count=dropped,
        )
    if not document.get('eventsAvailable'):
        return dict(projection or {})
    _log_trace_summary(task, task_id, document, ledger)
    previous_trace = (
        projection.get('timingTrace') if isinstance(projection, Mapping) else None
    )
    if isinstance(previous_trace, Mapping) and str(previous_trace.get('taskId') or '') == task_id:
        observations = previous_trace.get('clientObservations')
        if isinstance(observations, list):
            document['clientObservations'] = observations
        observation_dropped = previous_trace.get('clientObservationDroppedCount')
        if observation_dropped:
            document['clientObservationDroppedCount'] = max(0, int(observation_dropped))
    document['running'] = False
    document['source'] = 'turn-snapshot'
    document['eventLogAvailable'] = not read_failed
    next_projection = dict(projection or {})
    next_projection['timingTrace'] = compact_trace_document(document, source='turn-snapshot')
    return next_projection


def read_persisted_task_trace(task_id, *, user_id):
    if not task_id:
        return None
    try:
        from lib.storage import get_storage_client
        result = get_storage_client().query(
            'turn.timing_trace.get',
            {'task_id': str(task_id), 'user_id': int(user_id)},
        )
    except Exception as exc:
        logger.warning(
            '[TurnTrace] durable trace read failed task=%s: %s',
            task_log_tag(task_id),
            exc,
        )
        return None
    if not isinstance(result, Mapping):
        return None
    trace = result.get('timingTrace')
    if not isinstance(trace, Mapping):
        return None
    document = dict(trace)
    has_trace_evidence = bool(
        document.get('eventsAvailable')
        or isinstance(document.get('summary'), Mapping)
        or document.get('spans')
        or document.get('statusHistory')
        or document.get('clientObservations')
        or document.get('tStart') is not None
    )
    document['version'] = TRACE_CONTRACT_VERSION
    document['taskId'] = str(task_id)
    document['eventsAvailable'] = has_trace_evidence
    document['eventLogAvailable'] = False
    source = str(document.get('source') or 'attempt-receipts')
    if source not in TRACE_SOURCES:
        source = 'attempt-receipts'
    return compact_trace_document(document, source=source)


_TRACE_SUMMARY_LOGGED_KEY = '_turnTraceSummaryLogged'


def _log_trace_summary(task, task_id, document, ledger):
    read_failed = document.get('coverageReason') == TRACE_COVERAGE_EVENT_READ_FAILED
    logged = task.get(_TRACE_SUMMARY_LOGGED_KEY)
    if logged is True or (read_failed and logged):
        return
    task[_TRACE_SUMMARY_LOGGED_KEY] = (
        TRACE_COVERAGE_EVENT_READ_FAILED if read_failed else True
    )
    try:
        if read_failed:
            logger.info(
                '[TurnTraceSummary] task=%s conv=%s status=%s coverage=%s '
                'coverageReason=%s',
                task_id or '-',
                task.get('convId') or '-',
                document.get('status') or '-',
                document.get('coverage') or '-',
                TRACE_COVERAGE_EVENT_READ_FAILED,
            )
            return
        summary = document.get('summary') or {}
        ms = lambda value: int(value or 0)  # noqa: E731
        logger.info(
            '[TurnTraceSummary] task=%s conv=%s status=%s totalMs=%d llmMs=%d '
            'toolMs=%d waitMs=%d admissionWaitMs=%d retryWaitMs=%d '
            'compactionMs=%d approvalWaitMs=%d unattributedMs=%d ttftMs=%d '
            'rounds=%d spawnWaitMs=%d flowStepMs=%d orchestrationMs=%d '
            'startupMs=%d roundPrepMs=%d roundSettleMs=%d finalizeMs=%d '
            'failedAttemptMs=%d coverage=%s',
            task_id or '-', task.get('convId') or '-',
            document.get('status') or '-', ms(summary.get('totalMs')),
            ms(summary.get('llmMs')), ms(summary.get('toolMs')),
            ms(summary.get('waitMs')), ms(summary.get('admissionWaitMs')),
            ms(summary.get('retryWaitMs')), ms(summary.get('compactionMs')),
            ms(summary.get('approvalWaitMs')), ms(summary.get('unattributedMs')),
            ms(summary.get('ttftMs')), ms(ledger.get('rounds')),
            ms(summary.get('spawnWaitMs')), ms(summary.get('flowStepMs')),
            ms(summary.get('orchestrationMs')), ms(summary.get('startupMs')),
            ms(summary.get('roundPrepMs')), ms(summary.get('roundSettleMs')),
            ms(summary.get('finalizeMs')), ms(summary.get('failedAttemptMs')),
            document.get('coverage') or '-',
        )
    except Exception as e:
        logger.debug('[TurnTraceSummary] emit dropped: %s', e)
    _record_lead_trace(task, task_id, document, ledger)


def _record_lead_trace(task, task_id, document, ledger):
    from lib.logging_pkg import lead_audit
    conv_id = task.get('convId')
    if not lead_audit.is_lead_conversation(conv_id):
        return
    identity = {'task': task_id, 'conv': conv_id, 'turn': task.get('_turnId') or ''}
    summary = {
        key: value
        for key, value in (document.get('summary') or {}).items()
        if key != 'overBudget'
    }
    lead_audit.record('turn_trace_summary', {
        **identity,
        'status': document.get('status') or '',
        'coverage': document.get('coverage') or '',
        'coverageReason': document.get('coverageReason') or '',
        'rounds': ledger.get('rounds', 0),
        'summary': summary,
    })
    if ledger.get('roundAggregates'):
        lead_audit.record('turn_trace_rounds', {**identity, **ledger['roundAggregates']})


def fold_task_trace(
    task_id: str,
    now_ms: int | None = None,
    *,
    pending_event: Mapping | None = None,
    pending_sequence: int | None = None,
    status_history: list | None = None,
    status_dropped_count: int = 0,
    ledger_out: dict | None = None,
) -> dict:
    started = time.monotonic()
    outcome = 'error'
    try:
        result = _fold_task_trace(
            task_id,
            now_ms,
            pending_event=pending_event,
            pending_sequence=pending_sequence,
            status_history=status_history,
            status_dropped_count=status_dropped_count,
            ledger_out=ledger_out,
        )
        outcome = 'done'
        return result
    finally:
        elapsed_ms = max(0.0, time.monotonic() - started) * 1000
        try:
            emit = logger.info if elapsed_ms >= 1000 or outcome != 'done' else logger.debug
            emit(
                '[TurnTraceTiming] task=%s status=%s elapsed_ms=%.1f',
                task_log_tag(task_id),
                outcome,
                elapsed_ms,
            )
        except Exception as e:
            logger.debug('[TurnTraceTiming] emit dropped: %s', e)


def fold_exported_events(task_id: str, events, *, now_ms: int | None = None) -> dict:
    from lib.event_envelope import EventFormatError, execution_event_time_ms

    rows = []
    for event in events or ():
        if not isinstance(event, Mapping) or type(event.get('seq')) is not int:
            continue
        event_type = str(event.get('type') or '')
        if not (
            event_type == 'delta'
            or event_type in _TRACE_PAYLOAD_TYPES
            or is_flow_event_type(event_type)
        ):
            continue
        try:
            timestamp = execution_event_time_ms(event, 0)
        except EventFormatError:
            continue
        if timestamp > 0:
            rows.append({
                'event_id': event['seq'],
                'type': event_type,
                'payload': {} if event_type == 'delta' else dict(event),
                'ts_ms': timestamp,
            })
    rows.sort(key=lambda row: row['event_id'])
    if now_ms is None:
        ends = [row['ts_ms'] for row in rows if row['type'] in _TRACE_TERMINAL_TYPES]
        now_ms = ends[-1] if ends else (rows[-1]['ts_ms'] if rows else 0)
    return _fold_task_trace(task_id, now_ms, exported_rows=rows)


def _fold_task_trace(
    task_id: str,
    now_ms: int | None = None,
    *,
    pending_event: Mapping | None = None,
    pending_sequence: int | None = None,
    status_history: list | None = None,
    status_dropped_count: int = 0,
    ledger_out: dict | None = None,
    exported_rows: list | None = None,
) -> dict:
    read_rows = _read_trace_rows(task_id) if exported_rows is None else exported_rows
    event_limit = bool(getattr(read_rows, 'truncated', False))
    rows = list(read_rows)
    missing_live_clock = False
    live_clock_id = None
    live_clock_origin = None
    implicit_now = now_ms is None
    if now_ms is None:
        from lib.agent_core.execution_clock import ExecutionClock, task_execution_time_ms
        from lib.tasks_pkg.manager.runtime import chat_task_runtime

        live_task = chat_task_runtime.get(task_id)
        live_clock = (live_task or {}).get('_executionClock')
        missing_live_clock = not isinstance(live_clock, ExecutionClock)
        if live_clock is not None:
            live_clock_id = getattr(live_clock, 'clock_id', None)
            live_clock_origin = getattr(live_clock, 'origin_at_ms', None)
        now_ms = task_execution_time_ms(live_task) if live_task else int(time.time() * 1000)

    seq_val = None
    if pending_sequence is not None:
        try:
            seq_val = int(pending_sequence)
        except (TypeError, ValueError, OverflowError):
            seq_val = None

    folded = _rust_call(
        'turn_trace.fold_rows',
        {
            'task_id': str(task_id or ''),
            'rows': rows,
            'now_ms': int(now_ms),
            'pending_event': dict(pending_event) if isinstance(pending_event, Mapping) else None,
            'pending_sequence': seq_val,
            'implicit_now': bool(implicit_now),
            'missing_live_clock': bool(missing_live_clock),
            'live_clock_id': live_clock_id,
            'live_clock_origin': live_clock_origin,
            'event_limit': event_limit,
            'status_history': list(status_history) if status_history is not None else None,
            'status_dropped_count': int(status_dropped_count or 0),
            'want_ledger': ledger_out is not None,
            'phase_rules': dict(_PHASE_TRACE_RULE),
            'phase_close_types': sorted(_SPAN_OVERLAP_CLOSE_TYPES),
            'startup_stages': dict(_STARTUP_STAGE_BY_DETAIL_KEY),
            'tool_budgets': dict(_TOOL_BUDGETS_MS),
            'kind_budgets': dict(_KIND_BUDGETS_MS),
        },
        sanitize=True,
    )
    document = folded['document']
    if not document.get('eventsAvailable'):
        return document
    if ledger_out is not None and isinstance(folded.get('ledger'), dict):
        ledger_out.update(folded['ledger'])
    return compact_trace_document(document, source='event-log')


__all__ = [
    'CLIENT_OBSERVATION_KINDS',
    'TRACE_CONTRACT_VERSION',
    'TRACE_COVERAGE_EVENT_READ_FAILED',
    'TRACE_MAX_CLIENT_OBSERVATIONS',
    'TRACE_MAX_COUNTER',
    'TRACE_MAX_GAPS',
    'TRACE_MAX_PERSISTED_BYTES',
    'TRACE_MAX_SPANS',
    'TurnTraceEventReadError',
    'append_client_trace_observation',
    'compact_trace_document',
    'finalize_trace_projection',
    'fold_exported_events',
    'fold_task_trace',
    'invalidate_trace_cache',
    'merge_client_trace_evidence',
    'observe_task_trace_event',
    'project_running_trace_status',
    'read_persisted_task_trace',
    'task_status_history',
    'trace_kind_attribution',
]
