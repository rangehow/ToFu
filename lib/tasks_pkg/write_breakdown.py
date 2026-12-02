# HOT_PATH — _compute_write_breakdown is called per cache-writing round.
"""Prompt-cache ``write`` decomposition for the per-round cost panel.

Single-path Rust implementation backed by `tofu-tasks-core::execution_and_rounds`.
"""

from __future__ import annotations

from typing import Any

from lib.cost import normalize_usage
from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge

logger = get_logger(__name__)

_ENVELOPE_MAX_TOKENS = 800
_READ_DROP_WASTE_TOKENS = 2000


def _compute_write_breakdown(task: dict[str, Any], api_rounds: list,
                             round_num: int,
                             prev_turn_cache_read: int = 0) -> dict[str, Any] | None:
    """Allocate a provider-reported cache-write total into estimated sub-items."""
    try:
        if not api_rounds:
            return None
        _cur = api_rounds[-1]
        if not isinstance(_cur, dict):
            return None
        _nu = normalize_usage(_cur.get('usage') or {})
        write = _nu['cache_write']
        if write <= 0:
            return None
        prev_output = 0
        have_prev = len(api_rounds) >= 2 and isinstance(api_rounds[-2], dict)
        if have_prev:
            _npu = normalize_usage(api_rounds[-2].get('usage') or {})
            prev_output = _npu['output'] + _npu['thinking']
            prev_read = _npu['cache_read']
        else:
            prev_read = int(prev_turn_cache_read or 0)
        tool_rounds = [
            {'llmRound': r.get('llmRound'), 'toolTokens': r.get('toolTokens')}
            for r in (task.get('toolRounds') or [])
            if isinstance(r, dict)
        ]
        return _bridge.call(
            'execution_and_rounds.compute_write_breakdown',
            {
                'write': int(write),
                'cur_read': int(_nu['cache_read']),
                'prev_read': int(prev_read),
                'prev_output': int(prev_output),
                'tool_rounds': tool_rounds,
                'round_num': int(round_num),
                'cache_break': _cur.get('cacheBreak'),
            },
            sanitize=True,
        )
    except Exception as e:
        logger.debug('write-breakdown compute failed: %s', e)
        return None
