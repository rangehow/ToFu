# HOT_PATH
"""Phase B2 — co-compact paired interstitial assistant commentary (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._builtin_steps._shared import _log_id
from lib.tasks_pkg.compaction._steps import CompactionContext, register_step

logger = get_logger(__name__)


@register_step("fold_paired_interstitial")
def fold_paired_interstitial(ctx: CompactionContext) -> int:
    """Compact interstitial content on assistant(tool_calls) paired with compacted results."""
    paired_assistant_indices = ctx.scratch.get("paired_assistant_indices") or set()
    if not paired_assistant_indices:
        return 0
    messages = ctx.messages
    plan = _rust_bridge.call(
        "step_plan_fold_paired_interstitial",
        {
            "messages": messages,
            "paired_indices": sorted(int(i) for i in paired_assistant_indices),
        },
    )
    for m in plan["mutations"]:
        messages[int(m["idx"])]["content"] = m["newContent"]
    compacted = int(plan["compacted"])
    tokens_saved = int(plan["tokensSaved"])
    if compacted > 0:
        log = logger.debug if ctx.dry_run else logger.info
        log(
            "[L1-pair] conv=%s  co-compacted %d paired assistant interstitials "
            "(~%d tokens saved; A/B-verified -1.4%% cache writes vs B-only)",
            _log_id(ctx.conv_id),
            compacted,
            tokens_saved,
        )
    return tokens_saved
