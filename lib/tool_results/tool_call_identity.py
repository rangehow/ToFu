"""Execution-safe tool-call correlation-id repair (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Iterable, MutableSet, Sequence
from typing import Any

from lib.tool_results import _rust_bridge as _bridge


def ensure_unique_tool_call_ids(
    tool_calls: Sequence[Any] | Iterable[Any],
    claimed_ids: MutableSet[str],
    *,
    id_prefix: str,
) -> int:
    calls = list(tool_calls or ())
    if not calls:
        return 0
    res = _bridge.call(
        'tr_ensure_unique_call_ids',
        {
            'tool_calls': [
                {'id': tc.get('id')} if isinstance(tc, dict) else None
                for tc in calls
            ],
            'claimed_ids': list(claimed_ids),
            'id_prefix': str(id_prefix or 'call'),
        },
        sanitize=True,
        strict=False,
    )
    for pos, call_id in res.get('updates') or ():
        calls[int(pos)]['id'] = call_id
    claimed_ids.update(res.get('new_claimed') or ())
    return int(res.get('repaired') or 0)


__all__ = ['ensure_unique_tool_call_ids']
