# HOT_PATH
"""Fresh-read unchanged-result projection for bounded model context (Rust-backed)."""

from __future__ import annotations

import json
from dataclasses import dataclass
from typing import Any

from lib.log import get_logger
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call
from lib.tasks_pkg.tool_dispatch._flags import (
    _ensure_tool_result_cache,
    _tool_receipt_lock,
)

logger = get_logger(__name__)

_STATE_KIND = 'fresh-unchanged-result/v1'
_STATE_TASK_FIELD = '_unchanged_tool_result_receipts'


@dataclass(frozen=True)
class UnchangedProjection:
    """One settlement's full-result identity and optional compact projection."""

    raw_digest: str
    model_content: str
    compacted: bool = False
    previous_tool_call_id: str = ''
    previous_model_tokens: int = 0


def compact_unchanged_tool_names() -> frozenset[str]:
    """Resolve the ToolSpec-owned fresh-read projection policy live."""
    names: set[str] = set()
    try:
        from lib.tools.registry import all_specs

        for spec in all_specs():
            names.update(spec.unchanged_receipt_tools)
    except Exception as exc:
        logger.debug(
            '[UnchangedResult] registry policy resolution failed: %s', exc)
    return frozenset(names)


def _json_safe_dict(value: Any) -> dict[str, Any]:
    if not isinstance(value, dict):
        return {}
    try:
        json.dumps(value, ensure_ascii=False, allow_nan=False)
        return value
    except (TypeError, ValueError):
        return json.loads(json.dumps(value, ensure_ascii=False, default=str))


def _state_key(tool_name: str, arguments: dict[str, Any]) -> str:
    return str(_rust_call('dispatch.unchanged_state_key', {
        'tool_name': tool_name,
        'arguments': _json_safe_dict(arguments),
    }))


def _bounded_state(task: dict[str, Any], *, create: bool) -> dict[str, Any]:
    """Return the content-free state map under the shared receipt budget."""
    with _tool_receipt_lock(task):
        state = task.get(_STATE_TASK_FIELD)
        if not isinstance(state, dict):
            if not create:
                return {}
            state = {}
            task[_STATE_TASK_FIELD] = state

        _ensure_tool_result_cache(task)
        capacity = int(task['_tool_result_cache_capacity'])
        evicted = 0
        while len(state) > capacity:
            state.pop(next(iter(state)), None)
            evicted += 1
        if evicted:
            try:
                previous = max(
                    0, int(task.get(
                        '_unchanged_tool_result_receipt_evictions') or 0))
            except (TypeError, ValueError, OverflowError):
                previous = 0
            task['_unchanged_tool_result_receipt_evictions'] = min(
                1_000_000_000, previous + evicted)
        return state


def _project_tool_messages(messages: list[dict[str, Any]] | None) -> list[dict[str, Any]]:
    if not isinstance(messages, list):
        return []
    return [
        {'role': 'tool', 'tool_call_id': str(m.get('tool_call_id') or ''),
         'content': m['content']}
        for m in messages
        if isinstance(m, dict) and m.get('role') == 'tool' and isinstance(m.get('content'), str)
    ]


def maybe_project_unchanged_result(
    task: dict[str, Any],
    *,
    tool_name: str,
    arguments: dict[str, Any],
    tool_content: str,
    messages: list[dict[str, Any]] | None,
    enabled: bool,
) -> UnchangedProjection:
    """Return a compact receipt when a fresh result is safely redundant."""
    if not enabled:
        return UnchangedProjection('', tool_content)
    state = _bounded_state(task, create=False)
    res = _rust_call('dispatch.unchanged_project', {
        'enabled': True,
        'tool_name': tool_name,
        'arguments': _json_safe_dict(arguments),
        'tool_content': tool_content,
        'state': state,
        'messages': _project_tool_messages(messages),
    })
    return UnchangedProjection(
        raw_digest=str(res['raw_digest']),
        model_content=str(res['model_content']),
        compacted=bool(res['compacted']),
        previous_tool_call_id=str(res['previous_tool_call_id']),
        previous_model_tokens=int(res['previous_model_tokens']),
    )


def remember_full_result(
    task: dict[str, Any],
    *,
    tool_name: str,
    arguments: dict[str, Any],
    tool_call_id: str,
    projection: UnchangedProjection,
    final_model_content: str,
    result_evidence: dict[str, Any] | None,
    enabled: bool,
    final_model_tokens: int = 0,
) -> None:
    """Remember one full projection without retaining another result body."""
    if not enabled or projection.compacted:
        return
    evidence = result_evidence if isinstance(result_evidence, dict) else {}
    built = _rust_call('dispatch.unchanged_build_entry', {
        'tool_name': tool_name,
        'arguments': _json_safe_dict(arguments),
        'raw_digest': projection.raw_digest,
        'final_model_content': final_model_content,
        'final_model_tokens': max(0, int(final_model_tokens or 0)),
        'tool_call_id': str(tool_call_id or ''),
        'evidence_id': str(evidence.get('evidenceId') or ''),
    })
    key = str(built['key'])
    entry = built['entry']
    with _tool_receipt_lock(task):
        state = _bounded_state(task, create=True)
        if key in state:
            state.pop(key, None)
        state[key] = entry
        _bounded_state(task, create=True)
