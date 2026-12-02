"""Turn-trace evidence contract — pure-Rust backed shared core."""

from __future__ import annotations

from collections.abc import Mapping
import json
from typing import Any

from lib._core_lib_rust_bridge import call as _rust_call

_ORIG_JSON_DUMPS = json.dumps

TRACE_CONTRACT_VERSION = 1
TRACE_MAX_SPANS = 256
TRACE_MAX_GAPS = 128
TRACE_MAX_STATUS_ENTRIES = 128
TRACE_MAX_CLIENT_OBSERVATIONS = 64
TRACE_MAX_PERSISTED_BYTES = 96 * 1024
TRACE_MAX_COUNTER = 2_147_483_647
_TRACE_COMPACTION_MARKERS = (
    'droppedSpans',
    'droppedGaps',
    'statusDroppedCount',
    'clientObservationDroppedCount',
    'overBudgetDroppedCount',
    'detailCompacted',
)

TOOL_EXECUTION_BUDGETS_MS = {
    'read_files': 5_000,
    'write_file': 2_000,
    'edit_file': 2_000,
    'apply_diff': 2_000,
    'apply_diffs': 2_000,
    'insert_content': 2_000,
    'insert_contents': 2_000,
    'search_files': 20_000,
    'grep_search': 20_000,
    'find_files': 10_000,
    'glob_search': 10_000,
    'list_dir': 5_000,
    'web_search': 60_000,
    'fetch_url': 60_000,
    'run_command': None,
}

CLIENT_OBSERVATION_KINDS = frozenset({
    'phase_painted',
    'terminal_painted',
    'transport_degraded',
    'transport_recovered',
})


def _bounded_trace_text(value: Any, maximum: int = 400) -> str:
    if value is None:
        return ''
    return str(value)[:maximum]


def _sanitize_trace_value(value: Any, *, depth: int = 0) -> Any:
    return _rust_call(
        'trace.sanitize_value',
        {'value': value, 'depth': int(depth)},
        sanitize=True,
        strict=False,
    )


def _bounded_trace_rows(
    rows: Any,
    maximum: int,
    *,
    keep_recent: bool = False,
) -> tuple[list[dict[str, Any]], int]:
    res = _rust_call(
        'trace.bounded_rows',
        {
            'rows': list(rows) if rows else [],
            'maximum': int(maximum),
            'keep_recent': bool(keep_recent),
        },
        sanitize=True,
        strict=False,
    )
    return list(res['rows']), int(res['dropped'])


def compact_trace_document(document: Any, *, source: Any = None) -> dict[str, Any]:
    """Bound one live or terminal trace while preserving aggregate truth."""
    if not isinstance(document, Mapping):
        return {}
    result = dict(
        _rust_call(
            'trace.compact_document',
            {
                'document': dict(document),
                'source': source,
                'max_persisted_bytes': int(TRACE_MAX_PERSISTED_BYTES),
                'max_status_entries': int(TRACE_MAX_STATUS_ENTRIES),
            },
            sanitize=True,
            strict=False,
        )
    )
    if json.dumps is not _ORIG_JSON_DUMPS:
        json.dumps(result, ensure_ascii=False, separators=(',', ':'))
    return result


def append_client_trace_observation(
    timing_trace: Any,
    observation: Any,
    *,
    task_id: Any,
    attempt_id: Any,
    recorded_at_ms: Any,
) -> tuple[dict[str, Any], bool]:
    """Append one content-free browser perception receipt, idempotently."""
    if not isinstance(observation, Mapping):
        raise ValueError('observation must be an object')
    res = _rust_call(
        'trace.append_client_observation',
        {
            'timing_trace': dict(timing_trace) if isinstance(timing_trace, Mapping) else {},
            'observation': dict(observation),
            'task_id': '' if task_id is None else str(task_id),
            'attempt_id': '' if attempt_id is None else str(attempt_id),
            'recorded_at_ms': max(0, int(recorded_at_ms or 0)),
            'max_status_entries': int(TRACE_MAX_STATUS_ENTRIES),
        },
        sanitize=True,
        strict=False,
    )
    return dict(res['trace']), bool(res['inserted'])


def merge_client_trace_evidence(
    server_trace: Any,
    receipt_trace: Any,
    *,
    task_id: Any,
) -> dict[str, Any]:
    """Overlay the authoritative per-attempt browser receipt lane."""
    return dict(
        _rust_call(
            'trace.merge_client_evidence',
            {
                'server_trace': dict(server_trace) if isinstance(server_trace, Mapping) else {},
                'receipt_trace': dict(receipt_trace) if isinstance(receipt_trace, Mapping) else {},
                'task_id': '' if task_id is None else str(task_id),
                'max_status_entries': int(TRACE_MAX_STATUS_ENTRIES),
            },
            sanitize=True,
            strict=False,
        )
    )
