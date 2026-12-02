# HOT_PATH
"""Phase C — aggressively strip cold images (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._builtin_steps._shared import _log_id
from lib.tasks_pkg.compaction._steps import CompactionContext, register_step
from lib.tasks_pkg.compaction._tokens import _human_size

logger = get_logger(__name__)


@register_step("strip_cold_images")
def strip_cold_images(ctx: CompactionContext) -> int:
    """Keep the two most recent images and all results not yet consumed."""
    from lib.tasks_pkg.compaction._cache_economics import _main_route

    _c = ctx.constants
    messages = ctx.messages
    model = _main_route(ctx.task or {})[0]
    is_claude_model = False
    if model:
        from lib.model_info import is_claude

        is_claude_model = bool(is_claude(model))

    plan = _rust_bridge.call(
        "step_plan_strip_cold_images",
        {
            "messages": messages,
            "image_tokens_default": int(_c._IMAGE_TOKENS_DEFAULT),
            "is_claude_model": is_claude_model,
            "cache_prefix_count": int(ctx.cache_prefix_count),
            "ignore_cache_prefix": bool(ctx.ignore_cache_prefix),
        },
    )
    for m in plan["mutations"]:
        msg = messages[int(m["idx"])]
        msg["content"] = m["newContent"]
        ctx.stamp(msg, int(m["beforeChars"]), int(m["afterChars"]))

    images_stripped = int(plan["imagesStripped"])
    image_tokens_saved = int(plan["imageTokensSaved"])
    total_image_chars = int(plan["totalImageChars"])
    if images_stripped > 0:
        log = logger.debug if ctx.dry_run else logger.info
        log(
            "[L1-img] conv=%s  stripped %d cold image tool results "
            "(~%d vision tokens, %s base64 data freed)",
            _log_id(ctx.conv_id),
            images_stripped,
            image_tokens_saved,
            _human_size(total_image_chars),
        )
    return image_tokens_saved
