# HOT_PATH
"""Model-specific message tweaks applied before/within body construction (Rust-backed)."""

from lib.llm._rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.model_info import is_claude, is_gemini

logger = get_logger(__name__)

CLAUDE_PREFILL_SENTINEL = '[Your previous response for context]:'
_GEMINI_SKIP_SIGNATURE = 'skip_thought_signature_validator'


def _strip_trailing_assistant_for_claude(messages: list, model: str = '') -> list:
    """Return ``messages`` without trailing turns that trigger Claude's prefill error."""
    if not messages:
        return messages
    res = _rust_call("wire_strip_trailing_assistant_for_claude", {"messages": messages})
    if not res.get("changed"):
        return messages
    for ev in res.get("events", ()):
        kind = ev.get("kind")
        if kind == "stripped_tool_calls":
            logger.warning(
                '[Claude-prefill] Stripping trailing assistant with '
                'tool_calls (orphaned). model=%s content=%dchars tool_calls=%d',
                model, ev.get("content_len", 0), ev.get("tool_calls", 0),
            )
        elif kind == "stripped_empty":
            logger.debug('[Claude-prefill] Stripping trailing empty assistant. model=%s', model)
        elif kind == "converted":
            logger.warning(
                '[Claude-prefill] Converting trailing assistant to user context '
                '(content=%dchars). model=%s', ev.get("content_len", 0), model,
            )
    result = res["messages"]
    logger.info(
        '[Claude-prefill] Fixed %d trailing assistant message(s). '
        'model=%s final_last_role=%s',
        res.get("stripped", 0), model,
        result[-1].get('role') if result else 'empty',
    )
    return result


def _inject_claude_reasoning_details(messages: list, model: str) -> None:
    """Rebuild OpenRouter-style ``reasoning_details`` on replayed Claude turns."""
    if not is_claude(model) or not messages:
        return
    res = _rust_call("wire_inject_claude_reasoning_details", {"messages": messages})
    patched = int(res.get("patched", 0))
    stripped = int(res.get("stripped", 0))
    if patched or stripped:
        for orig, updated in zip(messages, res["messages"]):
            if isinstance(orig, dict) and isinstance(updated, dict) and orig != updated:
                orig.clear()
                orig.update(updated)
    if patched:
        logger.debug(
            '[build_body] Rebuilt reasoning_details (signed thinking block) '
            'on %d replayed Claude assistant turn(s)', patched,
        )
    if stripped:
        (logger.warning if res.get("latest_stripped") else logger.debug)(
            '[build_body] Stripped unsigned reasoning_content from %d '
            'Claude assistant turn(s) — upstream rejects thinking with '
            'no signature (HTTP 400); the model re-reasons instead',
            stripped,
        )


def _inject_gemini_thought_signatures(messages: list, model: str) -> list:
    """Inject dummy thought_signature on tool_calls that lack one (Gemini 3.x)."""
    if not is_gemini(model) or not messages:
        return messages
    res = _rust_call("wire_inject_gemini_thought_signatures", {"messages": messages})
    if not res.get("changed"):
        return messages
    logger.info(
        '[build_body] Injected dummy thought_signature on %d '
        'assistant tool_call message(s) for Gemini cross-model '
        'compatibility', res.get("patched", 0),
    )
    return res["messages"]
