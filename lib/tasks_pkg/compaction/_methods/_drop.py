# HOT_PATH
"""Advanced-host STRUCTURAL example — ``drop_superseded_turns`` (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._steps import (
    STEP_KIND_STRUCTURAL,
    CompactionContext,
    _Turn,
    register_step,
)

logger = get_logger(__name__)

_PATH_TOOLS = frozenset({
    "read_files", "read_file", "write_file", "edit_file", "apply_diff", "apply_diffs",
    "insert_content", "insert_contents",
})


@register_step("drop_superseded_turns", kind=STEP_KIND_STRUCTURAL)
def drop_superseded_turns(ctx: CompactionContext) -> int:
    """STRUCTURAL example: delete whole evictable turns of pure mechanical tool activity."""
    editor = ctx.edit
    if editor is None:
        return 0
    spans = _rust_bridge.call(
        "methods_select_superseded_turns",
        {
            "messages": ctx.messages,
            "cache_prefix_count": int(ctx.cache_prefix_count),
            "ignore_cache_prefix": bool(ctx.ignore_cache_prefix),
        },
    )
    if not spans:
        return 0
    victims = [_Turn(int(s), int(e), list(range(int(s), int(e)))) for s, e in spans]
    return editor.drop_turns(victims)
