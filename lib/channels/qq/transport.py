"""QQ 官方机器人 transport: token, WebSocket gateway and OpenAPI sends (C12, Rust normalization)."""
from __future__ import annotations

import json
import threading
import time
from collections.abc import Mapping
from typing import Any

from lib.channels._rust_bridge import call as _rust
from lib.channels.bots.http import request_json
from lib.channels.bots.platform import Inbound, SessionEnded, failure
from lib.channels.model import QQ, ChannelError, QuotedAttachment, QuotedMessage
from lib.http_transport.interruption import RequestInterruption
from lib.log import get_logger

logger = get_logger(__name__)

CHANNEL = 'qq'
_ERRORS = {code: kind for kind, codes in QQ['sendErrors'].items() for code in codes}
_SEND_CODES = {'invalidInput': 'invalid_input', 'forbidden': 'forbidden', 'rateLimited': 'rate_limited'}
_FATAL_CLOSES = frozenset({4914, 4915})


class QQUnavailable(Exception):
    def __init__(self, detail: str):
        super().__init__(detail)
        self.code = 'qq_unavailable'


def normalize(event: str, data: Mapping[str, Any]) -> Inbound | None:
    res = _rust('channels.qq.normalize', {'event': event, 'data': dict(data)})['inbound']
    if res is None:
        return None
    q = res.get('quoted')
    quoted = None if q is None else QuotedMessage(
        sender_id=q['sender_id'], sender_name=q['sender_name'], sender_kind=q['sender_kind'],
        text=q['text'],
        attachments=tuple(QuotedAttachment(a['kind'], a['name'], mime_type=a['mime_type'], size_bytes=a['size_bytes'])
                          for a in q.get('attachments') or ()))
    return Inbound(
        kind=res['kind'], peer=res['peer'], sender=res['sender'], sender_name=res['sender_name'],
        message_id=res['message_id'], text=res['text'], sent_at_s=res['sent_at_s'], title=res['title'],
        reply=res['reply'], quote_message_id=res['quote_message_id'], quoted=quoted)


def _msg_seq(item_id: str) -> int:
    return int(_rust('channels.qq.msg_seq', {'item_id': item_id})['seq'])


class QQTransport:
    def __init__(self, app_id: str, secret_source, *, api_base: str = QQ['apiBase'],
                 token_url: str = QQ['tokenUrl'], clock=None, heartbeat_s: float | None = None,
                 connect=None, http=request_json):
        self._app_id = app_id
        self._secret = secret_source
        self._api = api_base.rstrip('/')
        self._token_url = token_url
        self._clock = clock or time.time
        self._heartbeat_override = heartbeat_s
        if connect is None:
            from lib.http_transport.websocket import connect_routed as connect
        self._connect = connect
        self._http = http
        self._token_lock = threading.Lock()
        self._token: str | None = None
        self._token_until = 0.0
        self._session_id: str | None = None
        self._seq: int | None = None
        self._bot: dict[str, str] = {}
        self._conn = None
        self._conn_lock = threading.Lock()
        self._closing = threading.Event()
        self._interruption = RequestInterruption()

    def token(self) -> str:
        with self._token_lock:
            now = self._clock()
            if self._token and now < self._token_until - QQ['tokenRefreshLeadS']:
                return self._token
            status, body = self._http('POST', self._token_url,
                                      body={'appId': self._app_id, 'clientSecret': self._secret()})
            if status in (400, 401, 403) or (status == 200 and not body.get('access_token')):
                raise SessionEnded('needs_login', 'QQ refused the AppID or AppSecret')
            if status != 200:
                raise QQUnavailable(f'QQ token endpoint answered HTTP {status}')
            self._token = str(body['access_token'])
            self._token_until = now + int(body.get('expires_in') or 0)
            return self._token

    def _forget_token(self) -> None:
        with self._token_lock:
            self._token = None

    def run(self, sink) -> None:
        from lib.http_transport.outbound import network_interruption
        while not sink.stopped.is_set() and not self._closing.is_set():
            try:
                with network_interruption(self._interruption):
                    token = self.token()
                    status, body = self._http('GET', self._api + '/gateway',
                                              headers={'authorization': f'QQBot {token}'})
            except Exception:
                if self._closing.is_set():
                    return
                raise
            if status in (401, 403):
                raise SessionEnded('needs_login', 'QQ refused the bot token')
            if status != 200 or not body.get('url'):
                raise QQUnavailable(f'QQ gateway lookup answered HTTP {status}')
            if not self._connection(str(body['url']), token, sink):
                return

    def _connection(self, url: str, token: str, sink) -> bool:
        from websockets.exceptions import ConnectionClosed
        beat = threading.Event()
        ready = threading.Event()
        try:
            with self._connect(url) as ws:
                with self._conn_lock:
                    if self._closing.is_set():
                        return False
                    self._conn = ws
                hello = json.loads(ws.recv())
                interval = self._heartbeat_override or (hello.get('d') or {}).get('heartbeat_interval', 0) / 1000
                if self._session_id:
                    ws.send(json.dumps({'op': 6, 'd': {'token': f'QQBot {token}', 'session_id': self._session_id,
                                                       'seq': self._seq}}))
                else:
                    ws.send(json.dumps({'op': 2, 'd': {'token': f'QQBot {token}', 'intents': QQ['intents'],
                                                       'shard': [0, 1], 'properties': {}}}))
                if interval:
                    threading.Thread(target=self._heartbeat, args=(ws, beat, interval), daemon=True,
                                     name=f'qq-heartbeat-{self._app_id}').start()
                for raw in ws:
                    if sink.stopped.is_set():
                        return False
                    frame = json.loads(raw)
                    op = frame.get('op')
                    if op == 0:
                        self._dispatch(frame, sink, ready)
                    elif op == 7:
                        return ready.is_set()
                    elif op == 9:
                        self._session_id, self._seq = None, None
                        return ready.is_set()
        except ConnectionClosed as closed:
            code = getattr(getattr(closed, 'rcvd', None), 'code', None)
            if code in _FATAL_CLOSES:
                raise SessionEnded('needs_login', f'QQ closed the gateway ({code}): the bot is offline or banned')
            if code in (4006, 4007):
                self._session_id, self._seq = None, None
            return ready.is_set() and not sink.stopped.is_set()
        finally:
            beat.set()
            with self._conn_lock:
                self._conn = None
        return ready.is_set() and not sink.stopped.is_set()

    def _dispatch(self, frame: Mapping[str, Any], sink, ready: threading.Event) -> None:
        event, data = frame.get('t'), frame.get('d')
        if event == 'READY':
            self._session_id = str((data or {}).get('session_id') or '') or None
            user = (data or {}).get('user') or {}
            self._bot = {'appId': str(user.get('id') or ''), 'name': str(user.get('username') or '')}
            ready.set()
            sink.connected(self._bot)
        elif event == 'RESUMED':
            ready.set()
            sink.connected(self._bot)
        elif isinstance(data, Mapping):
            message = normalize(str(event), data)
            if message is not None:
                sink.deliver([message])
        if isinstance(frame.get('s'), int):
            self._seq = frame['s']

    def _heartbeat(self, ws, beat: threading.Event, interval: float) -> None:
        while not beat.wait(interval):
            try:
                ws.send(json.dumps({'op': 1, 'd': self._seq}))
            except Exception as exc:
                logger.debug('qq heartbeat stopped: %s', exc)
                return

    def _passive(self, kind: str, reply: Mapping[str, Any]) -> bool:
        return bool(_rust('channels.qq.passive_allowed', {
            'kind': kind, 'reply': dict(reply), 'now_s': float(self._clock()),
        })['allowed'])

    def _post(self, path: str, body: dict[str, Any]) -> tuple[int, dict[str, Any]]:
        token = self.token()
        status, answer = self._http('POST', self._api + path, headers={'authorization': f'QQBot {token}'}, body=body)
        if status == 401:
            self._forget_token()
        return status, answer

    def send(self, kind: str, peer: str, text: str, *, item_id: str,
             reply: Mapping[str, Any]) -> dict[str, Any]:
        path = f'/v2/users/{peer}/messages' if kind == 'uid' else f'/v2/groups/{peer}/messages'
        body: dict[str, Any] = {'content': text, 'msg_type': 0}
        passive = self._passive(kind, reply)
        if passive:
            body.update(msg_id=reply['msgId'], msg_seq=_msg_seq(item_id))
        try:
            status, answer = self._post(path, body)
        except SessionEnded as refused:
            return failure('auth_failed', refused.detail)
        kind_of = _ERRORS.get(answer.get('code'))
        if passive and kind_of == 'passiveExpired':
            reply = {**reply, 'used': QQ['passiveReply'][kind]['replies']}
            passive = False
            status, answer = self._post(path, {'content': text, 'msg_type': 0})
            kind_of = _ERRORS.get(answer.get('code'))
        if status in (200, 201, 202) and not answer.get('code'):
            used = {**reply, 'used': int(reply.get('used') or 0) + 1} if passive else (
                dict(reply) if reply.get('used') is not None else None)
            return {'ok': True, 'externalId': str(answer.get('id') or ''), 'reply': used}
        if kind_of == 'duplicate':
            return {'ok': True, 'externalId': ''}
        if status == 401:
            return failure('auth_failed', 'QQ rejected the bot token')
        if kind_of in _SEND_CODES:
            return failure(_SEND_CODES[kind_of], f'{answer.get("code")} {answer.get("message") or ""}'.strip())
        return failure('unknown', f'HTTP {status} {answer.get("code") or ""}'.strip())

    def close(self) -> None:
        self._closing.set()
        self._interruption.interrupt()
        with self._conn_lock:
            conn = self._conn
        if conn is not None:
            try:
                conn.close()
            except Exception as exc:
                logger.debug('qq transport close failed: %s', exc)


def probe(app_id: str, secret: str, *, token_url: str = QQ['tokenUrl'], http=request_json) -> None:
    try:
        QQTransport(app_id, lambda: secret, token_url=token_url, http=http).token()
    except SessionEnded as refused:
        raise ChannelError('auth_failed', refused.detail) from refused
    except QQUnavailable as error:
        raise ChannelError('qq_unavailable', str(error)) from error


def open_transport(owner: int, account: Mapping[str, Any], *, store=None) -> QQTransport:
    name = str((account.get('credential') or {}).get('name') or '')

    def secret() -> str:
        from lib.credentials_vault import get_entry
        value = get_entry(name) if name else None
        if not value:
            raise SessionEnded('needs_login', 'The QQ AppSecret is missing; add it in Settings')
        return value
    return QQTransport(str(account.get('appId') or ''), secret)


__all__ = ['CHANNEL', 'QQTransport', 'QQUnavailable', 'normalize', 'open_transport', 'probe']
