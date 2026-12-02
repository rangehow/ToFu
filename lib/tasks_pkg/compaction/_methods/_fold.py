# HOT_PATH
"""M2 — observation folding (structured one-line facts, Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._methods._shared import _log_id
from lib.tasks_pkg.compaction._steps import CompactionContext, register_step

logger = get_logger(__name__)

_FOLDABLE_TOOLS = frozenset({"search_files", "grep_search", "find_files", "list_dir"})


def _fold_fact(tool_name: str, text: str) -> str | None:
    """Produce a one-line structured fact for a foldable tool result."""
    return _rust_bridge.call(
        "methods_fold_fact", {"tool_name": tool_name, "text": text}
    )


@register_step("fold_observations")
def fold_observations(ctx: CompactionContext) -> int:
    """Fold cold search/list tool results to a one-line structured fact (M2)."""
    _c = ctx.constants
    messages = ctx.messages
    plan = _rust_bridge.call(
        "methods_plan_fold_observations",
        {
            "messages": messages,
            "micro_hot_tail": int(_c.MICRO_HOT_TAIL),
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
            "[M2-fold] conv=%s  folded %d cold observation results "
            "(~%d tokens saved; structured fact preserved)",
            _log_id(ctx.conv_id),
            len(mutations),
            tokens_saved,
        )
    return tokens_saved
