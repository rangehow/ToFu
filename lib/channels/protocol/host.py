"""Core endpoint of one channel adapter session, and the in-process binding (single-path Rust checks)."""
from __future__ import annotations

import hashlib
import os
import threading
import time
from collections.abc import Callable, Mapping, Sequence
from typing import Any, Protocol

from lib.channels._rust_bridge import call as _rust
from lib.channels.model import ChannelEvent, ChannelMedia, ThreadKey
from lib.channels.protocol.catchup import CatchUp
from lib.channels.protocol.codec import (
    change_from_envelope, event_from_envelope, legacy_from_health, quoted_from_protocol, thread_ref,
)
from lib.channels.protocol.contract import CORE_FEATURES, ERRORS, METHODS, SUPPORTED_VERSIONS, ProtocolError, validate
from lib.channels.store import ChannelStore
from lib.log import get_logger

logger = get_logger(__name__)
_CAPABILITY_PATHS = {name: tuple(spec['capability'].split('.')) for name, spec in METHODS.items() if spec.get('capability')}


class AdapterLink(Protocol):
    def bind(self, host: 'AdapterHost') -> None: ...
    def request(self, method: str, params: dict[str, Any]) -> Any: ...
    def close(self, timeout: float) -> bool: ...


class InProcessLink:
    def __init__(self, adapter):
        self.adapter = adapter

    def bind(self, host: 'AdapterHost') -> None:
        self.adapter.attach(host)

    def request(self, method: str, params: dict[str, Any]) -> Any:
        return getattr(self.adapter, method)(params)

    def close(self, timeout: float) -> bool:
        return True


def _sha256(path: str) -> str:
    digest = hashlib.sha256()
    with open(path, 'rb') as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b''):
            digest.update(chunk)
    return digest.hexdigest()


class AdapterHost:
    def __init__(self, owner: int, channel: str, link: AdapterLink, *, store: ChannelStore | None = None,
                 record_status: bool = True, ingest: Callable[..., Any] | None = None,
                 clock: Callable[[], float] = time.time):
        self.store = store or ChannelStore(owner)
        self.owner, self.channel, self.link = self.store.owner, channel, link
        self.record_status, self._ingest, self._clock = record_status, ingest, clock
        self.descriptor: dict[str, Any] | None = None
        self.version: int | None = None
        self.adapter_info: dict[str, Any] = {}
        self.health_log: list[dict[str, Any]] = []
        self._lock = threading.Lock()
        self.catch_up = CatchUp(self)
        link.bind(self)

    @classmethod
    def from_stdio(cls, owner: int, channel: str, argv: Sequence[str], *, env: Mapping[str, str] | None = None,
                   cwd: str | os.PathLike[str] | None = None, store: ChannelStore | None = None,
                   record_status: bool = True, ingest: Callable[..., Any] | None = None,
                   clock: Callable[[], float] = time.time) -> 'AdapterHost':
        from lib.channels.protocol.stdio import stdio_link
        return cls(owner, channel, stdio_link(argv, env=env, cwd=cwd), store=store,
                   record_status=record_status, ingest=ingest, clock=clock)

    def open(self, account: dict[str, Any] | None = None) -> dict[str, Any]:
        params = validate('InitializeParams', {
            'protocolVersions': list(SUPPORTED_VERSIONS), 'channel': self.channel,
            'account': dict(account or {}), 'coreFeatures': list(CORE_FEATURES)})
        try:
            result = validate('InitializeResult', self.link.request('initialize', params))
            if result['protocolVersion'] not in SUPPORTED_VERSIONS:
                raise ProtocolError(ERRORS['unsupportedProtocolVersion'],
                                    f'The adapter chose protocol version {result["protocolVersion"]}',
                                    data={'supported': list(SUPPORTED_VERSIONS)})
        except ProtocolError as error:
            if error.code == ERRORS['unsupportedProtocolVersion']:
                self.record_health({'state': 'runtime_missing', 'code': 'protocol_version_unsupported',
                                    'detail': str(error), 'atMs': self._now_ms()})
            raise
        if result['capabilities']['channel'] != self.channel:
            raise ProtocolError(ERRORS['invalidParams'], 'The adapter declared another channel')
        self.version, self.descriptor = result['protocolVersion'], result['capabilities']
        self.adapter_info = dict(result['adapter'])
        checkpoint = (self.store.account(self.channel) or {}).get('protocolCheckpoint')
        self.link.request('start', validate('StartParams', {'checkpoint': checkpoint}))
        return self.descriptor

    def close(self, timeout: float) -> bool:
        self.catch_up.stop()
        if self.descriptor is not None:
            try:
                self.call('shutdown', {})
            except Exception as error:
                logger.info('[Channels] %s adapter shutdown request failed: %s', self.channel,
                            getattr(error, 'code', type(error).__name__))
        closed = self.link.close(timeout)
        return self.catch_up.join(timeout) and closed

    def tick(self) -> None:
        self.catch_up.tick()

    def _now_ms(self) -> int:
        return int(self._clock() * 1000)

    def supports(self, method: str) -> bool:
        path = _CAPABILITY_PATHS.get(method)
        return bool(_rust('channels.host.supports', {
            'descriptor': self.descriptor, 'capability_path': list(path) if path is not None else None,
        })['supported'])

    def call(self, method: str, params: dict[str, Any]) -> Any:
        spec = _rust('channels.host.check_call', {'method': method, 'descriptor': self.descriptor})
        return validate(spec['result_def'], self.link.request(method, validate(spec['params_def'], params)))

    def events(self, batch: dict[str, Any], *, advance_watermark: bool = True) -> dict[str, Any]:
        return self.ingest_events(batch, advance_watermark=advance_watermark and not self.catch_up.owed)

    def ingest_events(self, batch: dict[str, Any], *, advance_watermark: bool) -> dict[str, Any]:
        validate('EventBatch', batch)
        if self.descriptor is None:
            raise ProtocolError(ERRORS['notInitialized'], 'The adapter session is not initialized')
        from lib.channels import ingress
        ingest = self._ingest or ingress.ingest_batch
        outcomes: list[str] = []
        messages: list[ChannelEvent] = []

        def flush() -> None:
            if messages:
                outcomes.extend(r.outcome for r in ingest(
                    self.owner, messages, store=self.store, media=self, lookup=self,
                    advance_watermark=advance_watermark))
                messages.clear()

        for envelope in batch['events']:
            if envelope['type'] == 'message':
                messages.append(event_from_envelope(self.channel, envelope, store=self.store))
                continue
            flush()
            outcomes.append(ingress.apply_change(
                self.owner, change_from_envelope(self.channel, envelope, store=self.store), store=self.store).outcome)
        flush()
        if batch.get('checkpoint') is not None:
            cp = batch['checkpoint']
            self.store.update_account(self.channel, lambda a: {**a, 'protocolCheckpoint': cp})
        return validate('EventBatchAck', {'results': [
            {'eventId': env['eventId'], 'outcome': out} for env, out in zip(batch['events'], outcomes)]})

    def health(self, health: dict[str, Any]) -> None:
        connected = _rust('channels.host.check_health', {'health': validate('Health', health)})['connected']
        if connected:
            self.catch_up.owe()
        self.record_health(health)
        if connected:
            self.catch_up.start()

    def record_health(self, health: dict[str, Any]) -> None:
        _rust('channels.host.check_health', {'health': validate('Health', health)})
        with self._lock:
            self.health_log.append(dict(health))
        if self.record_status:
            state, detail = legacy_from_health(health)
            self.store.set_status(self.channel, state, detail,
                                  connected_at_ms=health['atMs'] if health['state'] == 'connected' else None)

    @property
    def last_health(self) -> dict[str, Any] | None:
        with self._lock:
            return dict(self.health_log[-1]) if self.health_log else None

    def download_media(self, item: ChannelMedia, path: str) -> dict[str, Any]:
        if not self.supports('download'):
            return {'ok': False, 'detail': 'this channel cannot download media'}
        res = self.call('download', {'locator': item.source, 'path': path})
        return {'ok': res['ok'], 'contentType': res.get('contentType', ''), 'detail': res.get('detail', '')}

    def lookup_message(self, thread: ThreadKey, message_id: str, seq: str):
        from lib.channels.quotes import LookupAnswer, LookupUnavailable
        if not self.supports('message'):
            return None
        state = (self.last_health or {}).get('state')
        if state is not None and state not in ('connected', 'degraded'):
            raise LookupUnavailable(f'The {self.channel} session is {state}')
        query: dict[str, Any] = {'thread': thread_ref(thread), 'messageId': message_id, **({'seq': seq} if seq else {})}
        result = self.call('message', query)
        if not result['found']:
            return LookupAnswer(False)
        if not result.get('message'):
            raise ProtocolError(ERRORS['invalidParams'], 'A found message carries no message')
        return LookupAnswer(True, quoted_from_protocol(result['message']))

    def identity_for(self, thread: ThreadKey) -> str:
        identities = (self.descriptor or {}).get('identities') or {}
        is_robot = False
        if 'self' in identities and 'bot' in identities:
            from lib.channels.policy import robot_thread
            is_robot = robot_thread(self.store.account(self.channel)) == str(thread)
        return _rust('channels.host.identity_for', {'descriptor': self.descriptor, 'is_robot_thread': is_robot})['identity']

    def sender(self) -> 'HostSender':
        return HostSender(self)


class HostSender:
    def __init__(self, host: AdapterHost):
        self.host = host

    def _send(self, intent: dict[str, Any]) -> dict[str, Any]:
        held = _rust('channels.host.rate_limit_remaining_ms', {
            'last_health': self.host.last_health, 'now_ms': self.host._now_ms(),
        })['remaining_ms']
        if held:
            return {'ok': False, 'clientId': '', 'retryAfterMs': held,
                    'error': {'code': 'rate_limited', 'message': 'the platform rate limit holds sends'}}
        receipt = self.host.call('send', intent)
        return _rust('channels.host.finalize_receipt', {
            'intent': intent, 'receipt': receipt, 'descriptor': self.host.descriptor,
        })['result']

    def send(self, thread: ThreadKey, text: str, *, marker: str, reply_to_external_id: str | None) -> dict[str, Any]:
        intent = _rust('channels.host.build_text_intent', {
            'thread': str(thread), 'marker': marker, 'text': text,
            'identity': self.host.identity_for(thread), 'descriptor': self.host.descriptor,
            'reply_to': reply_to_external_id or '',
        })['intent']
        return self._send(intent)

    def send_attachment(self, thread: ThreadKey, path: str, *, kind: str, marker: str) -> dict[str, Any]:
        part = {'type': 'attachment', 'kind': kind, 'name': os.path.basename(path), 'path': path,
                'sizeBytes': os.path.getsize(path), 'sha256': _sha256(path)}
        return self._send({'intentId': marker, 'idempotencyKey': marker, 'thread': thread_ref(thread),
                           'identity': self.host.identity_for(thread), 'part': part})

    def _history(self, thread: ThreadKey, bound: dict[str, Any]) -> list[ChannelEvent]:
        if not self.host.supports('history'):
            return []
        page = self.host.call('history', {'thread': thread_ref(thread), **bound})
        return [event_from_envelope(self.host.channel, env, store=self.host.store)
                for env in page['events'] if env['type'] == 'message']

    def history_since(self, thread: ThreadKey, since_ms: int) -> list[ChannelEvent]:
        return self._history(thread, {'sinceMs': int(since_ms)})

    def history_from(self, thread: ThreadKey, external_id: str) -> list[ChannelEvent]:
        if not ((self.host.descriptor or {}).get('history') or {}).get('byMessageId'):
            return []
        return self._history(thread, {'fromSeq': str(external_id)})

    def max_text_bytes(self, thread: ThreadKey) -> int | None:
        return _rust('channels.host.max_text_bytes', {
            'descriptor': self.host.descriptor, 'identity': self.host.identity_for(thread),
        })['max_text_bytes']


__all__ = ['AdapterHost', 'AdapterLink', 'HostSender', 'InProcessLink']
