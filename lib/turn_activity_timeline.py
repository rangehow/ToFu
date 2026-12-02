"""Durable, bounded activity timeline for one conversation Turn (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping
import time
from typing import Any

from lib._core_lib_rust_bridge import call as _rust_call

ACTIVITY_TIMELINE_VERSION = 1
ACTIVITY_TIMELINE_MAX_ENTRIES = 128
ACTIVITY_TIMELINE_MAX_JSON_BYTES = 96 * 1024

_SUMMARY_MAX_CHARS = 180
_DETAIL_MAX_CHARS = 400
_IDENTIFIER_MAX_CHARS = 160
_INTEGER_MAX = 9_007_199_254_740_991
_COUNT_MAX = 2_147_483_647

_STRING_LIMITS: dict[str, int] = {
    'id': _IDENTIFIER_MAX_CHARS,
    'spanId': _IDENTIFIER_MAX_CHARS,
    'parentSpanId': _IDENTIFIER_MAX_CHARS,
    'kind': 24,
    'status': 24,
    'severity': 16,
    'summary': _SUMMARY_MAX_CHARS,
    'summaryKey': _IDENTIFIER_MAX_CHARS,
    'detail': _DETAIL_MAX_CHARS,
    'detailKey': _IDENTIFIER_MAX_CHARS,
    'model': _IDENTIFIER_MAX_CHARS,
    'providerId': _IDENTIFIER_MAX_CHARS,
    'keyHint': 64,
    'toolName': _IDENTIFIER_MAX_CHARS,
    'toolCallId': _IDENTIFIER_MAX_CHARS,
    'reasonCode': _IDENTIFIER_MAX_CHARS,
    'action': 48,
    'fromModel': _IDENTIFIER_MAX_CHARS,
    'toModel': _IDENTIFIER_MAX_CHARS,
    'requestTag': 80,
    'phase': 80,
    'archiveId': _IDENTIFIER_MAX_CHARS,
    'trigger': 80,
    'tokenCountKind': 24,
    'timingMode': 24,
    'routeId': _IDENTIFIER_MAX_CHARS,
    'routeMode': 24,
    'routeDecision': 80,
    'failureStage': 80,
    'envelopeKind': _IDENTIFIER_MAX_CHARS,
    'taskId': 256,
    'attemptId': 256,
    'anchorBlockId': 320,
    'anchorPosition': 24,
    'taskModel': 160,
    'summaryModel': 160,
    'summarySelectedModel': 160,
    'summaryProviderId': 160,
    'requestLevel': 24,
    'attemptScope': 24,
}
_INTEGER_FIELDS = frozenset({
    'seq', 'occurredAt', 'startedAt', 'endedAt', 'roundNum', 'llmRound',
    'anchorToolRoundNum', 'count', 'durationMs', 'statusCode', 'tokensBefore',
    'tokensAfter', 'messagesBefore', 'messagesAfter', 'reductionPercent', 'attempt',
})
_ARG_FIELDS = frozenset({'summaryArgs', 'detailArgs'})
_ENTRY_FIELDS = frozenset({*_STRING_LIMITS, *_INTEGER_FIELDS, *_ARG_FIELDS, 'summaryCalls'})


def _helper(name: str, **args: Any) -> Any:
    return _rust_call('timeline.helper', {'name': name, 'args': args}, sanitize=True, strict=False)


def _now_ms() -> int:
    return int(time.time() * 1000)


def _text(value: Any, limit: int) -> str:
    return str(_helper('text', value=value, limit=int(limit)))


def _safe_args(value: Any) -> dict[str, Any]:
    return dict(_helper('safe_args', value=value))


def _diagnostic_text(value: Any, limit: int = _DETAIL_MAX_CHARS) -> str:
    return str(_helper('diagnostic_text', value=value, limit=int(limit)))


def _nonnegative_int(value: Any, *, maximum: int = _INTEGER_MAX) -> int | None:
    return _helper('nonnegative_int', value=value, maximum=int(maximum))


def _normalize_entry(raw: Any) -> dict[str, Any] | None:
    if not isinstance(raw, Mapping):
        return None
    return _rust_call('timeline.normalize_entry', {'raw': dict(raw)}, sanitize=True, strict=False)


def _eviction_index(entries: list[dict[str, Any]]) -> int:
    return int(_rust_call('timeline.eviction_index', {'entries': entries}, sanitize=True, strict=False))


def _event_time(raw_event: Mapping[str, Any], fallback_ms: int) -> int:
    return int(_helper('event_time', raw_event=dict(raw_event), fallback_ms=int(fallback_ms)))


def _stable_span(prefix: str, *parts: Any) -> str:
    return str(_helper('stable_span', prefix=str(prefix), parts=list(parts)))


def _producer_identity(raw_event: Mapping[str, Any], task: Mapping[str, Any]) -> dict[str, str]:
    return dict(_helper('producer_identity', raw_event=dict(raw_event), task=dict(task)))


def _same_producer(left: Mapping[str, Any], right: Mapping[str, Any]) -> bool:
    return bool(_helper('same_producer', left=dict(left), right=dict(right)))


def _entry_id(task: Mapping[str, Any], seq: int, suffix: str = '', *, raw_event: Mapping[str, Any]) -> str:
    return str(_helper('entry_id', task=dict(task), seq=int(seq), suffix=str(suffix), raw_event=dict(raw_event)))


def _append_or_update(entries: list[dict[str, Any]], entry: dict[str, Any], *, coalesce: bool = False) -> None:
    entries[:] = _helper('append_or_update', entries=entries, entry=dict(entry), coalesce=bool(coalesce))


def _round_number(raw_event: Mapping[str, Any]) -> int | None:
    return _helper('round_number', raw_event=dict(raw_event))


def _llm_round_anchor(raw_event: Mapping[str, Any], task: Mapping[str, Any]) -> int | None:
    return _helper('llm_round_anchor', raw_event=dict(raw_event), task=dict(task))


def _parent_request(raw_event: Mapping[str, Any], task: Mapping[str, Any]) -> str:
    return str(_helper('parent_request', raw_event=dict(raw_event), task=dict(task)))


def _activity_anchors(raw_event: Mapping[str, Any], task: Mapping[str, Any]) -> dict[str, Any]:
    return dict(_helper('activity_anchors', raw_event=dict(raw_event), task=dict(task)))


def _track_llm_round(raw_event: Mapping[str, Any], task: Mapping[str, Any]) -> None:
    tracked = _helper('track_llm_round', raw_event=dict(raw_event), task=dict(task))
    if tracked is not None and isinstance(task, dict):
        task['_activityLastLlmRound'] = int(tracked)


def _close_open_entries(
    entries: list[dict[str, Any]],
    *,
    status: str,
    severity: str | None,
    ended_at: int,
    identity: Mapping[str, Any],
) -> None:
    entries[:] = _helper(
        'close_open_entries',
        entries=entries,
        status=str(status),
        severity=severity,
        ended_at=int(ended_at),
        identity=dict(identity),
    )


def _fold_model_complete(
    entries: list[dict[str, Any]],
    raw_event: Mapping[str, Any],
    task: Mapping[str, Any],
    seq: int,
    now: int,
) -> None:
    res = _helper('fold_model_complete', entries=entries, raw_event=dict(raw_event), task=dict(task), seq=int(seq), now=int(now))
    entries[:] = res['entries']
    if res.get('taskLastLlmRound') is not None and isinstance(task, dict):
        task['_activityLastLlmRound'] = int(res['taskLastLlmRound'])


def _fold_tool_event(entries: list[dict[str, Any]], raw_event: Mapping[str, Any], task: Mapping[str, Any], seq: int, now: int) -> None:
    entries[:] = _helper('fold_tool_event', entries=entries, raw_event=dict(raw_event), task=dict(task), seq=int(seq), now=int(now))


def _fold_compaction_event(entries: list[dict[str, Any]], raw_event: Mapping[str, Any], task: Mapping[str, Any], seq: int, now: int) -> None:
    entries[:] = _helper('fold_compaction_event', entries=entries, raw_event=dict(raw_event), task=dict(task), seq=int(seq), now=int(now))


def _fold_schema_rejection(entries: list[dict[str, Any]], raw_event: Mapping[str, Any], task: Mapping[str, Any], seq: int, now: int) -> None:
    entries[:] = _helper('fold_schema_rejection', entries=entries, raw_event=dict(raw_event), task=dict(task), seq=int(seq), now=int(now))


def _fold_model_fallback(entries: list[dict[str, Any]], raw_event: Mapping[str, Any], task: Mapping[str, Any], seq: int, now: int) -> None:
    entries[:] = _helper('fold_model_fallback', entries=entries, raw_event=dict(raw_event), task=dict(task), seq=int(seq), now=int(now))


def _fold_error(entries: list[dict[str, Any]], raw_event: Mapping[str, Any], task: Mapping[str, Any], seq: int, now: int) -> None:
    entries[:] = _helper('fold_error', entries=entries, raw_event=dict(raw_event), task=dict(task), seq=int(seq), now=int(now))


def compaction_attribution_from_receipt(
    receipt: Any,
    observed_calls: Any = None,
) -> dict[str, Any]:
    """Pure bounded projection seam for events or explicit offline evidence."""
    return dict(
        _rust_call(
            'timeline.compaction_attribution',
            {'receipt': receipt, 'observed_calls': observed_calls},
            sanitize=True,
            strict=False,
        )
    )


def normalize_activity_timeline(raw: Any) -> dict[str, Any] | None:
    """Return the public, bounded activity document or ``None`` when empty."""
    if not isinstance(raw, Mapping):
        return None
    return _rust_call(
        'timeline.normalize',
        {'raw': dict(raw), 'max_entries': int(ACTIVITY_TIMELINE_MAX_ENTRIES)},
        sanitize=True,
        strict=False,
    )


def capture_compaction_boundary(
    raw_event: Mapping[str, Any],
    task: Mapping[str, Any],
) -> dict[str, Any]:
    """Capture the nearest existing occurrence once, including prior tool output."""
    return dict(
        _rust_call(
            'timeline.capture_compaction_boundary',
            {
                'raw_event': dict(raw_event) if isinstance(raw_event, Mapping) else {},
                'task': dict(task) if isinstance(task, Mapping) else {},
            },
            sanitize=True,
            strict=False,
        )
    )


def fold_activity_timeline(
    previous: Any,
    raw_event: Mapping[str, Any],
    task: Mapping[str, Any],
    *,
    now_ms: int | None = None,
) -> dict[str, Any] | None:
    """Fold one registered runtime fact into the durable timeline projection."""
    fallback_time = _now_ms() if now_ms is None else int(now_ms)
    res = _rust_call(
        'timeline.fold',
        {
            'previous': dict(previous) if isinstance(previous, Mapping) else None,
            'raw_event': dict(raw_event) if isinstance(raw_event, Mapping) else {},
            'task': dict(task) if isinstance(task, Mapping) else {},
            'now_ms': fallback_time,
            'max_entries': int(ACTIVITY_TIMELINE_MAX_ENTRIES),
        },
        sanitize=True,
        strict=False,
    )
    tracked = res.get('taskLastLlmRound')
    if tracked is not None and isinstance(task, dict):
        task['_activityLastLlmRound'] = int(tracked)
    return res.get('timeline')


__all__ = [
    'ACTIVITY_TIMELINE_MAX_ENTRIES',
    'ACTIVITY_TIMELINE_MAX_JSON_BYTES',
    'ACTIVITY_TIMELINE_VERSION',
    'capture_compaction_boundary',
    'compaction_attribution_from_receipt',
    'fold_activity_timeline',
    'normalize_activity_timeline',
]
