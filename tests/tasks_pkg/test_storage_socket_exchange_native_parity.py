"""Native storage socket exchange matches a real loopback framing server."""
from __future__ import annotations

import socket
import struct
import threading
import time

import orjson
import pytest

from lib.storage import client as storage_client
from lib.storage.protocol import MAX_FRAME_BYTES, PROTOCOL_VERSION, encode_frame, recv_frame, send_frame

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(storage_client._native is None,
                       reason='native event-log extension absent'),
]


def _recv_exact(sock, size):
    data = b''
    while len(data) < size:
        chunk = sock.recv(size - len(data))
        if not chunk:
            raise EOFError
        data += chunk
    return data


class _Server:
    def __init__(self, response):
        self.response = response
        self.requests = []
        self.server = socket.socket()
        self.server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.server.bind(('127.0.0.1', 0))
        self.server.listen(1)
        self.endpoint = self.server.getsockname()
        self.thread = threading.Thread(target=self._run, daemon=True)
        self.thread.start()

    def _run(self):
        try:
            conn, _ = self.server.accept()
            with conn:
                header = _recv_exact(conn, 4)
                size = struct.unpack('!I', header)[0]
                body = _recv_exact(conn, size)
                self.requests.append(orjson.loads(body))
                if self.response is None:
                    time.sleep(0.5)
                    return
                conn.sendall(self.response)
        finally:
            self.server.close()

    def close(self):
        self.thread.join(timeout=2)


def _response(request_id='r', **over):
    response = {
        'protocol': PROTOCOL_VERSION,
        'request_id': request_id,
        'ok': True,
        'result': {'applied': True},
    }
    response.update(over)
    return encode_frame(response)


def _exchange(endpoint, request, *, timeout=2.0, before=None):
    sock = socket.create_connection(endpoint, timeout=timeout)
    try:
        return storage_client._native.storage_socket_exchange(
            sock, encode_frame(request), timeout, MAX_FRAME_BYTES,
            before or (lambda size: None), orjson.loads)
    finally:
        sock.close()


def test_native_exchange_roundtrip():
    request = {'protocol': PROTOCOL_VERSION, 'request_id': 'r',
               'kind': 'command', 'operation': 'event.append_batch',
               'payload': {'events': []}}
    server = _Server(_response('r'))
    try:
        sizes = []
        status, message, response = _exchange(
            server.endpoint, request, before=sizes.append)
    finally:
        server.close()
    assert (status, message) == ('response', '')
    assert response == {
        'protocol': PROTOCOL_VERSION, 'request_id': 'r', 'ok': True,
        'result': {'applied': True}}
    assert sizes == [len(encode_frame(response)) - 4]
    assert server.requests == [request]


def test_native_exchange_matches_python_framing():
    request = {'protocol': PROTOCOL_VERSION, 'request_id': 'r',
               'kind': 'query', 'operation': 'event.list',
               'payload': {'task_id': 't'}}
    server = _Server(_response('r'))
    try:
        sock = socket.create_connection(server.endpoint, timeout=2)
        try:
            send_frame(sock, request)
            python_response = recv_frame(sock)
        finally:
            sock.close()
    finally:
        server.close()
    server = _Server(_response('r'))
    try:
        status, _, native_response = _exchange(server.endpoint, request)
    finally:
        server.close()
    assert status == 'response'
    assert native_response == python_response


def test_invalid_frame_length_is_protocol_error():
    server = _Server(struct.pack('!I', 0))
    try:
        status, message, response = _exchange(server.endpoint, {})
    finally:
        server.close()
    assert (status, message) == ('protocol', 'Invalid storage frame length')
    assert response is None


def test_partial_frame_is_unavailable():
    server = _Server(struct.pack('!I', 20) + b'{')
    try:
        status, message, response = _exchange(server.endpoint, {})
    finally:
        server.close()
    assert (status, message) == (
        'unavailable', 'Storage connection closed mid-frame')
    assert response is None


def test_invalid_json_is_protocol_error():
    body = b'not json'
    server = _Server(struct.pack('!I', len(body)) + body)
    try:
        status, message, response = _exchange(server.endpoint, {})
    finally:
        server.close()
    assert (status, message) == ('protocol', 'Invalid storage frame JSON')
    assert response is None


def test_non_object_frame_is_protocol_error():
    body = b'[]'
    server = _Server(struct.pack('!I', len(body)) + body)
    try:
        status, message, response = _exchange(server.endpoint, {})
    finally:
        server.close()
    assert (status, message) == (
        'protocol', 'Storage frame must be an object')
    assert response is None


def test_socket_timeout_propagates():
    server = _Server(None)
    try:
        with pytest.raises(TimeoutError):
            # The server never answers; a tiny read timeout must surface.
            sock = socket.create_connection(server.endpoint, timeout=0.05)
            try:
                storage_client._native.storage_socket_exchange(
                    sock, encode_frame({}), 0.05, MAX_FRAME_BYTES,
                    lambda size: None, orjson.loads)
            finally:
                sock.close()
    finally:
        server.close()
