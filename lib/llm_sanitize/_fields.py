"""API field filtering helpers backed by Rust `tofu-core-utils`."""

import copy

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

# Parsed by packages/tofu-xtask/src/execution_and_tokens.rs — keep verbatim.
_API_MESSAGE_FIELDS = frozenset({
    'role', 'content', 'name',              # standard OpenAI
    'tool_calls', 'tool_call_id',           # tool use
    'reasoning_content',                    # thinking models (vendor extension)
    'thinking_signature',                   # Claude extended-thinking block signature
    'reasoning_details',                    # OpenRouter-style reasoning array
    'cache_control',                        # Anthropic prompt caching
})
_SAME_ROLE_SEAM_HINT_FIELD = '_tofuSameRoleSeam'


def _copy_wire_value(value, memo=None):
    return copy.deepcopy(value, memo)


def _strip_non_api_fields(messages: list, *, carry_same_role_seam_hints: bool = False) -> list:
    """Return a new message list with only API-relevant fields (deep-copied)."""
    plan = _rust_call('ls_strip_non_api_fields', {
        'descriptors': [
            None if not isinstance(msg, dict) else {
                'keys': [k for k in msg if isinstance(k, str)],
                'private_truthy': [
                    k for k, v in msg.items()
                    if isinstance(k, str) and k.startswith('_') and v
                ],
            }
            for msg in messages
        ],
        'carry_same_role_seam_hints': bool(carry_same_role_seam_hints),
    }, strict=False)
    cleaned = []
    for entry in plan['entries']:
        src = messages[entry['index']]
        clean = {
            k: (copy.deepcopy(src[k]) if isinstance(src[k], (list, dict)) else src[k])
            for k in entry['keep_keys']
        }
        if entry.get('add_seam_hint'):
            clean[_SAME_ROLE_SEAM_HINT_FIELD] = True
        cleaned.append(clean)
    if plan['stripped_keys']:
        logger.debug('[build_body] Stripped non-API fields from %d messages: %s',
                     len(messages), ', '.join(plan['stripped_keys']))
    if plan['dropped_messages']:
        logger.warning(
            '[build_body] Dropped %d malformed non-object message carrier(s) '
            'before provider serialization', plan['dropped_messages'])
    return cleaned


def _strip_tool_calls(msg: dict) -> dict:
    return _rust_call('ls_strip_tool_calls', {'message': msg})
