# HOT_PATH
"""OpenCode-inspired transform step — ``prune_with_hysteresis`` (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._methods._shared import _content_str, _log_id
from lib.tasks_pkg.compaction._steps import CompactionContext, register_step

logger = get_logger(__name__)

_PRUNE_PROTECT_TOKENS_DEFAULT = 12_000
_PRUNE_MINIMUM_TOKENS_DEFAULT = 4_000


def _tool_text_len(msg: dict) -> int:
    t = _content_str(msg)
    return len(t) if t else 0


@register_step("prune_with_hysteresis")
def prune_with_hysteresis(ctx: CompactionContext) -> int:
    """Prune cold tool output, but only when worthwhile (OpenCode-style)."""
    _c = ctx.constants
    messages = ctx.messages
    protect = int(getattr(_c, "PRUNE_PROTECT_TOKENS", _PRUNE_PROTECT_TOKENS_DEFAULT))
    minimum = int(getattr(_c, "PRUNE_MINIMUM_TOKENS", _PRUNE_MINIMUM_TOKENS_DEFAULT))

    plan = _rust_bridge.call(
        "methods_plan_prune_hysteresis",
        {
            "messages": messages,
            "protect_tokens": protect,
            "minimum_tokens": minimum,
            "micro_compact_threshold": int(_c.MICRO_COMPACT_THRESHOLD),
            "cache_prefix_count": int(ctx.cache_prefix_count),
            "ignore_cache_prefix": bool(ctx.ignore_cache_prefix),
        },
    )
    mutations = plan["mutations"]
    if not mutations:
        logger.debug(
            "[OC-prune] conv=%s  reclaimable=%d < minimum=%d — skipping (avoids churn)",
            _log_id(ctx.conv_id),
            int(plan["reclaimable"]),
            minimum,
        )
        return 0
    for m in mutations:
        msg = messages[int(m["idx"])]
        msg["content"] = m["newContent"]
        ctx.stamp(msg, int(m["beforeChars"]), int(m["afterChars"]))
    tokens_saved = int(plan["tokensSaved"])
    logger.info(
        "[OC-prune] conv=%s  pruned %d cold tool results past the "
        "%d-token protected tail (~%d tokens saved; minimum=%d met)",
        _log_id(ctx.conv_id),
        len(mutations),
        protect,
        tokens_saved,
        minimum,
    )
    return tokens_saved
