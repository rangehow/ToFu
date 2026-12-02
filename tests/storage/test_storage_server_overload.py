"""Loopback listen-backlog probes and Rust SQL authority socket-close semantics."""

from __future__ import annotations

import io
import socket
import time

import pytest

from lib.storage.protocol import PROTOCOL_VERSION, recv_frame, send_frame
from tests.support.rust_sql_authority import rust_sql_authority

pytestmark = pytest.mark.unit


@pytest.fixture
def authority(tmp_path):
    with rust_sql_authority(tmp_path / 'authority') as supervisor:
        yield ('127.0.0.1', supervisor._endpoint_port), supervisor._token, supervisor.client


@pytest.mark.parametrize('observed, expected', [('4096', 4096), ('0', 128), ('bad', 128), ('99999999999999', 128)])
def test_listen_backlog_probe_uses_live_capability_or_platform_fallback(monkeypatch, observed, expected):
    from tofu_db import _loopback
    monkeypatch.setattr(_loopback.sys, 'platform', 'linux')
    monkeypatch.setattr(_loopback.socket, 'SOMAXCONN', 128)
    monkeypatch.setattr(_loopback.Path, 'open', lambda *args, **kwargs: io.StringIO(observed))
    assert _loopback.listen_backlog_capacity() == expected


def test_listen_backlog_probe_failure_retains_portable_fallback(monkeypatch):
    from tofu_db import _loopback
    monkeypatch.setattr(_loopback.sys, 'platform', 'linux')
    monkeypatch.setattr(_loopback.socket, 'SOMAXCONN', 128)
    def unavailable(*args, **kwargs): raise OSError('unavailable kernel observation')
    monkeypatch.setattr(_loopback.Path, 'open', unavailable)
    assert _loopback.listen_backlog_capacity() == 128


def test_request_without_keep_alive_keeps_the_one_shot_half_close(authority):
    address, token, _client = authority
    with socket.create_connection(address, timeout=5) as sock:
        send_frame(sock, {
            'protocol': PROTOCOL_VERSION, 'request_id': 'old-client', 'auth': token,
            'kind': 'health', 'operation': 'system.health', 'payload': {},
            'deadline_unix_ms': int((time.time() + 5) * 1000)})
        response = recv_frame(sock)
        assert response['ok'] is True and 'keep_alive' not in response
        assert sock.recv(1) == b''  # the server half-closed after one response


def test_client_that_keeps_reply_socket_open_cannot_retain_handler(authority):
    address, token, client = authority
    with socket.create_connection(address, timeout=5) as channel:
        send_frame(channel, {
            'protocol': PROTOCOL_VERSION, 'request_id': 'slow-close', 'auth': token,
            'kind': 'health', 'operation': 'system.health', 'payload': {},
            'deadline_unix_ms': int((time.time() + 5) * 1000)})
        assert recv_frame(channel)['ok'] is True
        assert channel.recv(1) == b''
        # Keeping the reply socket open must not block subsequent requests.
        assert client.health()['ready'] is True


def test_fragmented_response_finishes_before_bounded_handler_release(authority):
    address, token, client = authority
    payload = {'text': 'x' * 40_000}
    client.command(
        'record.put',
        {'namespace': 'socket_close_test', 'key': 'large', 'value': payload},
        'socket-close-put-large',
    )
    with socket.create_connection(address, timeout=5.0) as channel:
        channel.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        send_frame(channel, {
            'protocol': PROTOCOL_VERSION, 'request_id': 'fragmented', 'auth': token,
            'kind': 'query', 'operation': 'record.get',
            'payload': {'namespace': 'socket_close_test', 'key': 'large'},
            'deadline_unix_ms': int((time.time() + 5) * 1000)})
        time.sleep(0.02)
        response = recv_frame(channel)
        assert response['ok'] is True
        assert response['result']['value'] == payload
        assert channel.recv(1) == b''
