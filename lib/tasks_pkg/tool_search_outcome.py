"""Bounded local search evidence for audit aggregation and request attribution.

Entry point: audit_search_outcome; task handlers supply catalog/visibility facts.
Depends on the shared audit sink; diagnostics never change search or authority.
"""
from __future__ import annotations

from typing import Any

from lib.log import audit_log, get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tools.gateway import GATEWAY_TOOL_NAMES

logger = get_logger(__name__)


def audit_search_outcome(
        task: dict[str, Any], arguments: dict, result: dict | None, *,
        source: str, call_id: str, llm_round: int, catalog_names,
        visible_names=(), disclosed_names=(), exception: Exception | None = None,
        duration_ms: float = 0) -> None:
    """Emit one observation per actual search, including successes as denominator."""
    try:
        detail = _bridge.call('execution_and_rounds.build_tool_search_outcome_detail', {
            'task_meta': {
                'task_id': task.get('id'),
                'conv_id': task.get('convId'),
                'user_id': task.get('_userId'),
                'attempt_id': task.get('_attemptId') or task.get('attemptId'),
                'model': task.get('model'),
            },
            'arguments': arguments if isinstance(arguments, dict) else {},
            'result': result if isinstance(result, dict) else {},
            'source': str(source),
            'call_id': str(call_id),
            'llm_round': int(llm_round),
            'catalog_names': [str(v) for v in catalog_names if v],
            'visible_names': [str(v) for v in visible_names],
            'disclosed_names': [str(v) for v in disclosed_names],
            'gateway_names': sorted(GATEWAY_TOOL_NAMES),
            'exception_type': type(exception).__name__ if exception is not None else None,
            'duration_ms': float(duration_ms),
        })
        audit_log('tool_search_outcome', **detail)
    except Exception as exc:
        logger.debug('[tool_search_outcome] audit skipped: %s', type(exc).__name__)
