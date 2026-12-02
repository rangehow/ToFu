# HOT_PATH
"""Phase A — strip cold thinking / reasoning_content (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._builtin_steps._shared import _log_id
from lib.tasks_pkg.compaction._steps import CompactionContext, register_step

logger = get_logger(__name__)


@register_step("strip_thinking")
def strip_thinking(ctx: CompactionContext) -> int:
    """Strip reasoning_content from cold assistant messages."""
    _c = ctx.constants
    messages = ctx.messages
    _task = ctx.task or {}
    _model = _task.get("model") or (_task.get("config") or {}).get("model") or ""
    if _model:
        from lib.model_info import model_requires_reasoning_content_replay

        if model_requires_reasoning_content_replay(_model):
            logger.debug(
                "[L1-think] conv=%s  skipping reasoning_content strip "
                "(model=%s requires reasoning replay in thinking mode)",
                _log_id(ctx.conv_id),
                _model,
            )
            return 0

    plan = _rust_bridge.call(
        "step_plan_strip_thinking",
        {
            "messages": messages,
            "thinking_hot_tail": int(_c._THINKING_HOT_TAIL),
            "cache_prefix_count": int(ctx.cache_prefix_count),
            "ignore_cache_prefix": bool(ctx.ignore_cache_prefix),
        },
    )
    indices = plan["indices"]
    tokens_saved = int(plan["tokensSaved"])
    for idx in indices:
        messages[int(idx)]["reasoning_content"] = ""
    if indices:
        log = logger.debug if ctx.dry_run else logger.info
        log(
            "[L1-think] conv=%s  stripped reasoning_content from %d "
            "cold assistant messages (~%d tokens saved)",
            _log_id(ctx.conv_id),
            len(indices),
            tokens_saved,
        )
    return tokens_saved
