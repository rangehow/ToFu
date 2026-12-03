"""Recovery publishes only a live generation and never loses a crash wakeup."""
from __future__ import annotations

import threading

import pytest

from lib.storage.errors import StorageError
from lib.storage.runtime import StorageRuntime
from lib.storage.supervisor import StorageSupervisor
from lib.storage.v2_client import StorageV2Client as StorageClient

pytestmark = pytest.mark.unit


class RestartSupervisor:
    def __init__(self):
        self.ready = False
        self.starts = 0
        self.callback = None
        self.client = self
        self.recovered = threading.Event()

    def add_crash_callback(self, callback):
        self.callback = callback

    def start(self):
        self.starts += 1
        self.ready = True
        if self.starts >= 2:
            self.recovered.set()
        return self

    def health(self):
        return {'ready': True}

    def crash(self):
        self.ready = False
        self.callback(-9)

    def stop(self, timeout=10):
        self.ready = False


@pytest.mark.parametrize('crash_at', ['handshake', 'worker_handoff'])
def test_crash_during_restart_is_not_lost(monkeypatch, crash_at):
    # Exactly two observed exits are allowed. A crash during start must not
    # also be counted as an independent failed spawn and trip the breaker.
    monkeypatch.setenv('TOFU_STORAGE_RESTART_CRASH_LIMIT', '2')
    supervisor = RestartSupervisor()
    runtime = StorageRuntime(supervisor)
    original_start = runtime._start

    def health():
        if supervisor.starts == 1:
            supervisor.crash()
        # A response received before death can still say ready.
        return {'ready': True}

    def start(*, clear_stop, **kwargs):
        client = original_start(clear_stop=clear_stop, **kwargs)
        if supervisor.starts == 1:
            supervisor.crash()
        return client

    if crash_at == 'handshake':
        monkeypatch.setattr(supervisor, 'health', health)
    else:
        monkeypatch.setattr(runtime, '_start', start)
    try:
        supervisor.crash()
        assert supervisor.recovered.wait(3), 'the replacement crash lost its restart owner'
        assert runtime.client() is supervisor
        assert runtime.ready
    finally:
        runtime.stop(timeout=3)


def test_supervisor_readiness_race_returns_typed_storage_failure(monkeypatch):
    monkeypatch.delenv('TOFU_STORAGE_CONNECTION_FILE', raising=False)
    supervisor = StorageSupervisor()
    with pytest.raises(StorageError) as error:
        _ = supervisor.client
    assert error.value.code == 'database_unavailable'
    assert error.value.request_not_dispatched


def test_dead_child_closes_old_client_before_recovery_callback(monkeypatch):
    monkeypatch.delenv('TOFU_STORAGE_CONNECTION_FILE', raising=False)
    supervisor = StorageSupervisor()
    events = []

    class Child:
        stdin = None
        pid = 123

        def poll(self):
            return -9

    class Client:
        def close(self):
            events.append('closed')

    child = Child()
    supervisor._process = child
    supervisor._client = Client()
    supervisor.add_crash_callback(lambda code: events.append(('restart', code)))
    supervisor._monitor_process(child)
    assert events == ['closed', ('restart', -9)]


class _Adapter:
    def __init__(self, responses):
        self.responses = list(responses)
        self.seen = []

    def request(self, operation, body, command_id, deadline_unix_ms):
        self.seen.append((operation, command_id))
        outcome = self.responses.pop(0)
        if isinstance(outcome, BaseException):
            raise outcome
        return outcome

    def request_many(self, requests, deadline_unix_ms):
        return [self.responses.pop(0) for _ in requests]

    def probe_liveness(self):
        return True

    def set_timeout(self, _seconds):
        pass

    def close(self):
        pass


class _AdapterClient(StorageClient):
    def __init__(self, adapter):
        self.adapter = adapter
        super().__init__(
            '127.0.0.1', 0, b's' * 48, owner_id=7, tenant_id=3,
            _transport_adapter=adapter)


def test_retained_native_client_uses_recovered_authority_without_new_receipt():
    old_adapter = _Adapter([OSError('lost committed response')])
    new_adapter = _Adapter([{'status': 0, 'payload': {'version': 1},
                             'error_code': None, 'error_message': None,
                             'retryable': False}])
    old = _AdapterClient(old_adapter)
    new = _AdapterClient(new_adapter)
    old.bind_runtime_recovery(lambda _pause: new)
    try:
        assert old.command(
            'record.put', {'namespace': 'n', 'key': 'k'},
            'stable-receipt') == {'version': 1}
        assert old_adapter.seen == [('record.put', 'stable-receipt')]
        assert new_adapter.seen == [('record.put', 'stable-receipt')]
    finally:
        old.close()
        new.close()
