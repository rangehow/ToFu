#!/usr/bin/env python3
"""lib/desktop/pairing.py — pairing-code store + LAN discovery responder."""
from __future__ import annotations

import base64
from dataclasses import dataclass
import hashlib
import hmac
import os
import secrets
import selectors
import socket
import threading
import time
from typing import Optional
import uuid

from lib.identity import require_user_id
from lib.log import get_logger
from serverctl_pkg._rust_bridge import call as _rust_call

logger = get_logger(__name__)

_CODE_ALPHABET = '0123456789'
_CODE_LEN = 6
_CODE_TTL_S = 300

_LAN_MAGIC = b'TOFU-DESKTOP-DISC\x01'
_LAN_BIND = ('', 15001)


@dataclass(frozen=True, slots=True)
class PairingIdentity:
    owner_user_id: int
    account_user_id: str = ''
    tenant_id: str | None = None

    def __post_init__(self) -> None:
        object.__setattr__(
            self, 'owner_user_id',
            require_user_id(self.owner_user_id, context='desktop pairing'),
        )
        object.__setattr__(
            self, 'account_user_id', str(self.account_user_id or '').strip())
        object.__setattr__(
            self, 'tenant_id', str(self.tenant_id or '').strip() or None)


_IP_LOCK = threading.Lock()
_IP_FAIL_WINDOW_S = 60
_IP_FAIL_BUDGET = 10
_IP_BLOCK_S = 300
_IP_FAILS: dict[str, list[float]] = {}
_IP_BLOCKED: dict[str, float] = {}


def _now() -> float:
    return time.time()


def _registry_contract():
    from lib.desktop.node_registry import CONTRACT, NAMESPACES, validate
    return CONTRACT, NAMESPACES, validate


def _client(write: bool = False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write) if write else get_storage_client()


def _digest(kind: str, secret: str) -> str:
    return _rust_call('desktop_pairing_digest', {'kind': kind, 'secret': secret})


def _get(namespace: str, key: str):
    return _client().query('record.get', {'namespace': namespace, 'key': key})


def _put(namespace: str, key: str, value: dict, version: int) -> None:
    _client(write=True).command('record.put', {
        'namespace': namespace, 'key': key, 'value': value, 'expected_version': version,
    }, 'desktop-pairing:' + uuid.uuid4().hex)


def _delete(namespace: str, key: str, version: int) -> None:
    from lib.agent_core.storage_errors import StorageError
    try:
        _client(write=True).command('record.delete', {
            'namespace': namespace, 'key': key, 'expected_version': version,
        }, 'desktop-pairing-delete:' + uuid.uuid4().hex)
    except StorageError as error:
        if error.code != 'database_conflict':
            raise


def _owner_pairings(owner_id: int) -> list[dict]:
    _contract, namespaces, validate = _registry_contract()
    prefix = f'{owner_id}:'
    out, after = [], ''
    while True:
        rows = _client().query('record.list', {
            'namespace': namespaces['pairings'], 'prefix': prefix, 'after_key': after,
            'limit': 1000})
        for row in rows:
            if str(row.get('key') or '').startswith(prefix):
                validate(row['value'], 'pairingRecord')
                out.append(row)
        if len(rows) < 1000:
            return out
        after = rows[-1]['key']


def _retire(row: dict) -> None:
    _contract, namespaces, _validate = _registry_contract()
    value = row['value']
    for kind, digest in (('code', value['codeDigest']), ('link', value['linkDigest'])):
        key = f'{kind}:{digest}'
        index = _get(namespaces['pairing_index'], key)
        if index is not None and index['value'].get('pairingKey') == row['key']:
            _delete(namespaces['pairing_index'], key, index['version'])
    _delete(namespaces['pairings'], row['key'], row['version'])


def _sweep(owner_id: int) -> None:
    _contract, namespaces, _validate = _registry_contract()
    to_retire = _rust_call('desktop_pairing_sweep_plan', {
        'rows': _owner_pairings(owner_id), 'now': _now(),
    })
    for item in to_retire:
        for idx_key in item['index_keys']:
            index = _get(namespaces['pairing_index'], idx_key)
            if index is not None and index['value'].get('pairingKey') == item['key']:
                _delete(namespaces['pairing_index'], idx_key, index['version'])
        _delete(namespaces['pairings'], item['key'], item['version'])


def generate_code() -> str:
    return ''.join(secrets.choice(_CODE_ALPHABET) for _ in range(_CODE_LEN))


def mint_code(
    identity: PairingIdentity, ttl: int | None = None,
) -> tuple[str, float]:
    if not isinstance(identity, PairingIdentity):
        raise TypeError('desktop pairing requires PairingIdentity')
    code, _link_secret, expires_at = mint_pairing(identity, ttl)
    return code, expires_at


def _claim_index(namespaces, kind: str, secret: str, pairing_key: str) -> bool:
    from lib.agent_core.storage_errors import StorageError
    key = f'{kind}:{_digest(kind, secret)}'
    current = _get(namespaces['pairing_index'], key)
    holder = (_get(namespaces['pairings'], current['value'].get('pairingKey') or '')
              if current is not None else None)
    plan = _rust_call('desktop_pairing_claim_index_check', {
        'kind': kind, 'secret': secret, 'pairing_key': pairing_key,
        'current': current, 'holder': holder, 'now': _now(),
    })
    if not plan['can_claim']:
        return False
    try:
        _put(namespaces['pairing_index'], plan['key'], plan['value'], plan['version'])
        return True
    except StorageError as error:
        if error.code == 'database_conflict':
            return False
        raise


def mint_pairing(
    identity: PairingIdentity, ttl: int | None = None,
) -> tuple[str, str, float]:
    if not isinstance(identity, PairingIdentity):
        raise TypeError('desktop pairing requires PairingIdentity')
    if ttl is None:
        ttl = _CODE_TTL_S
    from lib.desktop_wire.node_protocol import node_contract
    _contract, namespaces, validate = _registry_contract()
    _sweep(identity.owner_user_id)
    link_secret = secrets.token_urlsafe(
        node_contract()['x-pairing']['link_secret_bytes'])
    pairing_id = 'pr-' + uuid.uuid4().hex
    pairing_key = f'{identity.owner_user_id}:{pairing_id}'
    expires_at = _now() + ttl
    code = generate_code()
    record = _rust_call('desktop_pairing_build_record', {
        'owner': identity.owner_user_id,
        'account_user_id': identity.account_user_id,
        'tenant_id': identity.tenant_id,
        'pairing_id': pairing_id,
        'expires_at': expires_at,
        'code': code,
        'link_secret': link_secret,
    })
    _put(namespaces['pairings'], pairing_key, record, 0)
    if not _claim_index(namespaces, 'link', link_secret, pairing_key):
        raise RuntimeError('pairing link secret collided')
    while not _claim_index(namespaces, 'code', code, pairing_key):
        code = generate_code()
        record['codeDigest'] = _digest('code', code)
        row = _get(namespaces['pairings'], pairing_key)
        _put(namespaces['pairings'], pairing_key, validate(record, 'pairingRecord'), row['version'])
    return code, link_secret, expires_at


def consume_code(code: str, *, node_id: str = '') -> Optional[PairingIdentity]:
    from lib.agent_core.storage_errors import StorageError
    secret = (code or '').strip()
    if not secret:
        return None
    _contract, namespaces, _validate = _registry_contract()
    for kind in ('link', 'code'):
        digest = _digest(kind, secret)
        index = _get(namespaces['pairing_index'], f'{kind}:{digest}')
        if index is None:
            continue
        pairing_key = index['value'].get('pairingKey') or ''
        while True:
            row = _get(namespaces['pairings'], pairing_key)
            if row is None:
                return None
            tx = _rust_call('desktop_pairing_consume_transition', {
                'kind': kind, 'digest': digest, 'now': _now(),
                'node_id': node_id, 'value': row['value'],
            })
            if not tx['matched']:
                return None
            try:
                _put(namespaces['pairings'], pairing_key, tx['value'], row['version'])
            except StorageError as error:
                if error.code == 'database_conflict':
                    continue
                raise
            return PairingIdentity(
                owner_user_id=tx['owner'],
                account_user_id=tx['account_user_id'],
                tenant_id=tx['tenant_id'],
            )
    return None


def ip_fail_budget_exceeded(ip: str) -> bool:
    ip = ip or '<unknown>'
    now = _now()
    with _IP_LOCK:
        res = _rust_call('desktop_pairing_ip_budget_check', {
            'blocked_until': _IP_BLOCKED.get(ip),
            'fails': list(_IP_FAILS.get(ip) or []),
            'now': now, 'window_s': _IP_FAIL_WINDOW_S, 'budget': _IP_FAIL_BUDGET,
        })
        if res['clear_blocked']:
            _IP_BLOCKED.pop(ip, None)
        if res['fails'] is not None:
            _IP_FAILS[ip] = res['fails']
        return res['exceeded']


def record_pair_failure(ip: str) -> None:
    ip = ip or '<unknown>'
    now = _now()
    with _IP_LOCK:
        res = _rust_call('desktop_pairing_ip_record_failure', {
            'fails': list(_IP_FAILS.get(ip) or []),
            'now': now, 'window_s': _IP_FAIL_WINDOW_S,
            'budget': _IP_FAIL_BUDGET, 'block_s': _IP_BLOCK_S,
        })
        _IP_FAILS[ip] = res['fails']
        if res['tripped']:
            _IP_BLOCKED[ip] = res['blocked_until']
            logger.warning('[DesktopPairing] IP %s blocked for %ds after '
                           '%d pair-exchange failures in %ds',
                           ip, _IP_BLOCK_S, len(res['fails']), _IP_FAIL_WINDOW_S)


def record_pair_success(ip: str) -> None:
    ip = ip or '<unknown>'
    with _IP_LOCK:
        _IP_FAILS.pop(ip, None)


def pending_codes(owner_user_id: int) -> list[dict]:
    owner_id = require_user_id(owner_user_id, context='desktop pairing list')
    return _rust_call('desktop_pairing_pending_codes', {
        'rows': _owner_pairings(owner_id), 'now': _now(),
    })


class LanDiscoveryResponder:
    """UDP broadcast responder for local-network auto-discovery."""

    def __init__(self, url: str, bind: tuple = _LAN_BIND):
        self.url = url
        self.bind = bind
        self._secret = secrets.token_bytes(32).hex()
        self._lifecycle_lock = threading.Lock()
        self._thread: threading.Thread | None = None
        self._stop = threading.Event()
        self._sock: socket.socket | None = None
        self._wake_reader: socket.socket | None = None
        self._wake_writer: socket.socket | None = None

    def _hmac(self, nonce: bytes) -> bytes:
        return hmac.new(self._secret.encode(), nonce, hashlib.sha256).digest()

    def _handle(self, data: bytes, addr) -> None:
        reply_b64 = _rust_call('desktop_pairing_lan_reply', {
            'data_b64': base64.b64encode(data).decode('ascii'),
            'magic_b64': base64.b64encode(_LAN_MAGIC).decode('ascii'),
            'secret': self._secret,
            'url': self.url,
        })
        if reply_b64 is not None:
            try:
                self._sock.sendto(base64.b64decode(reply_b64), addr)
            except OSError as e:
                logger.debug('[DesktopPairing] discovery reply to %s failed: %s', addr, e)

    def _loop(self) -> None:
        current_thread = threading.current_thread()
        sock = self._sock
        wake_reader = self._wake_reader
        if sock is None or wake_reader is None:
            return
        try:
            with selectors.DefaultSelector() as selector:
                try:
                    selector.register(sock, selectors.EVENT_READ)
                    selector.register(wake_reader, selectors.EVENT_READ)
                    while not self._stop.is_set():
                        readable = {key.fileobj for key, _ in selector.select()}
                        if wake_reader in readable:
                            wake_reader.recv(1)
                            if self._stop.is_set():
                                return
                        if sock in readable:
                            data, addr = sock.recvfrom(1024)
                            self._handle(data, addr)
                except (OSError, ValueError) as exc:
                    logger.debug('[DesktopPairing] discovery wait ended: %s', exc)
                    return
        finally:
            with self._lifecycle_lock:
                if self._thread is current_thread:
                    self._thread = None
                    self._close_sockets_locked()

    def _close_sockets_locked(self) -> None:
        for attribute in ('_sock', '_wake_reader', '_wake_writer'):
            endpoint = getattr(self, attribute)
            setattr(self, attribute, None)
            if endpoint is not None:
                try:
                    endpoint.close()
                except OSError as exc:
                    logger.debug('[DesktopPairing] discovery socket close failed: %s', exc)

    def is_running(self) -> bool:
        with self._lifecycle_lock:
            return self._thread is not None and self._thread.is_alive()

    def start(self) -> bool:
        with self._lifecycle_lock:
            if self._thread is not None and self._thread.is_alive():
                return True
            self._close_sockets_locked()
            sock = wake_reader = wake_writer = None
            try:
                sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
                sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                sock.bind(self.bind)
                wake_reader, wake_writer = socket.socketpair()
            except OSError as exc:
                for endpoint in (sock, wake_reader, wake_writer):
                    if endpoint is not None:
                        endpoint.close()
                logger.warning('[DesktopPairing] LAN discovery responder could '
                               'not bind %s — staying silent: %s', self.bind, exc)
                return False
            self._sock = sock
            self._wake_reader = wake_reader
            self._wake_writer = wake_writer
            self._stop.clear()
            thread = threading.Thread(
                target=self._loop, daemon=True, name='tofu-desktop-lan-discovery')
            self._thread = thread
            try:
                thread.start()
            except Exception as exc:
                self._thread = None
                self._close_sockets_locked()
                logger.warning('[DesktopPairing] LAN discovery thread failed to start: %s', exc)
                return False
        logger.info('[DesktopPairing] LAN discovery responder listening on UDP %s', self.bind[1])
        return True

    def stop(self, timeout: float = 2.0) -> bool:
        with self._lifecycle_lock:
            self._stop.set()
            thread = self._thread
            wake_writer = self._wake_writer
            if thread is None:
                self._close_sockets_locked()
                return True
        if wake_writer is not None:
            try:
                wake_writer.send(b'\x00')
            except OSError as exc:
                logger.debug('[DesktopPairing] discovery wake failed: %s', exc)
        try:
            wait_seconds = max(0.0, float(timeout))
        except (TypeError, ValueError, OverflowError):
            wait_seconds = 2.0
        if thread is not threading.current_thread():
            thread.join(timeout=wait_seconds)
        stopped = not thread.is_alive()
        if stopped:
            with self._lifecycle_lock:
                if self._thread is thread:
                    self._thread = None
                    self._close_sockets_locked()
        return stopped


def lan_ip() -> str:
    try:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        try:
            s.connect(('192.0.2.1', 80))
            return str(s.getsockname()[0] or '')
        finally:
            s.close()
    except OSError as e:
        logger.debug('[DesktopPairing] LAN IP indeterminate: %s', e)
        return ''


_LOOPBACK_BINDS = frozenset({'127.0.0.1', 'localhost', '::1'})


def lan_discovery_refusal(environ, *, bind_host: str = '') -> str | None:
    return _rust_call('desktop_pairing_lan_refusal', {
        'env_val': environ.get('TOFU_DESKTOP_LAN_DISCOVERY') or '',
        'bind_host': bind_host or '',
    })


def maybe_start_responder(port: int, environ=None,
                          bind: tuple | None = None,
                          bind_host: str = ''):
    env = os.environ if environ is None else environ
    refusal = lan_discovery_refusal(env, bind_host=bind_host)
    if refusal == 'disabled':
        return None
    if refusal == 'loopback_bind':
        logger.debug('[DesktopPairing] LAN discovery skipped — server bound '
                     'loopback-only (%s), advertising would be a lie', bind_host)
        return None
    ip = lan_ip()
    if not ip:
        logger.warning('[DesktopPairing] LAN discovery enabled but no LAN '
                       'IP could be determined — staying silent')
        return None
    responder = LanDiscoveryResponder('http://%s:%d' % (ip, int(port)),
                                      bind=bind or _LAN_BIND)
    if not responder.start():
        return None
    logger.info('[DesktopPairing] LAN discovery responder advertising %s', responder.url)
    return responder


__all__ = [
    'PairingIdentity', 'generate_code', 'mint_code', 'mint_pairing', 'consume_code',
    'pending_codes', 'LanDiscoveryResponder', 'lan_ip', 'lan_discovery_refusal',
    'maybe_start_responder', 'ip_fail_budget_exceeded', 'record_pair_failure',
    'record_pair_success', '_CODE_TTL_S', '_LAN_MAGIC', '_LAN_BIND',
    '_IP_FAIL_BUDGET', '_IP_BLOCK_S',
]
