"""Occurrence-safe pairing for adjacent assistant tool calls and results (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from typing import Any

from lib.tool_results import _rust_bridge as _bridge


def adjacent_tool_call_result_pairs(
    messages: Sequence[Any],
) -> list[tuple[Mapping[str, Any], Mapping[str, Any]]]:
    if not messages:
        return []
    projected = []
    for msg in messages:
        if not isinstance(msg, Mapping):
            projected.append(None)
            continue
        role = msg.get('role')
        if role == 'assistant':
            calls = msg.get('tool_calls') or ()
            projected.append({
                'role': 'assistant',
                'tool_calls': [
                    {'id': c.get('id')} if isinstance(c, Mapping) else None
                    for c in calls
                ],
            })
        elif role == 'tool':
            projected.append({'role': 'tool', 'tool_call_id': msg.get('tool_call_id')})
        else:
            projected.append({'role': role})
    indices = _bridge.call(
        'tr_adjacent_call_result_pairs', {'messages': projected}, sanitize=True, strict=False
    )
    return [
        (messages[int(m_idx)]['tool_calls'][int(c_idx)], messages[int(r_idx)])
        for m_idx, c_idx, r_idx in indices
    ]


__all__ = ['adjacent_tool_call_result_pairs']
