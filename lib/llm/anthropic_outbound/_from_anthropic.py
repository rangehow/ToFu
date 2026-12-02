# HOT_PATH
"""Inbound direction: non-streaming Anthropic Messages response → OpenAI (Rust-backed)."""

from lib.llm._rust_bridge import RustRpcError, call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

# Contract mapping (verified by tofu-xtask and mirrored in Rust).
_STOP_REASON_MAP = {
    'end_turn': 'stop',
    'stop_sequence': 'stop',
    'max_tokens': 'length',
    'tool_use': 'tool_calls',
    'pause_turn': 'stop',
    'refusal': 'content_filter',
}

_REPLAY_ONLY_BLOCK_TYPES = frozenset({
    'server_tool_use',
    'tool_search_tool_result',
    'compaction',
    'redacted_thinking',
})
_MAX_TOOL_USE_ID_CHARS = 512
_MAX_TOOL_NAME_CHARS = 512
_MAX_REFUSAL_CATEGORY_CHARS = 64
_MAX_REFUSAL_EXPLANATION_CHARS = 500


def model_refusal_details(stop_reason: object,
                          stop_details: object) -> dict | None:
    """Bounded projection of a Claude refusal's ``stop_details``."""
    return _rust_call("anthropic_model_refusal_details", {
        "stop_reason": stop_reason,
        "stop_details": stop_details,
    })


def _is_replay_state_block(block: object) -> bool:
    """True for valid protocol state that must survive the OpenAI projection."""
    return bool(_rust_call("anthropic_is_replay_state_block", {"block": block}))


def _replayable_content_blocks(content_blocks: list) -> list:
    """Drop failed/null compaction markers while preserving all other order."""
    return _rust_call("anthropic_replayable_content_blocks", {
        "blocks": list(content_blocks or ()),
    })


def _map_stop_reason(value: object) -> str | None:
    """Preserve missing/unknown terminal evidence instead of inventing stop."""
    return _rust_call("anthropic_map_stop_reason", {"value": value})


def _blocks_to_openai_message(content_blocks: list) -> dict:
    """Anthropic response content blocks → OpenAI assistant message dict."""
    try:
        return _rust_call(
            "anthropic_blocks_to_openai_message",
            {"content_blocks": list(content_blocks)},
            strict_json=True,
        )
    except RustRpcError as exc:
        raise ValueError(str(exc)) from None
    except (TypeError, ValueError, OverflowError) as exc:
        raise ValueError('Anthropic tool_use input must be JSON serializable') from exc


def _convert_usage(usage: dict) -> dict:
    """Anthropic usage → OpenAI usage with native-compaction accounting."""
    return _rust_call("anthropic_convert_usage", {"usage": usage})


def anthropic_response_to_openai(data: object) -> dict:
    """Non-streaming Anthropic Messages response → OpenAI ChatCompletion."""
    if not isinstance(data, dict):
        return {'error': {
            'message': 'top-level Anthropic payload must be an object',
            'type': 'invalid_response',
        }}
    try:
        res = _rust_call("anthropic_response_to_openai", {"data": data}, strict_json=True)
    except (TypeError, ValueError, OverflowError):
        msg = 'Anthropic tool_use input must be JSON serializable'
        logger.warning('[Anthropic] invalid non-stream response: %s', msg)
        return {'error': {'message': msg, 'type': 'invalid_response'}}
    if isinstance(res, dict) and isinstance(res.get('error'), dict) and res['error'].get('type') == 'invalid_response':
        logger.warning('[Anthropic] invalid non-stream response: %s', res['error'].get('message', ''))
    return res
