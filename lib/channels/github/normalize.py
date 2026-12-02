"""GitHub payloads -> ``ChannelEvent`` facts (C8, single-path Rust cutover)."""
from __future__ import annotations

from typing import Any

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import GITHUB, ChannelEvent, QuotedMessage, ThreadKey

KIND_OPENING_POST = int(GITHUB['contentKinds']['openingPost'])
KIND_ISSUE_COMMENT = int(GITHUB['contentKinds']['issueComment'])
KIND_REVIEW_COMMENT = int(GITHUB['contentKinds']['reviewComment'])


def external_id(created_ms: int, kind: int, object_id: int) -> str:
    return _rust('channels.github.external_id', {
        'created_ms': int(created_ms), 'kind': int(kind), 'object_id': int(object_id),
    })['external_id']


def marker_suffix(item_id: str) -> str:
    return _rust('channels.github.marker_suffix', {'item_id': item_id})['suffix']


def outbox_marker(body: str) -> str:
    return _rust('channels.github.outbox_marker', {'body': body or ''})['marker']


def mentions(body: str, login: str) -> bool:
    return bool(_rust('channels.github.mentions', {'body': body or '', 'login': login or ''})['mentioned'])


def notification_thread(item: Any) -> tuple[ThreadKey, str, bool] | None:
    res = _rust('channels.github.notification_thread', {'item': item})['result']
    if res is None:
        return None
    th = res['thread']
    return ThreadKey(th['channel'], th['kind'], th['external_id']), res['title'], bool(res['is_pull'])


def issue_event(issue: Any, thread: ThreadKey, identity: dict[str, Any]) -> ChannelEvent | None:
    ev = _rust('channels.github.issue_event', {
        'issue': issue, 'thread': str(thread), 'identity': identity,
    })['event']
    if ev is None:
        return None
    return ChannelEvent(
        thread=thread, external_id=ev['external_id'], sender_id=ev['sender_id'],
        sender_name=ev['sender_name'], text=ev['text'], sent_at_ms=ev['sent_at_ms'],
        thread_title=ev['thread_title'], message_type=ev['message_type'],
        mentioned_ids=tuple(ev['mentioned_ids']), outbox_marker=ev['outbox_marker'], url=ev['url'])


def comment_event(comment: Any, thread: ThreadKey, *, kind: int, identity: dict[str, Any],
                  title: str = '', reply_to: tuple[str, str] = ('', ''),
                  quoted: QuotedMessage | None = None) -> ChannelEvent | None:
    ev = _rust('channels.github.comment_event', {
        'comment': comment, 'thread': str(thread), 'kind': int(kind), 'identity': identity,
        'title': title, 'reply_to_external_id': reply_to[0], 'reply_to_sender_id': reply_to[1],
    })['event']
    if ev is None:
        return None
    return ChannelEvent(
        thread=thread, external_id=ev['external_id'], sender_id=ev['sender_id'],
        sender_name=ev['sender_name'], text=ev['text'], sent_at_ms=ev['sent_at_ms'],
        thread_title=ev['thread_title'], message_type=ev['message_type'],
        mentioned_ids=tuple(ev['mentioned_ids']), reply_to_external_id=ev['reply_to_external_id'],
        reply_to_sender_id=ev['reply_to_sender_id'], quoted=quoted,
        outbox_marker=ev['outbox_marker'], url=ev['url'])


def quoted_comment(comment: Any) -> QuotedMessage | None:
    q = _rust('channels.github.quoted_comment', {'comment': comment})['quoted']
    if q is None:
        return None
    return QuotedMessage(
        sender_id=q['sender_id'], sender_name=q['sender_name'], sender_kind=q['sender_kind'],
        sent_at_ms=q['sent_at_ms'], text=q['text'], marker=q['marker'])


def comment_reference(comment: Any, kind: int) -> tuple[str, str]:
    res = _rust('channels.github.comment_reference', {'comment': comment, 'kind': int(kind)})
    return res['external_id'], res['author_id']


__all__ = ['KIND_ISSUE_COMMENT', 'KIND_OPENING_POST', 'KIND_REVIEW_COMMENT', 'comment_event',
           'comment_reference', 'external_id', 'issue_event', 'marker_suffix', 'mentions',
           'notification_thread', 'outbox_marker', 'quoted_comment']
