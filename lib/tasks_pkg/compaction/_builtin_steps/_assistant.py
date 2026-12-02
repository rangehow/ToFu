# HOT_PATH
"""Phase D — compact cold assistant message content (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._builtin_steps._shared import _log_id
from lib.tasks_pkg.compaction._steps import CompactionContext, register_step

logger = get_logger(__name__)


@register_step("compact_cold_assistant")
def compact_cold_assistant(ctx: CompactionContext) -> int:
    """Compact verbose cold assistant message content."""
    messages = ctx.messages
    plan = _rust_bridge.call("step_plan_compact_cold_assistant", {"messages": messages})
    for m in plan["mutations"]:
        messages[int(m["idx"])]["content"] = m["newContent"]
    compacted = int(plan["compacted"])
    tokens_saved = int(plan["tokensSaved"])
    if compacted > 0:
        log = logger.debug if ctx.dry_run else logger.info
        log(
            "[L1-asst] conv=%s  compacted %d cold assistant messages (~%d tokens saved)",
            _log_id(ctx.conv_id),
            compacted,
            tokens_saved,
        )
    return tokens_saved
