"""lib/llm/body/_canonical_wire.py — canonical wire-order normalization (Rust-backed)."""

from __future__ import annotations

from lib.llm._rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = ['canonicalize_message_order', 'canonicalize_messages_inplace']

# Contract key order declarations (verified by tofu-xtask and mirrored in Rust).
_MESSAGE_KEY_ORDER = (
    'role',
    'content',
    'reasoning_content',
    'thinking_signature',
    'reasoning_details',
    'tool_calls',
    'tool_call_id',
    'name',
    'extra_content',
)
_TOOLCALL_KEY_ORDER = ('id', 'type', 'function', 'extra_content')
_FUNCTION_KEY_ORDER = ('name', 'arguments')
_REASONING_DETAIL_KEY_ORDER = ('type', 'thinking', 'signature')


def canonicalize_message_order(msg: dict) -> dict:
    """Return a NEW message dict with keys in canonical wire order."""
    if not isinstance(msg, dict):
        return msg
    return _rust_call("wire_canonicalize_message", {"message": msg})


def canonicalize_messages_inplace(messages: list) -> None:
    """Replace each dict in ``messages`` with its canonical-key-order form."""
    if not isinstance(messages, list) or not messages:
        return
    if all(isinstance(m, dict) for m in messages):
        messages[:] = _rust_call("wire_canonicalize_messages", {"messages": messages})
        return
    for i, msg in enumerate(messages):
        if isinstance(msg, dict):
            messages[i] = canonicalize_message_order(msg)
