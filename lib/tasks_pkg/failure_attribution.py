"""Structured failure attribution for turn terminal errors.

One bounded ``failureAttribution`` extension on the error envelope links a
terminal failure to the exact execution context that produced it —
``roundNum`` / ``toolCallId`` / ``toolName`` / ``phase`` — so post-hoc
diagnosis reads the failure record directly instead of re-deriving causality
by joining ``toolRounds`` with the turn trace.

Producers:

- :func:`record_active_round` stamps the loop's current round on the task as
  each dispatch round opens, so even an exception that escapes the loop
  (``handle_task_fatal``) still knows which round it died in.
- :func:`attach_failure_attribution` merges the attribution onto an error
  envelope dict at the failure seam that owns the context (fatal handler,
  circuit-breaker envelopes) — additive, never overriding core fields.
- :func:`ensure_failure_attribution` is the settlement-side backstop: any
  failed terminal settlement whose envelope lacks attribution gets the best
  available one (active round + the newest batch's in-flight or failed call)
  so EVERY durable failure record is traceable.
- :func:`append_turn_retry_receipt` links a discarded auto-retry attempt to
  its successor on the task's bounded ``_turnRetryChain``; the terminal
  settlement then persists the whole chain (see ``turn_lifecycle._settlement``).

All fields are best-effort diagnostics: they never change control flow and
carry no secrets, prompt content, or provider bodies.
"""

from __future__ import annotations

import time
from typing import Any, Mapping

from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

_MAX_RETRY_CHAIN = 8
ATTRIBUTION_KEY = 'failureAttribution'


def record_active_round(task: dict[str, Any], round_num: Any) -> None:
    """Stamp the loop's zero-based dispatch index for internal context consumers."""
    if (isinstance(round_num, int) and not isinstance(round_num, bool)
            and round_num >= 0):
        task['_activeRoundNum'] = round_num


def build_failure_attribution(
    task: dict[str, Any] | None,
    *,
    phase: str = '',
    tool_name: str = '',
    tool_call_id: str = '',
    projection: Mapping[str, Any] | None = None,
) -> dict[str, Any]:
    """Compose one bounded attribution dict; empty fields are omitted."""
    round_num = (task or {}).get('_activeRoundNum')
    calls: list[dict[str, Any]] = []
    batch_keys: list[Any] = []
    terminal_statuses: list[str] = []
    if not tool_name and not tool_call_id:
        rounds = (projection or {}).get('toolRounds') or []
        if isinstance(rounds, (list, tuple)):
            raw_calls = [row for row in rounds if isinstance(row, Mapping)
                         and (row.get('toolName') or row.get('toolCallId'))]
            if raw_calls:
                from lib.tool_results.tool_round_identity import execution_batch_keys
                from lib.tool_results.tool_round_status import TERMINAL_TOOL_ROUND_STATUSES
                batch_keys = list(execution_batch_keys(raw_calls))
                calls = [
                    {
                        'status': row.get('status'),
                        'toolName': row.get('toolName'),
                        'toolCallId': row.get('toolCallId'),
                    }
                    for row in raw_calls
                ]
                terminal_statuses = sorted(TERMINAL_TOOL_ROUND_STATUSES)
    return _bridge.call('execution_and_rounds.build_failure_attribution', {
        'active_round_num': round_num if (isinstance(round_num, int) and not isinstance(round_num, bool)) else None,
        'phase': str(phase or ''),
        'tool_name': str(tool_name or ''),
        'tool_call_id': str(tool_call_id or ''),
        'calls': calls,
        'batch_keys': batch_keys,
        'terminal_statuses': terminal_statuses,
    })


def attach_failure_attribution(
    error: Any,
    task: dict[str, Any] | None,
    *,
    phase: str = '',
    tool_name: str = '',
    tool_call_id: str = '',
    projection: Mapping[str, Any] | None = None,
) -> Any:
    """Merge attribution onto an error envelope dict (never overrides)."""
    if not isinstance(error, dict) or ATTRIBUTION_KEY in error:
        return error
    attribution = build_failure_attribution(
        task, phase=phase, tool_name=tool_name,
        tool_call_id=tool_call_id, projection=projection)
    if attribution:
        error[ATTRIBUTION_KEY] = attribution
    return error


def ensure_failure_attribution(
    error: Any,
    task: dict[str, Any] | None,
    *,
    projection: Mapping[str, Any] | None = None,
) -> Any:
    """Settlement backstop: a durable failure record always carries attribution."""
    if isinstance(error, dict) and error.get('context') == 'task-start':
        error[ATTRIBUTION_KEY] = {'phase': 'task-start'}
        return error
    return attach_failure_attribution(
        error, task, phase='terminal', projection=projection)


def append_turn_retry_receipt(
    task: dict[str, Any],
    *,
    attempt: int,
    kind: str,
    backoff_s: float,
    error: Any,
) -> None:
    """Link a discarded auto-retry attempt to its successor."""
    chain = task.get('_turnRetryChain')
    if not isinstance(chain, list):
        chain = []
        task['_turnRetryChain'] = chain
    err_payload = (
        {
            'detail': error.get('detail'),
            ATTRIBUTION_KEY: error.get(ATTRIBUTION_KEY),
        }
        if isinstance(error, dict)
        else None
    )
    next_chain = _bridge.call('execution_and_rounds.append_turn_retry_receipt', {
        'chain': chain,
        'attempt': int(attempt),
        'kind': str(kind or ''),
        'backoff_s': float(backoff_s or 0),
        'now_ts': time.time(),
        'error': err_payload,
    })
    chain[:] = next_chain


def turn_retry_chain(task: dict[str, Any]) -> list[dict[str, Any]]:
    """The bounded, durable copy of the task's auto-retry receipts."""
    chain = task.get('_turnRetryChain')
    if not isinstance(chain, list):
        return []
    return [dict(entry) for entry in chain if isinstance(entry, dict)]


__all__ = [
    'ATTRIBUTION_KEY',
    'append_turn_retry_receipt',
    'attach_failure_attribution',
    'build_failure_attribution',
    'ensure_failure_attribution',
    'record_active_round',
    'turn_retry_chain',
]
