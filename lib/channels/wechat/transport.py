"""微信 ClawBot iLink transport: long-poll ingress and replies (C12, Rust inbound normalization)."""
from __future__ import annotations

import mimetypes
from collections.abc import Mapping
from typing import Any

from lib.channels._rust_bridge import call as _rust
from lib.channels.bots.http import is_timeout, request_json
from lib.channels.bots.platform import Inbound, SessionEnded, failure
from lib.channels.media import safe_media_name
from lib.channels.model import WECHAT, QuotedAttachment, QuotedMessage
from lib.channels.wechat import admission, files, protocol
from lib.http_transport.interruption import RequestInterruption
from lib.log import get_logger

logger = get_logger(__name__)

CHANNEL = 'wechat'


class WeChatUnavailable(Exception):
    def __init__(self, detail: str):
        super().__init__(detail)
        self.code = 'wechat_unavailable'


def _collect_file_mimes(items: Any) -> dict[str, str]:
    out: dict[str, str] = {}
    for item in items or ():
        if not isinstance(item, Mapping):
            continue
        for candidate in (item, (item.get('ref_msg') or {}).get('message_item')
                          if isinstance(item.get('ref_msg'), Mapping) else None):
            if isinstance(candidate, Mapping) and candidate.get('type') == 4:
                fobj = candidate.get('file_item')
                fname = safe_media_name(fobj.get('file_name') if isinstance(fobj, Mapping) else None, 'attachment')
                out[fname] = mimetypes.guess_type(fname)[0] or 'application/octet-stream'
    return out


def normalize(message: Mapping[str, Any]) -> Inbound | None:
    data = _rust('channels.wechat.normalize_inbound', {
        'message': dict(message), 'file_mimes': _collect_file_mimes(message.get('item_list')),
    })['inbound']
    if data is None:
        return None
    q = data.get('quoted')
    quoted = None if q is None else QuotedMessage(
        sender_id=q['sender_id'], sender_name=q['sender_name'], sender_kind=q['sender_kind'],
        sent_at_ms=q['sent_at_ms'], text=q['text'],
        attachments=tuple(QuotedAttachment(a['kind'], a['name'], a['mime_type'], a['size_bytes'])
                          for a in q.get('attachments') or ()))
    media = tuple(m for m in (files._media_from_rust(x) for x in data.get('media') or ()) if m is not None)
    return Inbound(
        kind=data['kind'], peer=data['peer'], sender=data['sender'], sender_name=data['sender_name'],
        message_id=data['message_id'], text=data['text'], media=media, sent_at_s=data['sent_at_s'],
        reply=data['reply'], quote_message_id=data['quote_message_id'], quoted=quoted)


class WeChatTransport:
    def __init__(self, token_source, *, api_base: str = WECHAT['apiBase'], cursor: str = '',
                 http=request_json, cdn=files.http_request):
        self._token = token_source
        self._api = api_base.rstrip('/')
        self._cursor = cursor
        self._http = http
        self._cdn = cdn
        self._closing = False
        self._interruption = RequestInterruption()

    def run(self, sink) -> None:
        from lib.http_transport.outbound import network_interruption
        hold_ms = WECHAT['longPollMs']
        connected = False
        while not sink.stopped.is_set() and not self._closing:
            try:
                with network_interruption(self._interruption):
                    status, body = self._http(
                        'POST', self._api + '/ilink/bot/getupdates', headers=protocol.bot_headers(self._token()),
                        body={'get_updates_buf': self._cursor, 'base_info': protocol.base_info()},
                        timeout=hold_ms / 1000)
            except Exception as error:
                if self._closing:
                    return
                if is_timeout(error):
                    continue
                raise
            if sink.stopped.is_set() or self._closing:
                return
            if status in (401, 403):
                raise SessionEnded('needs_login', '微信 refused the bot token; scan a new login code in Settings')
            if status != 200:
                raise WeChatUnavailable(f'iLink getupdates answered HTTP {status}')
            code = body.get('ret') or body.get('errcode') or 0
            if code == WECHAT['sessionExpiredCode']:
                raise SessionEnded('needs_login', '微信 ended the bot session; scan a new login code in Settings')
            if code:
                raise WeChatUnavailable(f'iLink getupdates returned {code}')
            if not connected:
                connected = True
                sink.connected({})
            if isinstance(body.get('longpolling_timeout_ms'), int) and body['longpolling_timeout_ms'] > 0:
                hold_ms = body['longpolling_timeout_ms']
            messages = body.get('msgs') or []
            batch = [message for message in (normalize(item) for item in messages) if message]
            if messages:
                logger.info('[Channels] wechat getupdates returned %d message(s), %d from users',
                            len(messages), len(batch))
            cursor = str(body.get('get_updates_buf') or '') or self._cursor
            if batch or cursor != self._cursor:
                sink.deliver(batch, {'cursor': cursor})
                self._cursor = cursor

    def send(self, kind: str, peer: str, text: str, *, item_id: str,
             reply: Mapping[str, Any], before_submit=None) -> dict[str, Any]:
        context = str(reply.get('contextToken') or '')
        if kind != 'uid' or not context:
            return failure('unsupported_target', '微信 replies only to a chat that wrote to the bot')
        try:
            token = self._token()
        except SessionEnded:
            return failure('auth_failed', '微信 bot token unavailable')
        return self._send_item(peer, context, item_id, {'type': 1, 'text_item': {'text': text}}, token, before_submit)

    def send_attachment(self, kind: str, peer: str, path: str, *, item_id: str, reply: Mapping[str, Any],
                        before_submit=None, before_transfer=None) -> dict:
        context = str(reply.get('contextToken') or '')
        if kind != 'uid' or not context:
            return failure('unsupported_target', '微信 files require a private chat with an inbound context')
        try:
            token = self._token()
        except SessionEnded:
            return failure('auth_failed', '微信 bot token unavailable')
        if not token:
            return failure('auth_failed', '微信 bot token unavailable')
        item = files.upload(self._http, self._api, token, peer, path, cdn=self._cdn, authorize=before_transfer)
        if item.get('ok') is False:
            return item
        return self._send_item(peer, context, item_id, item, token, before_submit)

    def download_media(self, item, path: str) -> dict:
        return files.download(item, path, cdn=self._cdn)

    def _send_item(self, peer: str, context: str, item_id: str, item: dict, token: str, before_submit=None) -> dict:
        if not token:
            return failure('auth_failed', '微信 bot token unavailable')
        try:
            status, answer = admission.request(
                self._http, 'POST', self._api + '/ilink/bot/sendmessage',
                headers=protocol.bot_headers(token), require_object=True, authorize=before_submit,
                body={'msg': {'from_user_id': '', 'to_user_id': peer, 'client_id': item_id,
                              'message_type': 2, 'message_state': 2, 'context_token': context,
                              'item_list': [item]},
                      'base_info': protocol.base_info()})
        except admission.RefusedBeforeWire as error:
            return error.receipt
        detail = str(answer.get('errmsg') or answer.get('message') or '').strip()
        if status in (401, 403):
            return failure('auth_failed', f'HTTP {status}' + (f': {detail}' if detail else ''))
        if status != 200:
            return failure('unknown', f'HTTP {status}' + (f': {detail}' if detail else ''))
        refusal = protocol.send_refusal(answer.get('ret') or answer.get('errcode') or 0, detail)
        if refusal is not None:
            return failure(*refusal)
        if item['type'] == 4 and answer.get('ret') != 0 and not answer.get('message_id'):
            return failure('unknown', '微信 did not explicitly acknowledge the file message')
        return {'ok': True, 'externalId': str(answer.get('message_id') or '')}

    def close(self) -> None:
        self._closing = True
        self._interruption.interrupt()


class LoginTransport:
    def __init__(self, owner: int, store, *, qrcode: str, api_base: str = WECHAT['apiBase']):
        self._owner, self._store, self._api = owner, store, api_base
        self._qrcode = qrcode
        self._inner: WeChatTransport | None = None
        self._closing = False
        self._interruption = RequestInterruption()

    def run(self, sink) -> None:
        from lib.channels.wechat.login import complete
        from lib.http_transport.outbound import network_interruption
        try:
            with network_interruption(self._interruption):
                confirmed = complete(self._owner, store=self._store, api_base=self._api, stop=sink.stopped,
                                     expected_qrcode=self._qrcode)
        except Exception:
            if self._closing:
                return
            raise
        if not confirmed or self._closing:
            return
        from lib.channels.bots.session import account_binding
        account = self._store.account(CHANNEL) or {}
        if account.get('login') or not account.get('enabled'):
            return
        sink.binding = account_binding(account)
        self._inner = _polling(account)
        self._inner.run(sink)

    def send(self, kind: str, peer: str, text: str, *, item_id: str, reply: Mapping[str, Any], before_submit=None) -> dict[str, Any]:
        if self._inner is None:
            return failure('not_connected', 'The 微信 login is not complete')
        return self._inner.send(kind, peer, text, item_id=item_id, reply=reply, before_submit=before_submit)

    def send_attachment(self, kind: str, peer: str, path: str, *, item_id: str, reply: Mapping[str, Any],
                        before_submit=None, before_transfer=None) -> dict:
        if self._inner is None:
            return failure('not_connected', 'The 微信 login is not complete')
        return self._inner.send_attachment(kind, peer, path, item_id=item_id, reply=reply,
                                           before_submit=before_submit, before_transfer=before_transfer)

    def download_media(self, item, path: str) -> dict:
        if self._inner is None:
            return {'ok': False, 'detail': '微信 login is not complete'}
        return self._inner.download_media(item, path)

    def close(self) -> None:
        self._closing = True
        self._interruption.interrupt()
        if self._inner is not None:
            self._inner.close()


def _polling(account: Mapping[str, Any]) -> WeChatTransport:
    name = str((account.get('credential') or {}).get('name') or '')

    def token() -> str:
        from lib.credentials_vault import get_entry
        value = get_entry(name) if name else None
        if not value:
            raise SessionEnded('needs_login', 'The 微信 bot token is missing; scan a new login code in Settings')
        return value
    return WeChatTransport(token, api_base=account.get('apiBaseUrl') or WECHAT['apiBase'],
                           cursor=str(account.get('cursor') or ''))


def open_transport(owner: int, account: Mapping[str, Any], *, store=None):
    if (account.get('login') or {}).get('state') in ('waiting', 'scanned'):
        return LoginTransport(owner, store, qrcode=str(account['login'].get('qrcode') or ''),
                              api_base=account.get('apiBaseUrl') or WECHAT['apiBase'])
    return _polling(account)


__all__ = ['CHANNEL', 'LoginTransport', 'WeChatTransport', 'normalize', 'open_transport']
