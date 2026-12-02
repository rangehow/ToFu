"""Out-of-band model relay (SELF-REPAIR O3)."""
from __future__ import annotations

import fcntl
import http.client
import http.server
import json
import os
from pathlib import Path
import socket
import struct
import subprocess
import sys
import threading
import time
from typing import Callable

from serverctl_pkg._rust_bridge import call as _rust_call

ALLOWED_POST_PATHS = ('/v1/chat/completions', '/v1/openai/native/chat/completions')
ALLOWED_GET_PATHS = ('/v1/models', '/v1/openai/native/models')
DEFAULT_UPSTREAM_BASE, UPSTREAM_TIMEOUT_S = 'https://api.openai.com', 120.0
SANDBOX_BASE_URL, _BRIDGE_ADDRESS = 'http://127.0.0.1/v1/openai/native', ('127.0.0.1', 80)
_SIOCGIFFLAGS, _SIOCSIFFLAGS, _IFF_UP = 0x8913, 0x8914, 0x1
_HOP_BY_HOP = frozenset({'connection', 'keep-alive', 'proxy-authenticate', 'proxy-authorization', 'te', 'trailers',
                         'transfer-encoding', 'upgrade', 'host', 'content-length'})

key_hint = lambda secret: str(_rust_call('serverctl_oob_relay_key_hint', {'secret': secret}))
_api_key_from_secret = lambda secret: _rust_call('serverctl_oob_relay_api_key_from_secret', {'secret': secret})
rate_limited = lambda status, payload: bool(_rust_call('serverctl_oob_relay_rate_limited', {'status': int(status), 'payload': payload.decode('utf-8', 'replace')}))
bridge_argv = lambda relay_socket, argv: [sys.executable, '-I', str(Path(__file__).resolve()), 'bridge', '--socket', str(relay_socket), '--', *argv]


class MemoryKeySource:
    def __init__(self, resolver: Callable[[], str | None]):
        self._resolver, self._secret, self._resolved = resolver, None, False
    def get(self) -> str | None:
        if not self._resolved:
            self._resolved, self._secret = True, self._resolver()
        return self._secret
    def refresh(self) -> None:
        self._resolved = False
    hint = lambda self: key_hint(self.get())


class RevealKeySource:
    def __init__(self, api_origin: str, *, provider: str = 'example-corp', http_get_json=None, http_post_json=None):
        self.api_origin, self.provider = api_origin.rstrip('/'), provider
        self._http, self._post = http_get_json or _http_get_json, http_post_json or _http_post_json
        self._memory = MemoryKeySource(self._reveal)
    def _reveal(self) -> str | None:
        status, body, _ = self._http(f'{self.api_origin}/api/v4/model-routing', 10.0)
        if status != 200 or not isinstance(body, dict):
            return None
        for cid in _rust_call('serverctl_oob_relay_select_credentials', {'provider': self.provider, 'body': body})['credential_ids']:
            st, rep, _ = self._post(f'{self.api_origin}/api/v4/model-routing/credentials/{cid}/secret/reveal', 10.0)
            if st == 200 and (secret := _api_key_from_secret((rep.get('data') or {}).get('secret'))):
                return secret
        return None
    get = lambda self: self._memory.get()
    refresh = lambda self: self._memory.refresh()
    hint = lambda self: self._memory.hint()


class VaultKeySource:
    def __init__(self, vault_dir: Path, *, read_entry=None):
        self._vault_dir = vault_dir
        if read_entry is None:
            from serverctl_pkg.oob_alert import read_vault_entry
            read_entry = read_vault_entry
        self._memory = MemoryKeySource(lambda: _api_key_from_secret(read_entry(self._vault_dir, 'repair.model')))
    get = lambda self: self._memory.get()
    refresh = lambda self: self._memory.refresh()
    hint = lambda self: self._memory.hint()


def _http_post_json(url: str, timeout: float):
    import urllib.request
    return _http_get_json(urllib.request.Request(url, data=b'{}', method='POST', headers={'Content-Type': 'application/json'}), timeout)


def _http_get_json(url, timeout: float):
    import urllib.request
    try:
        with urllib.request.urlopen(url, timeout=timeout) as r:
            return r.status, json.loads(r.read().decode('utf-8')), ''
    except Exception as e:
        return None, None, f'{type(e).__name__}: {e}'


class _Handler(http.server.BaseHTTPRequestHandler):
    protocol_version, close_connection, relay = 'HTTP/1.1', True, None
    log_message = lambda self, *_: None
    do_GET = lambda self: self._forward('GET')
    do_POST = lambda self: self._forward('POST')

    def _forward(self, method: str) -> None:
        length = int(self.headers.get('Content-Length') or 0)
        body = self.rfile.read(length) if length else b''
        prep = _rust_call('serverctl_oob_relay_prepare_forward', {
            'method': method, 'path': self.path, 'stopped': self.relay.stopped,
            'secret': self.relay.key_source.get(), 'upstream_base': self.relay.upstream_base,
            'body_len': len(body), 'headers': [[k, v] for k, v in self.headers.items()]})
        if prep['error_status'] is not None:
            self.send_error(int(prep['error_status']), prep['error_message'])
            return
        conn = (http.client.HTTPSConnection if prep['scheme'] == 'https' else http.client.HTTPConnection)(
            prep['hostname'], prep['port'], timeout=UPSTREAM_TIMEOUT_S)
        try:
            conn.request(method, prep['upstream_path'], body=body, headers=prep['headers'])
            resp = conn.getresponse()
            payload = resp.read()
            if rate_limited(resp.status, payload):
                self.relay.stop(f'provider rate limit (429) at {time.strftime("%H:%M:%S")}')
            self.send_response(resp.status)
            for name, value in resp.getheaders():
                if name.lower() not in _HOP_BY_HOP:
                    self.send_header(name, value)
            self.send_header('Content-Length', str(len(payload)))
            self.send_header('Connection', 'close')
            self.end_headers()
            self.wfile.write(payload)
        finally:
            conn.close()


class Relay:
    def __init__(self, key_source, *, upstream_base: str = DEFAULT_UPSTREAM_BASE, socket_path: Path):
        self.key_source, self.upstream_base, self.socket_path = key_source, upstream_base, socket_path
        self.stopped, self._server, self._thread = '', None, None
    def stop(self, reason: str) -> None:
        self.stopped = self.stopped or reason
    def reset(self) -> None:
        self.stopped = ''
        self.key_source.refresh()
    key_hint = lambda self: key_hint(self.key_source.get())

    def start(self) -> None:
        self.socket_path.parent.mkdir(parents=True, exist_ok=True)
        self._server = http.server.HTTPServer(('127.0.0.1', 0), type('RelayHandler', (_Handler,), {'relay': self}), bind_and_activate=False)
        self._server.server_bind, self._server.server_activate = self._bind_unix, lambda: None
        self._server.server_bind()
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True, name='oob-repair-relay')
        self._thread.start()

    def _bind_unix(self):
        p = str(self.socket_path)
        self.socket_path.unlink(missing_ok=True)
        self._server.socket = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._server.socket.bind(p)
        self._server.socket.listen(5)
        self._server.server_address = p

    def close(self) -> None:
        if self._server is not None:
            self._server.shutdown()
            self._server.server_close()
        if self._thread is not None:
            self._thread.join(timeout=5.0)
        self.socket_path.unlink(missing_ok=True)

    def preflight(self) -> tuple[bool, str]:
        return (False, 'no project model credential available') if not self.key_source.get() else (True, f'credential {self.key_hint()} present; relay listens on {self.socket_path}')


def _pipe(src: socket.socket, dst: socket.socket) -> None:
    try:
        while chunk := src.recv(65536):
            dst.sendall(chunk)
    except OSError:
        pass
    finally:
        try:
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            pass


def bridge(relay_socket: str, argv: list[str]) -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
        flags = struct.unpack('16sH', fcntl.ioctl(probe, _SIOCGIFFLAGS, struct.pack('16sH22x', b'lo', 0))[:18])[1]
        fcntl.ioctl(probe, _SIOCSIFFLAGS, struct.pack('16sH22x', b'lo', flags | _IFF_UP))
    listener = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    listener.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    listener.bind(_BRIDGE_ADDRESS)
    listener.listen(16)
    def serve():
        while True:
            try:
                client, _ = listener.accept()
            except OSError:
                return
            up = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            try:
                up.connect(relay_socket)
            except OSError:
                client.close()
                up.close()
                continue
            for a, b in ((client, up), (up, client)):
                threading.Thread(target=_pipe, args=(a, b), daemon=True).start()
    threading.Thread(target=serve, daemon=True).start()
    try:
        return subprocess.call(argv)
    finally:
        listener.close()


__all__ = ['ALLOWED_GET_PATHS', 'ALLOWED_POST_PATHS', 'MemoryKeySource', 'Relay', 'RevealKeySource',
           'SANDBOX_BASE_URL', 'VaultKeySource', 'bridge', 'bridge_argv', 'key_hint', 'rate_limited']

if __name__ == '__main__':
    if len(sys.argv) > 4 and sys.argv[1] == 'bridge' and sys.argv[2] == '--socket' and sys.argv[4] == '--':
        sys.exit(bridge(sys.argv[3], sys.argv[5:]))
    sys.exit('usage: oob_relay.py bridge --socket <relay socket> -- <argv...>')
