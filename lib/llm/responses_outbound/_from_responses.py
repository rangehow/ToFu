"""lib/llm/responses_outbound/_from_responses.py — Responses → Chat Completions (Rust-backed)."""

from __future__ import annotations

from lib.llm._rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = ['responses_response_to_openai']


def _invalid_response(message: str) -> dict:
    """Return the error envelope consumed by the shared chat tail."""
    logger.warning('[Responses] invalid non-stream response: %s', message[:200])
    return {'error': {'message': message, 'type': 'invalid_response'}}


def responses_response_to_openai(data: object,
                                  tool_name_reverse: dict | None = None, *,
                                  reasoning_replay: bool = True,
                                  allowed_custom_names=()) -> dict:
    """Convert a Responses API response object to chat.completion shape."""
    if not isinstance(data, dict):
        return _invalid_response('top-level Responses payload must be an object')
    from lib.llm import responses_replay
    try:
        res = _rust_call("responses_response_to_openai", {
            "data": data,
            "tool_name_reverse": dict(tool_name_reverse or {}),
            "reasoning_replay": bool(reasoning_replay),
            "allowed_custom_names": sorted(str(n) for n in (allowed_custom_names or ())),
            "max_entries": int(responses_replay.MAX_REPLAY_ORDER_ENTRIES),
            "max_text_bytes": int(responses_replay.MAX_REPLAY_MESSAGE_TEXT_BYTES),
        }, strict_json=True)
    except UnicodeEncodeError:
        return _invalid_response('custom tool input must be valid UTF-8')
    except (TypeError, ValueError):
        return _invalid_response('Responses payload contains invalid JSON values')
    if isinstance(res, dict) and isinstance(res.get('error'), dict) and res['error'].get('type') == 'invalid_response':
        logger.warning('[Responses] invalid non-stream response: %s', str(res['error'].get('message', ''))[:200])
    return res
