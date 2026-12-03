"""Channel protocol codec: protocol objects <-> core shapes (single-path Rust cutover)."""
from __future__ import annotations

import time
from collections.abc import Callable, Mapping
from dataclasses import asdict
from typing import Any

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import ChannelChange, ChannelEvent, ChannelMedia, QuotedAttachment, QuotedMessage, ThreadKey
from lib.channels.protocol.contract import LEGACY

DEFERRED_SEND_CODES = frozenset(LEGACY['deferredSendCodes'])


def _thread(data: dict[str, Any]) -> ThreadKey:
    return ThreadKey(data['channel'], data['kind'], data['external_id'])


def _quoted_from_dict(d: dict[str, Any]) -> QuotedMessage:
    return QuotedMessage(**{**d, 'attachments': tuple(QuotedAttachment(**a) for a in d.get('attachments') or ())})


def _quoted_to_dict(q: QuotedMessage) -> dict[str, Any]:
    d = asdict(q)
    d['attachments'] = [{**a, 'size_bytes': int(a['size_bytes']), 'duration_s': int(a['duration_s'])}
                        for a in d['attachments']]
    return d


def thread_key(channel: str, ref: Mapping[str, Any]) -> ThreadKey:
    return _thread(_rust('channels.codec.thread_key', {'channel': channel, 'ref': dict(ref)}))


def thread_ref(key: ThreadKey, title: str = '') -> dict[str, Any]:
    return _rust('channels.codec.thread_ref', {'thread': str(key), 'title': title})['ref']


def external_id(channel: str, message: Mapping[str, Any], *, store=None, clock: Callable[[], float] = time.time) -> str:
    payload: dict[str, Any] = {'message': dict(message)}
    if store is not None and not message.get('seq') and message.get('timeMs') is None:
        payload['clock_seconds'] = int(clock())
    res = _rust('channels.codec.external_id_pure', payload)
    if res['kind'] == 'seq' or store is None:
        return res['external_id']
    return store.provider_message_id(channel, res['ident'], lambda: res['external_id'])


def quoted_from_protocol(message: Mapping[str, Any]) -> QuotedMessage:
    return _quoted_from_dict(_rust('channels.codec.quoted_from_protocol', {'message': dict(message)})['quoted'])


def quoted_to_protocol(quoted: QuotedMessage) -> dict[str, Any]:
    return _rust('channels.codec.quoted_to_protocol', {'quoted': _quoted_to_dict(quoted)})['message']


def event_from_envelope(channel: str, envelope: Mapping[str, Any], *, store=None) -> ChannelEvent:
    ext = external_id(channel, envelope['message'], store=store) if envelope.get('type') == 'message' else ''
    d = _rust('channels.codec.event_from_envelope', {'channel': channel, 'envelope': dict(envelope), 'external_id': ext})['event']
    return ChannelEvent(**{
        **d, 'thread': _thread(d['thread']), 'mentioned_ids': tuple(d['mentioned_ids']),
        'quoted': _quoted_from_dict(d['quoted']) if d.get('quoted') is not None else None,
        'media': tuple(ChannelMedia(**m) for m in d.get('media') or ()),
    })


def change_from_envelope(channel: str, envelope: Mapping[str, Any], *, store=None) -> ChannelChange:
    target = envelope.get('target') or {}
    resolved = (str(target['seq']) if target.get('seq')
                else (store.provider_message_alias(channel, str(target['messageId'])) or '')
                if store is not None and target.get('messageId') else '')
    d = _rust('channels.codec.change_from_envelope', {
        'channel': channel, 'envelope': dict(envelope), 'resolved_target': resolved,
    })['change']
    return ChannelChange(**{**d, 'thread': _thread(d['thread'])})


def envelope_from_event(event: ChannelEvent, *, source: str = 'live',
                        locator: Callable[[ChannelMedia], str] | None = None) -> dict[str, Any]:
    d = asdict(event)
    d.update(thread=str(event.thread), sent_at_ms=int(event.sent_at_ms), mentioned_ids=list(event.mentioned_ids),
             quoted=_quoted_to_dict(event.quoted) if event.quoted is not None else None,
             media=[{'kind': m.kind, 'name': m.name, 'mime_type': m.mime_type, 'size_bytes': int(m.size_bytes),
                     'duration_s': int(m.duration_s), 'locator': locator(m) if locator is not None else m.source}
                    for m in event.media])
    return _rust('channels.codec.envelope_from_event', {'event': d, 'source': source})['envelope']


def receipt_from_legacy(intent: Mapping[str, Any], result: Mapping[str, Any]) -> dict[str, Any]:
    return _rust('channels.codec.receipt_from_legacy', {'intent': dict(intent), 'result': dict(result)})['receipt']


def legacy_from_receipt(receipt: Mapping[str, Any]) -> dict[str, Any]:
    return _rust('channels.codec.legacy_from_receipt', {'receipt': dict(receipt)})['result']


def health_from_legacy(state: str, detail: str = '', *, at_ms: int) -> dict[str, Any] | None:
    return _rust('channels.codec.health_from_legacy', {'state': state, 'detail': detail, 'at_ms': int(at_ms)})['health']


def legacy_from_health(health: Mapping[str, Any]) -> tuple[str, str]:
    res = _rust('channels.codec.legacy_from_health', {'health': dict(health)})
    return res['state'], res['detail']


__all__ = ['DEFERRED_SEND_CODES', 'change_from_envelope', 'envelope_from_event', 'event_from_envelope', 'external_id',
           'health_from_legacy', 'legacy_from_health', 'legacy_from_receipt', 'quoted_from_protocol',
           'quoted_to_protocol', 'receipt_from_legacy', 'thread_key', 'thread_ref']
