"""Unit tests for the application-facing storage.v2 client boundary.

The Rust client owns transport, pool, replay and deadlines. These tests drive
it through a scripted in-process adapter (the same connector the supervisor's
embedded engine uses), so every public outcome — owner injection, retry,
taxonomy, commit notices, readiness and pool counters — is exercised without a
live daemon. The standalone Rust suite owns wire framing and the parking
schedules; ``test_storage_v2_rust_client_differential.py`` compares the whole
boundary with the standalone crate on real daemons.
"""

from __future__ import annotations

import asyncio
import threading
import time
from typing import Any

import pytest

from lib.storage import commit_events as commit_events_module
from lib.storage import v2_client as v2_module
from lib.storage.deadline_policy import (
    reset_storage_service_observations,
    storage_service_estimate,
)
from lib.storage.errors import StorageError
from lib.storage.v2_client import StorageV2Client
from tofu_db.generated_v2 import MAX_COMMIT_NOTICE_KEYS

pytestmark = pytest.mark.unit

_SECRET = b's' * 48


class _Adapter:
    """Scripted session connector shared by every session of one client.

    ``request`` pops one envelope (or raises one transport exception);
    ``request_many`` pops one list of envelopes, mirroring one pipelined
    exchange. Both record what the Rust client actually put on the wire.
    """

    def __init__(self):
        self.responses: list[Any] = []
        self.seen: list[dict[str, Any]] = []
        self.calls = 0
        self.probes = 0
        self.closed = False

    def request(self, operation, body, command_id, deadline_unix_ms):
        self.calls += 1
        self.seen.append({
            'operation': operation,
            'payload': dict(body),
            'command_id': command_id,
        })
        outcome = self.responses.pop(0)
        if isinstance(outcome, BaseException):
            raise outcome
        return outcome

    def request_many(self, requests, deadline_unix_ms):
        self.calls += 1
        for operation, body in requests:
            self.seen.append({
                'operation': operation,
                'payload': dict(body),
                'command_id': None,
                'pipelined': True,
            })
        outcome = self.responses.pop(0)
        if isinstance(outcome, BaseException):
            raise outcome
        return outcome

    def probe_liveness(self):
        self.probes += 1
        return not self.closed

    def set_timeout(self, _seconds):
        pass

    def close(self):
        pass


class _AdapterClient(StorageV2Client):
    """A client whose sessions come from the scripted adapter (no socket)."""

    def __init__(self, adapter: _Adapter, **kwargs):
        self.adapter = adapter
        super().__init__(
            '127.0.0.1', 0, _SECRET,
            owner_id=kwargs.pop('owner_id', 7),
            tenant_id=kwargs.pop('tenant_id', 3),
            _transport_adapter=adapter,
            **kwargs,
        )


def _ok(payload: Any = None) -> dict[str, Any]:
    return {
        'status': 0, 'payload': payload,
        'error_code': None, 'error_message': None, 'retryable': False,
    }


def _err(code: str, message: str = 'boom', retryable: bool = False) -> dict[str, Any]:
    return {
        'status': 1, 'payload': None,
        'error_code': code, 'error_message': message, 'retryable': retryable,
    }


def _client(adapter: _Adapter | None = None, **kwargs) -> _AdapterClient:
    adapter = adapter if adapter is not None else _Adapter()
    return _AdapterClient(adapter, **kwargs)


@pytest.fixture(autouse=True)
def _clean_service_observations():
    reset_storage_service_observations()
    yield
    reset_storage_service_observations()


# ── Construction and identity ───────────────────────────────────────────
def test_constructor_validation() -> None:
    with pytest.raises(ValueError):
        StorageV2Client('8.8.8.8', 4000, _SECRET, owner_id=1, tenant_id=1)
    with pytest.raises(ValueError):
        StorageV2Client('127.0.0.1', 4000, b'short', owner_id=1, tenant_id=1)
    with pytest.raises(ValueError):
        StorageV2Client('127.0.0.1', 4000, _SECRET, owner_id=0, tenant_id=1)


def test_missing_native_extension_fails_closed(monkeypatch) -> None:
    from lib.storage import _v2_native

    _v2_native.reset_native_client_for_tests()
    monkeypatch.setattr(v2_module, 'load_native_client',
                        lambda: (_ for _ in ()).throw(
                            RuntimeError('native client missing')))
    with pytest.raises(RuntimeError, match='native client missing'):
        _client()


def test_query_returns_result_and_injects_owner() -> None:
    adapter = _Adapter()
    adapter.responses = [_ok({'count': 4})]
    assert _client(adapter).query('conversation.count', {}, deadline=5.0) == {'count': 4}
    assert adapter.seen[0]['payload'] == {'user_id': 7}
    assert adapter.seen[0]['command_id'] is None


def test_query_accepts_shared_mapping_views() -> None:
    from types import MappingProxyType

    adapter = _Adapter()
    adapter.responses = [_ok({'version': 1})]
    payload = MappingProxyType({'namespace': 'synthetic.point', 'key': '点-read'})
    assert _client(adapter).query('record.get', payload, deadline=5.0) == {
        'version': 1}
    assert adapter.seen[0]['payload'] == {
        'namespace': 'synthetic.point', 'key': '点-read', 'user_id': 7}
    assert dict(payload) == {'namespace': 'synthetic.point', 'key': '点-read'}


def test_query_does_not_overwrite_explicit_owner() -> None:
    adapter = _Adapter()
    adapter.responses = [_ok({})]
    _client(adapter).query('conversation.count', {'user_id': 9}, deadline=5.0)
    assert adapter.seen[0]['payload']['user_id'] == 9


def test_system_schema_query_keeps_its_empty_payload_contract() -> None:
    adapter = _Adapter()
    adapter.responses = [_ok({'version': 62})]
    assert _client(adapter).query('system.schema_version', {}) == {'version': 62}
    assert adapter.seen[0]['payload'] == {}


def test_system_schema_query_does_not_silently_discard_invalid_fields() -> None:
    adapter = _Adapter()
    adapter.responses = [_err('database_protocol_error', 'invalid')]
    with pytest.raises(StorageError):
        _client(adapter).query('system.schema_version', {'user_id': 9})
    assert adapter.seen[0]['payload'] == {'user_id': 9}


@pytest.mark.parametrize(('operation', 'selector'), [
    ('swarm.session.save', {'save_mode': 'launch'}),
    ('swarm.session.save', {'save_mode': 'update'}),
    ('swarm.session.save', {'save_mode': 'roster'}),
    ('swarm.session.save', {'save_mode': 'admit'}),
    ('swarm.session.save', {'save_mode': 'continue_rebind'}),
    ('swarm.session.terminate', {'run_id': 'stale'}),
    ('swarm.agent.save', {'run_id': 'stale'}),
    ('swarm.agent.append', {'run_id': 'stale'}),
    ('swarm.agent.checkpoint.mark', {'run_id': 'stale'}),
    ('swarm.agents.mark_delivered', {'task_id': 'stale'}),
    ('swarm.session.delete_exact', {}),
    ('swarm.session.lifecycle.get', {}),
])
def test_native_adapter_routes_exact_swarm_lifecycle_through_transport(
        operation, selector):
    adapter = _Adapter()
    payload = {'swarm_key': 'shared', **selector}
    result = {'routed': operation}
    adapter.responses = [_ok(result)]
    port = _client(adapter)
    if operation == 'swarm.session.lifecycle.get':
        assert port.query(operation, payload, deadline=5.0) == result
        command_id = None
    else:
        assert port.command(operation, payload, command_id='swarm', deadline=5.0) == result
        command_id = 'swarm'
    assert adapter.seen == [
        {'operation': operation, 'payload': {**payload, 'user_id': 7},
         'command_id': command_id},
    ]


@pytest.mark.parametrize('continuation', [{}, {'after_agent_id': 'a', 'snapshot_cut': 'a' * 64}])
def test_native_adapter_preserves_swarm_checkpoint_cut_selectors(continuation):
    adapter = _Adapter()
    payload = {'swarm_key': 'shared', 'expected_task_id': 'run',
               'expected_updated_at': 1, 'user_id': 7, **continuation}
    result = {'agents': [], 'next_after_agent_id': None, 'snapshot_cut': 'a' * 64}
    adapter.responses = [_ok(result)]
    assert _client(adapter).query('swarm.agents.page', payload, deadline=5.0) == result
    assert adapter.seen == [
        {'operation': 'swarm.agents.page', 'payload': payload, 'command_id': None},
    ]


# ── Commands and the committed-event envelope ───────────────────────────
def test_command_uses_caller_supplied_command_id() -> None:
    adapter = _Adapter()
    adapter.responses = [_ok({'ok': True})]
    _client(adapter).command('conversation.create', {'user_id': 7}, 'pinned-id', deadline=5.0)
    assert adapter.seen[0]['command_id'] == 'pinned-id'


def test_command_generates_a_receipt_identity() -> None:
    adapter = _Adapter()
    adapter.responses = [_ok({'ok': True})]
    _client(adapter).command('conversation.create', {'user_id': 7}, None, deadline=5.0)
    sent = adapter.seen[0]['command_id']
    assert isinstance(sent, str) and sent.startswith('conversation.create:')


def test_maintenance_sends_generated_command_id() -> None:
    adapter = _Adapter()
    adapter.responses = [_ok({'projects': []})]
    result = _client(adapter).maintenance(
        'project_brain.recovery.snapshot', {}, deadline=5.0)
    assert result == {'projects': []}
    sent = adapter.seen[0]['command_id']
    assert isinstance(sent, str) and sent.startswith(
        'project_brain.recovery.snapshot:')


def test_command_unwraps_committed_envelope_and_publishes(monkeypatch) -> None:
    published: list = []
    monkeypatch.setattr(v2_module, 'publish_committed_events',
                        lambda events: published.append(list(events)))
    adapter = _Adapter()
    adapter.responses = [_ok({
        '_storageCommitContract': 'storage.committed-events/v1',
        'events': [{'type': 'turn', 'id': 1}],
        'value': {'applied': True},
    })]
    result = _client(adapter).command(
        'conversation.create', {'user_id': 7}, 'cid-9', deadline=5.0)
    assert result == {'applied': True}
    assert published == [[{'type': 'turn', 'id': 1}]]


def test_command_rejects_unknown_commit_contract() -> None:
    adapter = _Adapter()
    adapter.responses = [_ok({
        '_storageCommitContract': 'storage.committed-events/v2',
        'events': [], 'value': None,
    })]
    with pytest.raises(StorageError) as excinfo:
        _client(adapter).command(
            'conversation.create', {'user_id': 7}, 'cid-3', deadline=5.0)
    assert excinfo.value.code == 'database_protocol_error'


def test_command_publishes_only_after_a_successful_commit(monkeypatch) -> None:
    published: list = []
    monkeypatch.setattr(v2_module, 'publish_committed_events', published.extend)
    adapter = _Adapter()
    adapter.responses = [_err('database_forbidden', 'no')]
    with pytest.raises(StorageError):
        _client(adapter).command('turn.event.record', {}, 'cid')
    assert published == []


def test_native_notice_is_mapped_to_owned_conversation_wakeup(monkeypatch):
    published = []
    monkeypatch.setattr(v2_module, 'publish_committed_events', published.extend)
    adapter = _Adapter()
    adapter.responses = [_ok({
        '_storageCommitContract': 'storage.committed-events/v1',
        'value': {'applied': True},
        'events': [{'contract': 'storage.commit-notice/v1', 'topic': 'conversation',
                    'userId': 7, 'key': 'owned-conversation', 'sequence': 42}],
    })]
    assert _client(adapter).command(
        'turn.event.record', {}, 'notice-command') == {'applied': True}
    assert published == [{
        'contract': 'storage.conversation-commit/v1', 'userId': 7,
        'event': {'conversationId': 'owned-conversation', 'syncSeq': 42},
    }]


@pytest.mark.parametrize('change', [
    'missing_value', 'oversized_notices', 'invalid_owner', 'foreign_owner',
    'oversized_key', 'invalid_utf8',
])
def test_malformed_native_notice_never_reaches_subscribers(monkeypatch, change):
    published = []
    monkeypatch.setattr(v2_module, 'publish_committed_events', published.extend)
    envelope = {
        '_storageCommitContract': 'storage.committed-events/v1',
        'value': True,
        'events': [{'contract': 'storage.commit-notice/v1', 'topic': 'conversation',
                    'userId': 7, 'key': 'owned', 'sequence': 1}],
    }
    if change == 'missing_value':
        envelope.pop('value')
    elif change == 'oversized_notices':
        envelope['events'] *= MAX_COMMIT_NOTICE_KEYS + 1
    elif change == 'foreign_owner':
        envelope['events'][0]['userId'] = 8
    elif change == 'oversized_key':
        envelope['events'][0]['key'] = 'x' * 2049
    elif change == 'invalid_utf8':
        envelope['events'][0]['key'] = '\ud800'
    else:
        envelope['events'][0]['userId'] = True
    adapter = _Adapter()
    adapter.responses = [_ok(envelope)]
    with pytest.raises(StorageError):
        _client(adapter).command('turn.event.record', {}, 'bad-notice-command')
    assert not published


# ── Retry and the failure taxonomy ──────────────────────────────────────
def test_command_maps_v2_error_codes() -> None:
    adapter = _Adapter()
    adapter.responses = [_err('authority_scope_mismatch', 'scope')]
    with pytest.raises(StorageError) as excinfo:
        _client(adapter).command(
            'conversation.create', {'user_id': 7}, 'cid-1', deadline=5.0)
    assert excinfo.value.code == 'database_forbidden'


def test_deadline_elapsed_maps_to_timeout_and_retries() -> None:
    adapter = _Adapter()
    adapter.responses = [_err('deadline_elapsed', 'slow', True), _ok({'ok': True})]
    assert _client(adapter).query('conversation.count', {}, deadline=5.0) == {'ok': True}
    assert adapter.calls == 2


def test_non_transient_read_error_is_not_retried() -> None:
    adapter = _Adapter()
    adapter.responses = [_err('authority_scope_mismatch', 'scope')]
    with pytest.raises(StorageError) as excinfo:
        _client(adapter).query('conversation.count', {}, deadline=5.0)
    assert excinfo.value.code == 'database_forbidden'
    assert adapter.calls == 1


def test_deadline_elapsed_non_retryable_command_retries_same_command_id() -> None:
    adapter = _Adapter()
    adapter.responses = [_err('deadline_elapsed', 'deadline_elapsed'), _ok({'ok': True})]
    assert _client(adapter).command(
        'record.put', {'namespace': 'n', 'key': 'k'}, 'cid-stable',
        deadline=5.0) == {'ok': True}
    assert adapter.calls == 2
    assert [row['command_id'] for row in adapter.seen] == ['cid-stable', 'cid-stable']


def test_command_unavailable_replays_same_command_id() -> None:
    adapter = _Adapter()
    adapter.responses = [
        OSError('connection refused'), OSError('connection reset by peer'),
        _ok({'applied': True}),
    ]
    result = _client(adapter).command(
        'record.put', {'namespace': 'n', 'key': 'k'}, 'cid-x', deadline=5.0)
    assert result == {'applied': True}
    assert adapter.calls == 3
    assert [row['command_id'] for row in adapter.seen] == ['cid-x'] * 3


def test_command_unavailable_exhaustion_still_raises_classified() -> None:
    adapter = _Adapter()
    adapter.responses = [OSError('connection refused')] * 16
    with pytest.raises(StorageError) as excinfo:
        _client(adapter).command(
            'record.put', {'namespace': 'n', 'key': 'k'}, 'cid-x', deadline=5.0)
    assert excinfo.value.code == 'database_unavailable'
    assert excinfo.value.retryable is True
    assert adapter.calls == 3


def test_transport_failure_maps_to_unavailable_and_retries() -> None:
    adapter = _Adapter()
    adapter.responses = [OSError('connection refused'), _ok({'count': 2})]
    assert _client(adapter).query('conversation.count', {}, deadline=5.0) == {'count': 2}
    assert adapter.calls == 2


def test_maintenance_does_not_replay_ambiguous_mutation() -> None:
    adapter = _Adapter()
    adapter.responses = [OSError('connection lost after dispatch'), _ok({})]
    with pytest.raises(StorageError):
        _client(adapter).maintenance('project_brain.recovery.snapshot', {})
    assert adapter.calls == 1


def test_resource_exhaustion_splits_by_retry_policy() -> None:
    adapter = _Adapter()
    adapter.responses = [_err('database_resource_exhausted', 'shed', True),
                         _ok({'ok': True})]
    assert _client(adapter).query('conversation.count', {}, deadline=5.0) == {'ok': True}
    assert adapter.calls == 2

    adapter = _Adapter()
    adapter.responses = [_err('database_resource_exhausted', 'bound', False)]
    with pytest.raises(StorageError) as excinfo:
        _client(adapter).query('conversation.count', {}, deadline=5.0)
    assert excinfo.value.code == 'database_resource_exhausted'
    assert excinfo.value.retryable is False
    assert adapter.calls == 1


def test_error_response_stamps_the_operation_on_the_storage_error() -> None:
    adapter = _Adapter()
    adapter.responses = [_err('database_protocol_error', 'database_protocol_error')]
    with pytest.raises(StorageError) as excinfo:
        _client(adapter).command('turn.event.record', {'x': 1}, 'cid-op', deadline=5.0)
    assert excinfo.value.code == 'database_protocol_error'
    assert excinfo.value.operation_id == 'turn.event.record'


def test_busy_command_uses_the_full_attempt_schedule() -> None:
    adapter = _Adapter()
    adapter.responses = [_err('database_busy', 'busy', True)] * 3 + [_ok({'ok': True})]
    assert _client(adapter).command(
        'record.put', {'namespace': 'n', 'key': 'k'}, 'cid-busy',
        deadline=5.0) == {'ok': True}
    assert adapter.calls == 4


def test_availability_retries_escalate_beyond_the_healthy_blip_hint():
    delays = []

    def retry(notice):
        delays.append(notice['pause'])

    adapter = _Adapter()
    adapter.responses = [
        _err('database_unavailable', 'starved', True),
        _err('database_unavailable', 'starved', True),
        _ok({'count': 1}),
    ]
    client = _client(adapter)
    client._native.set_observer(type('Observer', (), {
        'rpc': lambda *args: None,
        'retry': staticmethod(retry),
        'slow_wait': lambda *args: None,
        'committed_events': lambda *args: None,
        'committed_operation': lambda *args: None,
    })())
    assert client.query('conversation.count', {}, deadline=5.0) == {'count': 1}
    # The first retry keeps the healthy 50 ms hint; the next escalates.
    assert delays[0] >= 0.05
    assert delays[1] > delays[0]


def test_successful_calls_feed_the_observed_service_deadline() -> None:
    adapter = _Adapter()
    adapter.responses = [_ok({'n': index}) for index in range(8)]
    client = _client(adapter)
    for index in range(8):
        assert client.query('conversation.count', {}) == {'n': index}
    assert storage_service_estimate('query', 'conversation.count') is not None


# ── query_many ──────────────────────────────────────────────────────────
def test_query_many_answers_each_read_in_one_exchange_with_the_owner_injected() -> None:
    adapter = _Adapter()
    adapter.responses = [[_ok({'n': 1}), _ok(None), _ok({'n': 3})]]
    reads = [('record.get', {'namespace': 'n', 'key': str(index)}) for index in range(3)]
    assert _client(adapter).query_many(reads, deadline=5.0) == [{'n': 1}, None, {'n': 3}]
    assert adapter.calls == 1
    assert [seen['payload']['user_id'] for seen in adapter.seen] == [7, 7, 7]


def test_query_many_rereads_a_transient_answer_through_query_and_keeps_a_refusal() -> None:
    adapter = _Adapter()
    adapter.responses = [
        [_ok({'n': 1}), _err('database_busy', 'busy', True),
         _err('database_protocol_error', 'bad read')],
        _ok({'n': 2}),
    ]
    reads = [('record.get', {'namespace': 'n', 'key': str(index)}) for index in range(3)]
    first, second, third = _client(adapter).query_many(reads, deadline=5.0)
    assert (first, second) == ({'n': 1}, {'n': 2})
    assert isinstance(third, StorageError) and third.code == 'database_protocol_error'
    assert adapter.calls == 2 and 'pipelined' not in adapter.seen[-1]


def test_query_many_sends_a_read_that_needs_a_streamed_upload_alone() -> None:
    adapter = _Adapter()
    adapter.responses = [[_ok({'n': 0}), None], _ok({'n': 1})]
    reads = [('record.get', {'namespace': 'n', 'key': str(index)}) for index in range(2)]
    assert _client(adapter).query_many(reads, deadline=5.0) == [{'n': 0}, {'n': 1}]
    assert adapter.calls == 2 and 'pipelined' not in adapter.seen[-1]


def test_query_many_rereads_every_read_after_a_failed_exchange() -> None:
    adapter = _Adapter()
    adapter.responses = [OSError('closed'), _ok({'n': 0}), _ok({'n': 1})]
    reads = [('record.get', {'namespace': 'n', 'key': str(index)}) for index in range(2)]
    assert _client(adapter).query_many(reads, deadline=5.0) == [{'n': 0}, {'n': 1}]
    assert adapter.calls == 3


def test_send_query_many_declines_and_query_many_still_answers() -> None:
    adapter = _Adapter()
    client = _client(adapter)
    reads = [('record.get', {'key': 'a'}), ('record.get', {'key': 'b'})]
    assert client.send_query_many(reads) is None
    adapter.responses = [[_ok({'n': 1}), _ok({'n': 2})]]
    assert client.query_many(reads) == [{'n': 1}, {'n': 2}]


# ── Cleanup semantics that the Python boundary must keep ────────────────
@pytest.mark.parametrize('limit', [1, 500, 5000])
def test_cleanup_translates_bounded_progress(limit) -> None:
    from lib.storage.generated_v2_semantics import BOUNDED_PROGRESS_OPERATIONS
    maximum = BOUNDED_PROGRESS_OPERATIONS['turn.cleanup']['nativeMaximumLimit']
    adapter = _Adapter()
    adapter.responses = [_ok({'deletedAttempts': 1, 'scannedIndexEntries': 1})]
    assert _client(adapter).command('turn.cleanup', {'limit': limit}, 'cleanup') == 1
    assert adapter.seen[0]['payload']['limit'] == min(limit, maximum)


@pytest.mark.parametrize('result', [{}, {'deletedAttempts': True}, {'deletedAttempts': -1}])
def test_cleanup_rejects_malformed_progress(result) -> None:
    adapter = _Adapter()
    adapter.responses = [_ok(result)]
    with pytest.raises(StorageError, match='Malformed turn.cleanup'):
        _client(adapter).command('turn.cleanup', {}, 'cleanup')


@pytest.mark.parametrize('limit', [True, 0, -1, 5001, '64'])
def test_cleanup_rejects_invalid_limit_before_dispatch(limit) -> None:
    adapter = _Adapter()
    with pytest.raises(StorageError, match='Invalid turn.cleanup limit'):
        _client(adapter).command('turn.cleanup', {'limit': limit}, 'cleanup')
    assert adapter.calls == 0


def test_generic_commit_notices_translate_after_progress_unwrap(monkeypatch) -> None:
    published = []
    monkeypatch.setattr(v2_module, 'publish_committed_events', published.extend)
    adapter = _Adapter()
    adapter.responses = [_ok({
        '_storageCommitContract': 'storage.committed-events/v1',
        'value': {'deletedAttempts': 1},
        'events': [{'contract': 'storage.commit-notice/v1', 'topic': 'conversation',
                    'key': 'conv', 'userId': 7, 'sequence': 9}],
    })]
    assert _client(adapter).command('turn.cleanup', {}, 'cleanup') == 1
    assert published == [{
        'contract': 'storage.conversation-commit/v1', 'userId': 7,
        'event': {'conversationId': 'conv', 'syncSeq': 9},
    }]


# ── Pool, close and readiness ───────────────────────────────────────────
def test_pool_reuses_an_idle_session_and_reports_counters() -> None:
    adapter = _Adapter()
    client = _client(adapter)
    adapter.responses = [_ok({'n': 1})]
    assert client.query('conversation.count', {}) == {'n': 1}
    snapshot = client.resource_snapshot()
    assert snapshot == {
        'capacity': 4, 'used': 0, 'idle': 1, 'retiring': 0,
        'completed': 1, 'ceiling': 4,
    }
    adapter.responses = [_ok({'n': 2})]
    assert client.query('conversation.count', {}) == {'n': 2}
    assert adapter.probes == 1
    assert client.resource_snapshot()['completed'] == 2


def test_pool_retires_a_closed_idle_session() -> None:
    adapter = _Adapter()
    client = _client(adapter)
    adapter.responses = [_ok({'n': 1})]
    client.query('conversation.count', {})
    adapter.closed = True
    adapter.responses = [_ok({'n': 2})]
    assert client.query('conversation.count', {}) == {'n': 2}
    # The stale idle session was probed and retired; the call opened a new one.
    assert adapter.probes == 1


def test_close_rejects_new_work_and_is_idempotent() -> None:
    adapter = _Adapter()
    client = _client(adapter)
    client.close()
    client.close()
    with pytest.raises(StorageError) as excinfo:
        client.query('conversation.count', {})
    assert excinfo.value.code == 'database_unavailable'
    assert adapter.calls == 0


def test_readiness_budget_resizes_idle_retention_and_ceiling() -> None:
    client = _client()
    client.set_readiness_budget({'maximumConnections': 8})
    assert client.resource_snapshot()['ceiling'] == 4
    client.resize_resource_capacity(2)
    assert client.resource_snapshot()['capacity'] == 2
    with pytest.raises(ValueError):
        client.resize_resource_capacity(5)
    with pytest.raises(ValueError):
        client.resize_resource_capacity(0)


def test_event_batch_composition_budget_is_cached_from_readiness() -> None:
    declaration = {
        'contract': 'tofu.native-event-batch-composition/v1',
        'maximumCarriedPayloadBytes': 4096,
        'transactionHeadroomBytes': 1024,
        'streamSegmentHeaderBytes': 53,
        'streamEventHeaderBytes': 13,
        'eventEnvelopeBytes': 6,
        'metadataBaseBytes': 900,
        'metadataTaskIdCopies': 10,
        'metadataTypeCopies': 4,
    }
    client = _client()
    assert client.event_batch_composition_budget() is None
    client.set_readiness_budget({'eventBatchComposition': declaration})
    assert client.event_batch_composition_budget().maximum_carried_payload_bytes == 4096
    client.set_readiness_budget({})
    assert client.event_batch_composition_budget() is None


def test_health_and_metrics_report_the_native_envelope() -> None:
    adapter = _Adapter()
    client = _client(adapter)
    adapter.responses = [_ok({'ready': True, 'model': 'native'}), _ok({'commits': 2})]
    health = client.health(deadline=1.0)
    assert health['ready'] is True and health['backend'] == 'tofudb'
    metrics = client.metrics(deadline=1.0)
    assert metrics['commits'] == 2 and metrics['protocol'] == 'storage.v2'


# ── Recovery and cancellation ───────────────────────────────────────────
def test_bound_runtime_replays_on_the_ready_generation() -> None:
    adapter = _Adapter()
    client = _client(adapter)
    recovery_adapter = _Adapter()
    recovery_adapter.responses = [_ok({'n': 2})]
    recovery = _client(recovery_adapter)
    pauses = []

    def resolve(pause):
        pauses.append(pause)
        return recovery

    client.bind_runtime_recovery(resolve)
    adapter.responses = [_err('database_unavailable', 'restarting', True)]
    assert client.query('conversation.count', {}) == {'n': 2}
    assert pauses and recovery_adapter.calls == 1
    assert adapter.calls == 1


def test_recovery_scope_change_is_a_database_integrity_failure() -> None:
    adapter = _Adapter()
    client = _client(adapter)
    recovery = _client(_Adapter(), owner_id=8)

    client.bind_runtime_recovery(lambda _pause: recovery)
    adapter.responses = [_err('database_unavailable', 'restarting', True)]
    with pytest.raises(StorageError) as excinfo:
        client.query('conversation.count', {}, deadline=1.0)
    assert excinfo.value.code == 'database_integrity'


def test_recovery_resolver_exception_is_re_raised() -> None:
    adapter = _Adapter()
    client = _client(adapter)

    def resolve(_pause):
        raise RuntimeError('runtime stopping')

    client.bind_runtime_recovery(resolve)
    adapter.responses = [_err('database_unavailable', 'restarting', True)]
    with pytest.raises(RuntimeError, match='runtime stopping'):
        client.query('conversation.count', {}, deadline=1.0)


def test_call_on_an_event_loop_thread_keeps_its_attempt_bound() -> None:
    adapter = _Adapter()
    client = _client(adapter)
    adapter.responses = [_err('database_unavailable', 'restarting', True)] * 3
    recovery = _client(_Adapter())
    client.bind_runtime_recovery(lambda _pause: recovery)

    async def call() -> None:
        with pytest.raises(StorageError) as excinfo:
            client.query('conversation.count', {}, deadline=1.0)
        assert excinfo.value.code == 'database_unavailable'

    asyncio.run(call())
    assert adapter.calls == 3


def test_pre_cancelled_call_does_not_dispatch() -> None:
    from tofu_db._request_cancellation import RequestCancellation

    adapter = _Adapter()
    cancellation = RequestCancellation()
    cancellation.cancel()
    with pytest.raises(StorageError) as excinfo:
        _client(adapter).query(
            'conversation.count', {}, cancellation=cancellation)
    assert excinfo.value.code == 'database_unavailable'
    assert excinfo.value.request_not_dispatched is True
    assert adapter.calls == 0


def test_cancelling_between_attempts_stops_replay() -> None:
    from tofu_db._request_cancellation import RequestCancellation

    adapter = _Adapter()
    cancellation = RequestCancellation()

    def request(operation, body, command_id, deadline_unix_ms):
        adapter.calls += 1
        cancellation.cancel()
        raise OSError('interrupted')

    adapter.request = request
    with pytest.raises(StorageError) as excinfo:
        _client(adapter).query(
            'conversation.count', {}, deadline=1.0, cancellation=cancellation)
    assert excinfo.value.code == 'database_unavailable'
    assert adapter.calls == 1


def test_checkpoint_capability_does_not_hold_the_gil_against_a_python_peer():
    """A Python relay/observer thread must keep running during the probe."""
    import json

    from tests.storage.test_storage_v2_wire_admission import _FakeDaemon, _response_frame

    payload = json.dumps({
        'format': 'tofu.native-checkpoint-transport/v1',
        'available': True,
        'runtime_id': '123e4567-e89b-12d3-a456-426614174000',
        'maximum_response_bytes': 1024,
    }).encode()
    daemon = _FakeDaemon(
        lambda conn, correlation: conn.sendall(
            _response_frame(correlation, payload)))
    client = StorageV2Client(
        '127.0.0.1', daemon.port, _SECRET, owner_id=7, tenant_id=3, timeout=2.0)
    try:
        assert client.native_checkpoint_available(user_id=7) is True
    finally:
        client.close()
        daemon.join()


# ── Watches and checkpoint control (native/transport ports) ────────────
def test_worker_watch_sends_only_the_cursor_and_returns_the_page() -> None:
    adapter = _Adapter()
    adapter.responses = [_ok({'cursor': 'next', 'changed': True})]
    result = _client(adapter).worker_watch(
        cursor='cursor-1', deadline_unix_ms=int((time.time() + 5) * 1000))
    assert result == {'cursor': 'next', 'changed': True}
    assert adapter.seen[0]['operation'] == 'worker_control.watch'
    assert adapter.seen[0]['payload'] == {'cursor': 'cursor-1'}


_CHECKPOINT_CAPABILITIES = {
    'format': 'tofu.native-checkpoint-transport/v1',
    'available': True,
    'runtime_id': '123e4567-e89b-12d3-a456-426614174000',
    'maximum_response_bytes': 1 << 20,
}


def test_native_checkpoint_capability_and_control() -> None:
    adapter = _Adapter()
    client = _client(adapter)
    adapter.responses = [_ok(dict(_CHECKPOINT_CAPABILITIES))]
    assert client.native_checkpoint_available(user_id=7) is True
    assert adapter.seen[-1]['operation'] == 'native_checkpoint.capabilities'
    adapter.responses = [_ok({
        'format': 'tofu.native-checkpoint-control/v1',
        'accepted': True, 'value': 1,
    })]
    result = client.native_checkpoint_control(
        'begin', {'k': 1}, user_id=7,
        deadline_unix_ms=int((time.time() + 5) * 1000),
        response_bytes=1024)
    assert result['accepted'] is True and result['value'] == 1
    assert adapter.seen[-1]['operation'] == 'native_checkpoint.control'
    with pytest.raises(StorageError) as excinfo:
        client.native_checkpoint_available(user_id=8)
    assert excinfo.value.code == 'database_forbidden'
