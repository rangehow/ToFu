# HOT_PATH — functions in this module are called per-request.
"""lib/model_info/_video.py — per-model VIDEO FRAME budget (send-time clamp).

Thin single-path delegation to the pure-Rust ``tofu-mcp-and-tooling-cli``
engine via :mod:`lib.tool_results._rust_bridge`.
"""

from __future__ import annotations

from lib.log import get_logger
from lib.model_info._capabilities import model_supports_vision
from lib.model_info._family import is_claude
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

_TOKENS_PER_FRAME = 1500
_CONTEXT_SHARE = 0.30
_DEFAULT_CONTEXT_TOKENS = 128_000
_WIRE_BYTES_CAP = 8 * 1024 * 1024
_FLOOR = 4
_CLAUDE_PER_VIDEO_CAP = 40


def video_frame_budget(model: str, *, avg_frame_bytes: int = 0) -> int:
    """How many frames of ONE video the given model may receive in a request."""
    has_vision = bool(model_supports_vision(model))
    if not has_vision:
        logger.info('[ModelInfo] video_frame_budget(%s)=0 — no vision cap', model)
        return 0
    ctx = _DEFAULT_CONTEXT_TOKENS
    try:
        from lib.context_limits import lookup_learned_context_limit
        learned = lookup_learned_context_limit(None, model)
        if learned:
            ctx = int(learned)
    except Exception as e:
        logger.debug('[ModelInfo] learned context lookup failed for %s: %s', model, e)
    budget = int(
        _rust_bridge.call(
            'mi_video_frame_budget',
            {
                'has_vision': True,
                'is_claude': bool(is_claude(model)),
                'ctx_tokens': ctx,
                'avg_frame_bytes': int(avg_frame_bytes or 0),
            },
        )
    )
    logger.debug('[ModelInfo] video_frame_budget(%s)=%d (ctx=%d, avg_bytes=%d)',
                 model, budget, ctx, avg_frame_bytes)
    return budget


def aggregate_image_cap(model: str) -> int | None:
    return 90 if is_claude(model) else None
