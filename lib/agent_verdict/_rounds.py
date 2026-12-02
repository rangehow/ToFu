"""lib/agent_verdict/_rounds.py — Usage-dict accumulation helper (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


def accumulate_usage(total, delta):
    """Merge ``delta`` usage dict into ``total`` (in-place)."""
    if not delta:
        return
    subset = {k: total[k] for k in delta if k in total and isinstance(total[k], (int, float))}
    updates = _tail_call('agent_verdict.accumulate_usage', {
        'total': subset,
        'delta': delta,
    }, sanitize=True, strict=False)
    total.update(updates)
