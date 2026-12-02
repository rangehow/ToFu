# HOT_PATH
"""Context-window completion clamp (Rust-backed)."""

from functools import partial

from lib.llm._rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.token_counter.evidence import validated_admitted_input_tokens

logger = get_logger(__name__)

_COMPLETION_INPUT_MARGIN = 0.10
_COMPLETION_MIN_FLOOR = 1024


def _clamp_completion_to_context_window(
    model,
    messages,
    max_tokens,
    provider_id='',
    *,
    precomputed_input_tokens=None,
    context_window=0,
    text_count_memo=None,
):
    """Trim ``max_tokens`` so estimated input + completion fits the window."""
    admitted_input_tokens = validated_admitted_input_tokens(
        precomputed_input_tokens)
    if (not messages and admitted_input_tokens is None) or not max_tokens or max_tokens <= 0:
        return max_tokens
    try:
        from lib.tasks_pkg.compaction._tokens import resolve_model_context_limit
    except Exception as e:
        logger.debug('[build_body] context-window clamp unavailable: %s', e)
        return max_tokens
    try:
        window = context_window or resolve_model_context_limit(model, provider_id)
        if not window or window <= 0:
            return max_tokens
        if admitted_input_tokens is not None:
            input_tokens = admitted_input_tokens
        else:
            from contextlib import nullcontext

            from lib.token_counter import (
                cached_cheap_estimate_text, request_text_count_view)
            from lib.token_counter.heuristic import cheap_estimate

            view = request_text_count_view(text_count_memo)
            with view.estimating() if view is not None else nullcontext():
                input_tokens = cheap_estimate(
                    messages, estimate_text=partial(
                        cached_cheap_estimate_text, reusable=True))
        res = _rust_call("wire_clamp_completion_tokens", {
            "window": int(window),
            "input_tokens": int(input_tokens),
            "max_tokens": int(max_tokens),
        })
        new_max = int(res["new_max"])
        if res.get("clamped"):
            (logger.warning if res.get("squeezed") else logger.debug)(
                '[build_body] Clamping max_tokens %d → %d to fit context '
                'window (model=%s window=%d est_input=%d reserved=%d)',
                max_tokens, new_max, model, window, input_tokens,
                int(res["reserved_input"]),
            )
        return new_max
    except Exception as e:
        logger.warning('[build_body] context-window clamp failed: %s', e)
    return max_tokens
