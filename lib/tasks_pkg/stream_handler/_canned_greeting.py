"""Canned-greeting upstream-artifact detector (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)

_CANNED_GREETING_MAX_CHARS = 60
_SMALLTALK_MAX_CHARS = 30


def _message_text(content) -> str:
    return str(
        _rust_bridge.call('stream_handler.message_text', {'content': content}, sanitize=True)
    )


def _user_own_text(content) -> str:
    return str(
        _rust_bridge.call('stream_handler.user_own_text', {'content': content}, sanitize=True)
    )


def last_user_is_smalltalk(messages: list) -> bool:
    return bool(
        _rust_bridge.call(
            'stream_handler.last_user_is_smalltalk',
            {'messages': list(messages or [])},
            sanitize=True,
        )
    )


def is_canned_greeting_reply(content, messages) -> bool:
    text = (content or '').strip() if isinstance(content, str) else ''
    if not text or len(text) > _CANNED_GREETING_MAX_CHARS:
        return False
    if not messages:
        logger.debug('[canned-greeting] messages unavailable — not retrying (fail-safe): %.60s', text)
        return False
    return bool(
        _rust_bridge.call(
            'stream_handler.is_canned_greeting_reply',
            {'content': text, 'messages': list(messages)},
            sanitize=True,
        )
    )
