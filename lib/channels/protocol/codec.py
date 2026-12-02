"""Channel protocol codec: protocol objects <-> the core's shapes (single-path Rust cutover)."""
from __future__ import annotations

import time
from collections.abc import Callable, Mapping
from typing import Any

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import (
    ChannelChange, ChannelEvent, ChannelMedia, QuotedAttachment, QuotedMessage, ThreadKey,
)
from lib.channels.protocol.contract import LEGACY

DEFERRED_SEND_CODES = frozenset(LEGACY['deferredSendCodes'])


def _thread_from_dict(data: dict[str, Any]) -> ThreadKey:
    return ThreadKey(data['channel'], data['kind'], data['external_id'])


def _quoted_from_dict(data: dict[str, Any]) -> QuotedMessage:
    return QuotedMessage(
        sender_id=data['sender_id'], sender_name=data['sender_name'],
        sender_kind=data['sender_kind'], sent_at_ms=data['sent_at_ms'],
        text=data['text'],
        attachments=tuple(
            QuotedAttachment(a['kind'], a['name'], mime_type=a['mime_type'],
                             size_bytes=a['size_bytes'], duration_s=a['duration_s'])
            for a in data.get('attachments') or ()),
        marker=data['marker'], host_sent=data['host_sent'], recalled=data['recalled'])


def _quoted_to_dict(quoted: QuotedMessage) -> dict[str, Any]:
    return {
        'sender_id': quoted.sender_id, 'sender_name': quoted.sender_name,
        'sender_kind': quoted.sender_kind, 'sent_at_ms': quoted.sent_at_ms,
        'text': quoted.text,
        'attachments': [
            {'kind': a.kind, 'name': a.name, 'mime_type': a.mime_type,
             'size_bytes': int(a.size_bytes), 'duration_s': int(a.duration_s)}
            for a in quoted.attachments],
        'marker': quoted.marker, 'host_sent': quoted.host_sent, 'recalled': quoted.recalled,
    }


def thread_key(channel: str, ref: Mapping[str, Any]) -> ThreadKey:
    return _thread_from_dict(_rust('channels.codec.thread_key', {
        'channel': channel, 'ref': dict(ref),
    }))


def thread_ref(key: ThreadKey, title: str = '') -> dict[str, Any]:
    return _rust('channels.codec.thread_ref', {'thread': str(key), 'title': title})['ref']


def external_id(channel: str, message: Mapping[str, Any], *, store=None,
                clock: Callable[[], float] = time.time) -> str:
    payload: dict[str, Any] = {'message': dict(message)}
    if store is not None and not message.get('seq') and message.get('timeMs') is None:
        payload['clock_seconds'] = int(clock())
    res = _rust('channels.codec.external_id_pure', payload)
    if res['kind'] == 'seq' or store is None:
        return res['external_id']
    return store.provider_message_id(channel, res['ident'], lambda: res['external_id'])


def quoted_from_protocol(message: Mapping[str, Any]) -> QuotedMessage:
    return _quoted_from_dict(_rust('channels.codec.quoted_from_protocol', {
        'message': dict(message),
    })['quoted'])


def quoted_to_protocol(quoted: QuotedMessage) -> dict[str, Any]:
    return _rust('channels.codec.quoted_to_protocol', {
        'quoted': _quoted_to_dict(quoted),
    })['message']


def event_from_envelope(channel: str, envelope: Mapping[str, Any], *, store=None) -> ChannelEvent:
    ext = external_id(channel, envelope['message'], store=store) if envelope.get('type') == 'message' else ''
    data = _rust('channels.codec.event_from_envelope', {
        'channel': channel, 'envelope': dict(envelope), 'external_id': ext,
    })['event']
    return ChannelEvent(
        thread=_thread_from_dict(data['thread']), external_id=data['external_id'],
        sender_id=data['sender_id'], sender_name=data['sender_name'], sender_kind=data['sender_kind'],
        text=data['text'], sent_at_ms=data['sent_at_ms'], thread_title=data['thread_title'],
        mentioned_ids=tuple(data['mentioned_ids']), mentions_all=data['mentions_all'],
        reply_to_external_id=data['reply_to_external_id'],
        reply_to_sender_id=data['reply_to_sender_id'],
        reply_to_message_id=data['reply_to_message_id'],
        quoted=_quoted_from_dict(data['quoted']) if data.get('quoted') is not None else None,
        client_id=data['client_id'], outbox_marker=data['outbox_marker'],
        own_connection=data['own_connection'], host_sent=data['host_sent'], url=data['url'],
        media=tuple(
            ChannelMedia(m['kind'], m['name'], mime_type=m['mime_type'],
                         size_bytes=m['size_bytes'], duration_s=m['duration_s'], source=m['source'])
            for m in data.get('media') or ()))


def change_from_envelope(channel: str, envelope: Mapping[str, Any], *, store=None) -> ChannelChange:
    target = envelope.get('target') or {}
    if target.get('seq'):
        resolved = str(target['seq'])
    elif store is not None and target.get('messageId'):
        resolved = store.provider_message_alias(channel, str(target['messageId'])) or ''
    else:
        resolved = ''
    data = _rust('channels.codec.change_from_envelope', {
        'channel': channel, 'envelope': dict(envelope), 'resolved_target': resolved,
    })['change']
    return ChannelChange(
        kind=data['kind'], thread=_thread_from_dict(data['thread']), target=data['target'],
        change_id=data['change_id'], sender_id=data['sender_id'],
        text=data['text'], sent_at_ms=data['sent_at_ms'])


def envelope_from_event(event: ChannelEvent, *, source: str = 'live',
                        locator: Callable[[ChannelMedia], str] | None = None) -> dict[str, Any]:
    ev_dict = {
        'thread': str(event.thread), 'external_id': event.external_id,
        'sent_at_ms': int(event.sent_at_ms), 'client_id': event.client_id,
        'text': event.text, 'mentioned_ids': list(event.mentioned_ids),
        'mentions_all': event.mentions_all,
        'reply_to_external_id': event.reply_to_external_id,
        'reply_to_message_id': event.reply_to_message_id,
        'reply_to_sender_id': event.reply_to_sender_id,
        'quoted': _quoted_to_dict(event.quoted) if event.quoted is not None else None,
        'media': [
            {'kind': item.kind, 'name': item.name, 'mime_type': item.mime_type,
             'size_bytes': int(item.size_bytes), 'duration_s': int(item.duration_s),
             'locator': locator(item) if locator is not None else item.source}
            for item in event.media],
        'thread_title': event.thread_title, 'sender_id': event.sender_id,
        'sender_name': event.sender_name, 'sender_kind': event.sender_kind,
        'outbox_marker': event.outbox_marker, 'own_connection': event.own_connection,
        'host_sent': event.host_sent, 'url': event.url,
    }
    return _rust('channels.codec.envelope_from_event', {
        'event': ev_dict, 'source': source,
    })['envelope']


def receipt_from_legacy(intent: Mapping[str, Any], result: Mapping[str, Any]) -> dict[str, Any]:
    return _rust('channels.codec.receipt_from_legacy', {
        'intent': dict(intent), 'result': dict(result),
    })['receipt']


def legacy_from_receipt(receipt: Mapping[str, Any]) -> dict[str, Any]:
    return _rust('channels.codec.legacy_from_receipt', {
        'receipt': dict(receipt),
    })['result']


def health_from_legacy(state: str, detail: str = '', *, at_ms: int) -> dict[str, Any] | None:
    return _rust('channels.codec.health_from_legacy', {
        'state': state, 'detail': detail, 'at_ms': int(at_ms),
    })['health']


def legacy_from_health(health: Mapping[str, Any]) -> tuple[str, str]:
    res = _rust('channels.codec.legacy_from_health', {'health': dict(health)})
    return res['state'], res['detail']


__all__ = ['DEFERRED_SEND_CODES', 'change_from_envelope', 'envelope_from_event', 'event_from_envelope', 'external_id',
           'health_from_legacy', 'legacy_from_health', 'legacy_from_receipt', 'quoted_from_protocol',
           'quoted_to_protocol', 'receipt_from_legacy', 'thread_key', 'thread_ref']
