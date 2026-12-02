"""Deterministic channel policy: modes, reply policies and event classification (single-path Rust cutover)."""
from __future__ import annotations

from typing import Any

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import ChannelEvent, ThreadKey


def is_command_chat(thread: ThreadKey | str, account: dict[str, Any] | None) -> bool:
    return bool(_rust('channels.policy.is_command_chat', {
        'thread': str(thread), 'account': account,
    })['result'])


def effective_mode(thread: ThreadKey, record: dict[str, Any] | None,
                   account: dict[str, Any] | None) -> str:
    return _rust('channels.policy.effective_mode', {
        'thread': str(thread), 'record': record, 'account': account,
    })['mode']


def effective_reply_policy(record: dict[str, Any] | None) -> str:
    return _rust('channels.policy.effective_reply_policy', {'record': record})['reply_policy']


def robot_thread(account: dict[str, Any] | None) -> str:
    from lib.channels.adapters import installed_channel_adapters
    account = account or {}
    chat = str(account.get('commandChat') or '')
    if not chat or ThreadKey.parse(chat).kind != 'gid':
        return ''
    robots = (adapter.command_chat_robot(account) for adapter in installed_channel_adapters().values())
    return chat if any(robot is not None for robot in robots) else ''


def owner_uid(account: dict[str, Any] | None) -> str:
    return _rust('channels.policy.owner_uid', {'account': account})['uid']


def mentions_owner(event: ChannelEvent, owner: str) -> bool:
    return bool(owner) and (owner in event.mentioned_ids or event.mentions_all)


def replies_to_owner(event: ChannelEvent, owner: str) -> bool:
    return bool(owner) and event.reply_to_sender_id == owner


def has_command_chat(channel: str) -> bool:
    return bool(_rust('channels.policy.has_command_chat', {'channel': channel})['has_command_chat'])


def classify(event: ChannelEvent, mode: str, owner: str, *, robot_chat: bool = False) -> str:
    return _rust('channels.policy.classify', {
        'channel': event.channel,
        'is_private': event.thread.is_private,
        'sender_id': event.sender_id,
        'sender_kind': event.sender_kind,
        'mentioned_ids': list(event.mentioned_ids),
        'mentions_all': bool(event.mentions_all),
        'reply_to_sender_id': event.reply_to_sender_id,
        'mode': mode,
        'owner': owner,
        'robot_chat': bool(robot_chat),
    })['disposition']


__all__ = ['classify', 'effective_mode', 'effective_reply_policy', 'has_command_chat',
           'is_command_chat', 'mentions_owner', 'owner_uid', 'replies_to_owner']
