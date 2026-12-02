"""Pre-/post-processing passes for the conversation message builder (Rust-backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def _same_logical_user_turn(left: dict, right: dict) -> bool:
    return bool(
        _rust_bridge.call(
            'conv_message_builder.same_logical_user_turn',
            {'left': left, 'right': right},
            sanitize=True,
        )
    )


def _dedup_duplicate_user_messages(src: list[dict]) -> list[dict]:
    """Drop duplicate user rows that represent the same logical send turn."""
    if not src:
        return src
    res = _rust_bridge.call(
        'conv_message_builder.dedup_duplicate_user_messages',
        {'messages': src},
        sanitize=True,
    )
    dropped = int(res.get('dropped') or 0)
    if dropped:
        logger.warning(
            '[MsgBuilder] Collapsed %d duplicate same-turn user '
            'row(s) — prevented doubled user turn in context',
            dropped,
        )
    return list(res.get('messages') or [])


def _collapse_historical_flow_sessions(src: list[dict]) -> list[dict]:
    """Replace completed Flow sessions with their last worker output."""
    if not src:
        return src
    return list(
        _rust_bridge.call(
            'conv_message_builder.collapse_historical_flow_sessions',
            {'messages': src},
            sanitize=True,
        )
    )


def _merge_consecutive_same_role(messages: list) -> None:
    """Merge consecutive same-role messages in-place."""
    if len(messages) < 2:
        return
    from lib.tasks_pkg.compaction._history import history_entries, make_history_carrier

    i = len(messages) - 1
    while i > 0:
        prev_h = history_entries(messages[i - 1])
        curr_h = history_entries(messages[i])
        if prev_h and curr_h:
            carrier = make_history_carrier(prev_h + curr_h)
            attachment_chars = (
                int(messages[i - 1].get('_attachmentTextChars') or 0)
                + int(messages[i].get('_attachmentTextChars') or 0)
            )
            if attachment_chars:
                carrier['_attachmentTextChars'] = attachment_chars
            messages[i - 1] = carrier
            messages.pop(i)
        i -= 1

    merged = _rust_bridge.call(
        'conv_message_builder.merge_consecutive_same_role',
        {'messages': messages},
        sanitize=True,
    )
    messages[:] = list(merged)
