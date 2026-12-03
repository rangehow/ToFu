"""Quote replies: resolution & rendering (docs/CHANNELS.md C13, single-path Rust cutover)."""
from __future__ import annotations

from dataclasses import asdict, dataclass, replace
from typing import Any, Protocol

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import ChannelError, ChannelEvent, QuotedMessage, ThreadKey
from lib.log import get_logger

logger = get_logger(__name__)
_CONST_NAMES = frozenset({'QUOTE_PREFIX', 'UNREADABLE_PREFIX', 'RECALLED_TEXT', 'EDITED_LABEL',
                          'AUTHOR_LABELS', 'UNREADABLE_TEXT'})


def __getattr__(name: str):
    if name in _CONST_NAMES:
        return _rust('channels.quotes.constants', {})[name]
    raise AttributeError(f'module {__name__!r} has no attribute {name!r}')


class LookupUnavailable(ChannelError):
    def __init__(self, message: str = 'The channel session is not connected'):
        super().__init__('lookup_unavailable', message)


@dataclass(frozen=True)
class LookupAnswer:
    found: bool
    message: QuotedMessage | None = None


class MessageLookup(Protocol):
    def lookup_message(self, thread: ThreadKey, message_id: str, seq: str) -> LookupAnswer | None: ...


@dataclass(frozen=True)
class Quote:
    state: str
    message_id: str = ''
    event_id: str = ''
    author: str = 'unknown'
    source: str = ''
    sender_id: str = ''
    sender_name: str = ''
    sender_kind: str = ''
    sent_at_ms: int | None = None
    text: str = ''
    attachments: tuple[tuple[str, str], ...] = ()
    edited: bool = False
    reason: str = ''
    detail: str = ''


def _quote_to_dict(q: Quote) -> dict[str, Any]:
    d = asdict(q)
    d['attachments'] = [[k, n] for k, n in q.attachments]
    return d


def _quote_from_dict(d: dict[str, Any]) -> Quote:
    return Quote(**{**d, 'attachments': tuple((a[0], a[1]) for a in d.get('attachments') or ()), 'edited': bool(d['edited'])})


def _copy_to_dict(copy: QuotedMessage) -> dict[str, Any]:
    return {'sender_id': copy.sender_id, 'sender_name': copy.sender_name, 'sender_kind': copy.sender_kind,
            'sent_at_ms': copy.sent_at_ms, 'text': copy.text, 'recalled': copy.recalled,
            'host_sent': copy.host_sent, 'marker': copy.marker,
            'attachments': [{'kind': a.kind, 'name': a.name} for a in copy.attachments]}


def resolve(store, event: ChannelEvent, *, owner_uid: str, lookup: MessageLookup | None = None) -> Quote | None:
    message_id, copy = event.reply_to_message_id or event.reply_to_external_id, event.quoted
    if not message_id and copy is None:
        return None
    external = event.reply_to_external_id or ((store.provider_message_alias(event.channel, message_id) or '') if message_id else '')
    found = Quote(state='unreadable', message_id=message_id, event_id=f'{event.thread}/{external}' if external else '')
    marker = store.echo_item(event.channel, external_id=message_id) if message_id else None
    if not marker and message_id and event.channel == 'wechat':
        from lib.channels.outbox import acknowledged_wechat_part
        marker = acknowledged_wechat_part(store, event.thread, message_id)
    if not marker and copy is not None and owner_uid and copy.sender_id == owner_uid and copy.marker:
        marker = copy.marker
    sent_wire = None
    if marker:
        from lib.channels import outbox
        sent = outbox.sent_message(store, marker, message_id, thread=event.thread)
        if sent is not None:
            sent_wire = {'text': sent[0], 'attachments': [[a[0], a[1]] for a in sent[1]], 'sent_at_ms': sent[2]}
    record = store.event(event.thread, external) if sent_wire is None and external else None
    step = _rust('channels.quotes.resolve_outbox_or_record', {
        'found': _quote_to_dict(found), 'owner_uid': owner_uid, 'marker': marker or '',
        'copy': _copy_to_dict(copy) if copy is not None else None, 'sent': sent_wire, 'record': record,
    })
    if step['done']:
        return _quote_from_dict(step['quote'])
    tofu = bool(step['tofu'])
    unreadable = replace(found, author='tofu' if tofu else 'unknown')
    if lookup is None:
        return replace(unreadable, reason='not_recorded')
    try:
        answer = lookup.lookup_message(event.thread, found.message_id, event.reply_to_external_id)
    except LookupUnavailable as error:
        return replace(unreadable, reason='lookup_unavailable', detail=error.code)
    except Exception as error:
        data, raw_code = getattr(error, 'data', None), getattr(error, 'code', None)
        code = _rust('channels.quotes.failure_code', {
            'data_code': str(data['code']) if isinstance(data, dict) and data.get('code') else None,
            'code_int': raw_code if isinstance(raw_code, int) and not isinstance(raw_code, bool) else None,
            'code_str': raw_code if isinstance(raw_code, str) else None, 'type_name': type(error).__name__,
        })['code']
        logger.info('[Channels] quoted message lookup failed event=%s quoted=%s: %s', event.event_id, found.message_id, code)
        return replace(unreadable, reason='lookup_failed', detail=code)
    if answer is None:
        return replace(unreadable, reason='not_recorded')
    if not answer.found or answer.message is None:
        return replace(unreadable, reason='not_found')
    copy = answer.message
    tofu = tofu or (bool(owner_uid) and copy.sender_id == owner_uid and (copy.host_sent or bool(copy.marker)))
    return _quote_from_dict(_rust('channels.quotes.from_copy', {
        'found': _quote_to_dict(found), 'copy': _copy_to_dict(copy),
        'owner_uid': owner_uid, 'tofu': tofu, 'source': 'lookup',
    })['quote'])


def quote_text(owner: int, quote: Quote) -> str:
    from lib.tools.result_value import INLINE_LIMIT
    spilled_ref: str | None = None
    if quote.state == 'resolved' and len(quote.text) > INLINE_LIMIT:
        try:
            from lib.tools.result_value import capture_result, persist_result
            spilled_ref = persist_result(capture_result(quote.text), user_id=owner)
        except Exception:
            logger.warning('[Channels] oversized quote spill failed quoted=%s', quote.message_id, exc_info=True)
    return _rust('channels.quotes.render_text', {
        'quote': _quote_to_dict(quote), 'inline_limit': int(INLINE_LIMIT), 'spilled_ref': spilled_ref,
    })['text']


__all__ = ['AUTHOR_LABELS', 'EDITED_LABEL', 'LookupAnswer', 'LookupUnavailable', 'MessageLookup', 'Quote',
           'RECALLED_TEXT', 'UNREADABLE_PREFIX', 'UNREADABLE_TEXT', 'quote_text', 'resolve']
