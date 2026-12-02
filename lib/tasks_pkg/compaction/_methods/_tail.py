# HOT_PATH
"""OpenCode-inspired transform step — ``adaptive_hot_tail`` (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._methods._shared import _log_id
from lib.tasks_pkg.compaction._steps import CompactionContext, register_step

logger = get_logger(__name__)

_ADAPTIVE_TAIL_BUDGET_DEFAULT = 24_000


@register_step("adaptive_hot_tail")
def adaptive_hot_tail(ctx: CompactionContext) -> int:
    """Token-budget hot tail instead of a fixed MICRO_HOT_TAIL count."""
    _c = ctx.constants
    messages = ctx.messages
    budget = int(getattr(_c, "ADAPTIVE_TAIL_BUDGET", _ADAPTIVE_TAIL_BUDGET_DEFAULT))

    plan = _rust_bridge.call(
        "methods_plan_adaptive_hot_tail",
        {
            "messages": messages,
            "budget": budget,
            "micro_compact_threshold": int(_c.MICRO_COMPACT_THRESHOLD),
            "cache_prefix_count": int(ctx.cache_prefix_count),
            "ignore_cache_prefix": bool(ctx.ignore_cache_prefix),
        },
    )
    mutations = plan["mutations"]
    for m in mutations:
        msg = messages[int(m["idx"])]
        msg["content"] = m["newContent"]
        ctx.stamp(msg, int(m["beforeChars"]), int(m["afterChars"]))
    tokens_saved = int(plan["tokensSaved"])
    if mutations:
        logger.info(
            "[OC-adaptive] conv=%s  compacted %d cold tool results "
            "outside %d-token hot tail (~%d tokens saved)",
            _log_id(ctx.conv_id),
            len(mutations),
            budget,
            tokens_saved,
        )
    return tokens_saved
