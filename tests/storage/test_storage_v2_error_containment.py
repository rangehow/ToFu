"""storage.v2 typed-error containment at the Python boundary.

A failure the former in-process client contained must not escape the Rust
boundary as a raw builtin: JSON/codec rejections stay
``database_protocol_error``, deterministic request oversize stays
``storage_payload_too_large`` (the v1 payload-cap class every overflow fence
handles), and non-finite floats are refused before any session is borrowed.
Metrics keep the same classified code on every failure series.
"""

from __future__ import annotations

import json

import pytest

from lib.storage import v2_client as v2_module
from lib.storage.errors import StorageError
from lib.storage.v2_client import StorageV2Client
from lib.storage.v2_embedded_client import EmbeddedStorageV2Client

pytestmark = pytest.mark.unit

_SECRET = b's' * 48


class _Adapter:
    def __init__(self, responses: list):
        self.responses = list(responses)
        self.calls = 0
        self.probes = 0

    def request(self, operation, body, command_id, deadline_unix_ms):
        self.calls += 1
        outcome = self.responses.pop(0)
        if isinstance(outcome, BaseException):
            raise outcome
        return outcome

    def request_many(self, requests, deadline_unix_ms):
        self.calls += 1
        outcome = self.responses.pop(0)
        if isinstance(outcome, BaseException):
            raise outcome
        return outcome

    def probe_liveness(self):
        self.probes += 1
        return True

    def set_timeout(self, _seconds):
        pass

    def close(self):
        pass


class _AdapterClient(StorageV2Client):
    def __init__(self, adapter: _Adapter, **kwargs):
        self.adapter = adapter
        super().__init__(
            '127.0.0.1', 0, _SECRET, owner_id=7, tenant_id=3,
            read_attempts=kwargs.pop('read_attempts', 1),
            _transport_adapter=adapter, **kwargs)


def _ok(payload) -> dict:
    return {'status': 0, 'payload': payload, 'error_code': None,
            'error_message': None, 'retryable': False}


def _err(code: str, message: str = 'boom', retryable: bool = False) -> dict:
    return {'status': 1, 'payload': None, 'error_code': code,
            'error_message': message, 'retryable': retryable}


@pytest.fixture
def _recorded_metrics(monkeypatch):
    records = []

    def record(kind, operation, elapsed, outcome, code=''):
        records.append((kind, operation, outcome, code))

    monkeypatch.setattr(v2_module, '_record_elapsed_rpc', record)
    return records


@pytest.mark.parametrize('message', [
    'storage.v2 request payload exceeds its operation bound',
    'storage.v2 request requires too many chunks',
])
def test_request_oversize_maps_to_the_payload_cap(message, _recorded_metrics):
    """Deterministic pre-dispatch rejections take the v1 payload-cap class."""
    adapter = _Adapter([_err('storage_payload_too_large', message)])
    client = _AdapterClient(adapter)
    with pytest.raises(StorageError) as excinfo:
        client.query('conversation.count', {}, deadline=1.0)
    error = excinfo.value
    assert error.code == 'storage_payload_too_large'
    assert error.retryable is False
    assert message in error.message
    assert _recorded_metrics == [
        ('query', 'conversation.count', 'error', 'storage_payload_too_large')]
    client.close()


def test_oversize_failure_keeps_the_session_aligned():
    """Rejected before dispatch: the pooled session serves the next RPC."""
    adapter = _Adapter([
        _err('storage_payload_too_large', 'payload exceeds its operation bound'),
        _ok({'count': 1}),
    ])
    client = _AdapterClient(adapter, read_attempts=1)
    with pytest.raises(StorageError):
        client.query('conversation.count', {}, deadline=1.0)
    assert client.query('conversation.count', {}, deadline=1.0) == {'count': 1}
    # The same idle session was reused (one liveness probe, no reconnect).
    assert adapter.probes == 1 and adapter.calls == 2
    client.close()


def test_embedded_payload_bound_maps_to_the_payload_cap(_recorded_metrics):
    """The embedded engine's request-size admission is the same boundary."""
    class _Runtime:
        closed = False
        calls = 0

        def execute_json(self, operation, payload, *, command_id,
                         deadline_unix_ms):
            type(self).calls += 1
            return {
                'status': -1,
                'error_code': 'embedded_transport_error',
                'error_message': 'embedded request payload exceeds the '
                                 'storage.v2 payload bound',
                'retryable': False,
                'payload': None,
            }

    client = EmbeddedStorageV2Client(
        _Runtime(), _SECRET, owner_id=7, tenant_id=3, read_attempts=3)
    with pytest.raises(StorageError) as excinfo:
        client.query('conversation.count', {}, deadline=1.0)
    error = excinfo.value
    assert error.code == 'storage_payload_too_large'
    assert error.retryable is False
    assert _Runtime.calls == 1  # deterministic: never re-issued
    assert _recorded_metrics == [
        ('query', 'conversation.count', 'error', 'storage_payload_too_large')]
    client.close()


@pytest.mark.parametrize('bad_value', [float('nan'), float('inf'),
                                       float('-inf')])
def test_non_finite_floats_rejected_before_any_session(bad_value):
    adapter = _Adapter([])
    client = _AdapterClient(adapter)
    with pytest.raises(StorageError) as excinfo:
        client.query('conversation.list', {'score': bad_value}, deadline=1.0)
    error = excinfo.value
    assert error.code == 'database_protocol_error'
    assert 'non-finite' in error.message
    assert adapter.calls == 0
    with pytest.raises(StorageError):
        client.command('conversation.create',
                       {'tags': [{'weight': [bad_value]}]}, 'cid-1')
    assert adapter.calls == 0
    client.close()


def test_native_value_codec_failure_becomes_a_typed_protocol_error():
    """A value the wire cannot carry never escapes as a raw TypeError."""
    adapter = _Adapter([])
    client = _AdapterClient(adapter)
    with pytest.raises(StorageError) as excinfo:
        client.query('conversation.count', {'bad': object()}, deadline=1.0)
    assert excinfo.value.code == 'database_protocol_error'
    assert 'codec failure' in excinfo.value.message
    assert adapter.calls == 0
    client.close()


def test_protocol_failure_records_the_classified_metric(_recorded_metrics):
    adapter = _Adapter([_err('database_protocol_error', 'checksum mismatch')])
    client = _AdapterClient(adapter)
    with pytest.raises(StorageError) as excinfo:
        client.query('conversation.count', {}, deadline=1.0)
    assert excinfo.value.code == 'database_protocol_error'
    assert _recorded_metrics == [
        ('query', 'conversation.count', 'error', 'database_protocol_error')]
    client.close()


def test_embedded_codec_failure_is_contained_identically(_recorded_metrics):
    class _Runtime:
        closed = False

        def execute_json(self, operation, payload, *, command_id,
                         deadline_unix_ms):
            raise json.JSONDecodeError('Expecting value', 'doc', 0)

    client = EmbeddedStorageV2Client(
        _Runtime(), _SECRET, owner_id=7, tenant_id=3, read_attempts=1)
    with pytest.raises(StorageError) as excinfo:
        client.query('conversation.count', {}, deadline=1.0)
    assert excinfo.value.code == 'database_protocol_error'
    assert _recorded_metrics == [
        ('query', 'conversation.count', 'error', 'database_protocol_error')]
    client.close()
