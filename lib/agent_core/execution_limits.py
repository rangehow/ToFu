"""Optional task consumption limits at the shared loop admission boundaries (Rust-backed)."""

from __future__ import annotations

import threading
import time
from typing import Any

from lib.cost import merge_usage_totals, normalize_usage


def validate_execution_limits(limits) -> None:
    """Absent object or null dimensions are unbounded; numeric zero denies all."""
    try:
        from lib.agent_core import _rust_bridge
    except ModuleNotFoundError:
        from pathlib import Path
        import sys
        root = str(Path.cwd())
        if root not in sys.path:
            sys.path.insert(0, root)
        from lib.agent_core import _rust_bridge
    _rust_bridge.call('limits_validate', {'limits': limits})


def with_run_deadline(limits: Any, deadline: float) -> dict[str, Any]:
    """Intersect caller authorization with the run's original absolute expiry."""
    from lib.agent_core import _rust_bridge
    return _rust_bridge.call('limits_with_run_deadline', {'limits': limits, 'deadline': deadline})


def execution_limit_reason(task: dict, *, pending_tools: int = 0) -> str | None:
    from lib.agent_core import _rust_bridge
    budget = task.get('_executionBudget')
    if budget is not None:
        reason = budget.reason(pending_tools=pending_tools)
        if reason:
            task['_executionLimitReason'] = reason
            return reason
    limits = (task.get('config') or {}).get('executionLimits')
    if not isinstance(limits, dict):
        return None
    usage = normalize_usage(merge_usage_totals(task.get('usage'), task.get('_swarmChildUsage')))
    calls = budget.tool_calls_for_control(task) if budget is not None else task.get('_executionToolsAdmitted', 0)
    reason = _rust_bridge.call(
        'limits_evaluate_local_reason',
        {
            'limits': limits,
            'usage_total_tokens': int(usage['input'] + usage['output']),
            'tool_calls_admitted': int(calls),
            'pending_tools': int(pending_tools),
            'now_s': time.time(),
        },
    )
    if reason:
        task['_executionLimitReason'] = reason
    return reason


def count_tool_calls(task: dict) -> int:
    """Count current per-call receipts and legacy grouped receipts once via Rust."""
    from lib.agent_core import _rust_bridge
    rounds = [
        {
            k: row[k]
            for k in ('tool_calls', 'toolName', 'toolCallId')
            if k in row
        }
        for row in (task.get('toolRounds') or [])
        if isinstance(row, dict)
    ]
    return int(_rust_bridge.call('limits_count_tool_calls', {'tool_rounds': rounds}, sanitize=True))


def admit_tool_execution(task: dict) -> str | None:
    """Atomic per-call admission, including streaming and nested gateway lanes."""
    limits = (task.get('config') or {}).get('executionLimits')
    budget = task.get('_executionBudget')
    if not isinstance(limits, dict) and budget is None:
        return None
    lock = task.setdefault('_executionBudgetLock', threading.Lock())
    with lock:
        reason = execution_limit_reason(task)
        admitted = task.get('_executionToolsAdmitted', 0)
        if (
            not reason
            and isinstance(limits, dict)
            and limits['max_tool_calls'] is not None
            and admitted >= limits['max_tool_calls']
        ):
            reason = 'execution_tool_budget_exhausted'
        budget = task.get('_executionBudget')
        if not reason and budget is not None:
            reason = budget.reserve_tool(task)
        if reason:
            task['_executionLimitReason'] = reason
            task['aborted'] = True
            if task.get('abort_event') is not None:
                task['abort_event'].set()
            return reason
        task['_executionToolsAdmitted'] = admitted + 1
    return None
