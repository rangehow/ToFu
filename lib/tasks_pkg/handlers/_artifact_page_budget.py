"""Plan a smaller source query using the shared model-view token counter.

This module returns only a byte/match limit. Its temporary page sketches never
leave planning: the handler must obtain and budget a fresh authority page before
delivery. No cursor is minted, decoded, or advanced here.
"""
from __future__ import annotations

from collections.abc import Callable

from lib.tasks_pkg.segments import _rust_bridge


def plan_source_limit(fn_name: str, result: dict, token_budget: int, source_tokens: int,
                      count_page: Callable[[dict], int]) -> int | None:
    """Choose a useful prefix, allowing room for changed cursor/number encoding."""
    is_read = fn_name == 'read_tool_artifact'
    values = result.get('content') if is_read else result.get('items')
    if not isinstance(values, str if is_read else list) or len(values) <= 1:
        return None
    cursor = result.get('nextCursor') or result.get('resumeCursor')
    if not cursor:
        return None
    spans = result.get('provenance') if is_read else None
    if spans is not None:
        if not _rust_bridge.call(
            'handlers.validate_provenance_spans',
            {'spans': spans, 'utf8_len': len(values.encode('utf-8'))},
            sanitize=True,
        ):
            return None
    partial = {**result, 'nextCursor': cursor, 'truncated': True}
    if partial.get('coverage') == 'complete':
        partial['coverage'] = 'incomplete'
    if is_read:
        partial.pop('sizeBytes', None)
    planning_budget = max(1, token_budget - min(64, max(1, token_budget // 20)))

    def prefix(count):
        res = _rust_bridge.call(
            'handlers.build_prefix_candidate',
            {
                'partial': partial,
                'is_read': is_read,
                'values': values,
                'count': int(count),
                'spans': spans,
            },
            sanitize=True,
        )
        return res['candidate'], int(res['extent'])

    smallest, best = prefix(1)
    low_cost = count_page(smallest)
    if low_cost > planning_budget:
        return None
    low, high, high_cost = 1, len(values), source_tokens
    for _ in range(3):
        if high - low <= 1:
            break
        middle = low + (high - low) * (planning_budget - low_cost) // max(1, high_cost - low_cost)
        middle = max(low + 1, min(high - 1, middle))
        candidate, extent = prefix(middle)
        cost = count_page(candidate)
        if cost <= planning_budget:
            best, low, low_cost = extent, middle, cost
            if cost * 20 >= planning_budget * 19:
                return best
        else:
            high, high_cost = middle, cost
    # A poor estimate must not replace a useful source page with a tiny prefix.
    # Let the existing source-halving path handle irregular/unknown demand.
    return best if low_cost * 4 >= planning_budget * 3 else None
