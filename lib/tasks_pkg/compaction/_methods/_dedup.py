# HOT_PATH
"""M1 — latest-state file dedup (Rust-backed)."""

from __future__ import annotations

import re

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._methods._shared import _log_id
from lib.tasks_pkg.compaction._steps import CompactionContext, register_step

logger = get_logger(__name__)

_FILE_HEADER_RE = re.compile(r"^File:\s+(?P<path>[^\s(]+)", re.MULTILINE)
_FILE_READ_TOOLS = frozenset({"read_files", "read_file"})


def _paths_in_read_result(text: str) -> list[str]:
    """Extract the file path(s) a read result covers, via its ``File:`` headers."""
    return list(_rust_bridge.call("methods_paths_in_read_result", {"text": text}))


@register_step("latest_state_dedup")
def latest_state_dedup(ctx: CompactionContext) -> int:
    """Supersede stale earlier reads of a file path (M1)."""
    _c = ctx.constants
    messages = ctx.messages
    plan = _rust_bridge.call(
        "methods_plan_latest_state_dedup",
        {
            "messages": messages,
            "micro_hot_tail": int(_c.MICRO_HOT_TAIL),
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
            "[M1-dedup] conv=%s  superseded %d stale file reads "
            "(~%d tokens saved; latest read kept verbatim)",
            _log_id(ctx.conv_id),
            len(mutations),
            tokens_saved,
        )
    return tokens_saved
