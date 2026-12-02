"""Wire-level failure injection for the Rust SQL authority (``storage.v1``).

Raw ``storage.v1`` frames — malformed, unauthenticated, expired, oversized, and
torn — are sent to an isolated Rust ``tofu-sql-authority`` instance, verifying
protocol enforcement, keep-alive semantics, receipt replay/reuse conflict, and
SIGKILL durability across restart.
"""

from __future__ import annotations

from contextlib import closing
import json
import os
from pathlib import Path
import signal
import socket
import sqlite3
import struct
import time

import pytest

from lib.storage import StorageSupervisor
from tests.support.rust_sql_authority import rust_authority_binary

pytestmark = [pytest.mark.unit, pytest.mark.serial]


class _Authority:
    def __init__(self, root: Path):
        self.root = root
        self.database = root / 'data' / 'tofu.db'
        binary = rust_authority_binary()
        self.supervisor = StorageSupervisor(
            project_root=root,
            backend='sqlite',
            startup_timeout=60.0,
            sql_authority_command=(str(binary), 'serve'),
        )
        self.supervisor.start()

    def stop(self) -> None:
        self.supervisor.stop()


@pytest.fixture()
def authority(tmp_path):
    inst = _Authority(tmp_path / 'rust')
    try:
        yield inst
    finally:
        inst.stop()


def _endpoint(authority: _Authority) -> tuple[int, str]:
    return authority.supervisor._endpoint_port, authority.supervisor._token


def _exchange(port: int, frame: bytes, *, half_close=True) -> dict | None:
    with socket.create_connection(('127.0.0.1', port), timeout=15) as connection:
        connection.sendall(frame)
        if half_close:
            connection.shutdown(socket.SHUT_WR)
        header = b''
        while len(header) < 4:
            chunk = connection.recv(4 - len(header))
            if not chunk:
                return None
            header += chunk
        (size,) = struct.unpack('!I', header)
        body = b''
        while len(body) < size:
            chunk = connection.recv(size - len(body))
            if not chunk:
                return None
            body += chunk
        return json.loads(body)


def _frame(message: dict | bytes) -> bytes:
    body = message if isinstance(message, bytes) else json.dumps(message).encode()
    return struct.pack('!I', len(body)) + body


def _request(token: str, **fields) -> dict:
    request = {
        'protocol': 'storage.v1', 'request_id': 'wire-case', 'auth': token,
        'deadline_unix_ms': int(time.time() * 1000) + 15_000,
        'kind': 'query', 'operation': 'system.schema_version', 'payload': {},
    }
    for key, value in fields.items():
        if value is _ABSENT:
            request.pop(key, None)
        else:
            request[key] = value
    return request


_ABSENT = object()

ERROR_CASES = {
    'protocol mismatch': ({'protocol': 'storage.v0'}, 'database_protocol_error'),
    'bad auth': ({'auth': 'x' * 64}, 'database_protocol_error'),
    'missing auth': ({'auth': _ABSENT}, 'database_protocol_error'),
    'missing deadline': ({'deadline_unix_ms': _ABSENT}, 'database_protocol_error'),
    'float deadline': ({'deadline_unix_ms': 1.5e13}, 'database_protocol_error'),
    'expired deadline': ({'deadline_unix_ms': 1}, 'database_timeout'),
    'missing request id': ({'request_id': _ABSENT}, 'database_protocol_error'),
    'long request id': ({'request_id': 'r' * 65}, 'database_protocol_error'),
    'invalid operation name': ({'operation': 'System.Bad'}, 'database_protocol_error'),
    'unknown operation': ({'operation': 'nothing.here'}, 'database_protocol_error'),
    'kind mismatch': ({'kind': 'command', 'command_id': 'c1'}, 'database_protocol_error'),
    'invalid kind': ({'kind': 'mystery'}, 'database_protocol_error'),
    'payload not object': ({'payload': [1, 2]}, 'database_protocol_error'),
    'payload missing': ({'payload': _ABSENT}, 'database_protocol_error'),
    'invalid priority': (
        {'operation': 'system.reclaim', 'kind': 'command', 'priority': 'urgent'},
        'database_protocol_error',
    ),
    'reclaim invalid integer': (
        {'operation': 'system.reclaim', 'kind': 'command', 'payload': {'max_pages': True}},
        'database_protocol_error',
    ),
    'watch invalid payload': (
        {'operation': 'worker_control.watch', 'payload': {'cursor': 1, 'x': 2}},
        'database_protocol_error',
    ),
    'watch with receipt': (
        {'operation': 'worker_control.watch', 'command_id': 'c'},
        'database_protocol_error',
    ),
    'watch invalid cursor': (
        {'operation': 'conversation_control.watch', 'payload': {'cursor': {'epoch': 1}}},
        'database_protocol_error',
    ),
    'native checkpoint receipt': (
        {'operation': 'native_checkpoint.capabilities', 'command_id': 'c'},
        'database_protocol_error',
    ),
    'maintenance unknown': (
        {'operation': 'nothing.here', 'kind': 'maintenance'},
        'database_protocol_error',
    ),
}


@pytest.mark.parametrize('case', sorted(ERROR_CASES), ids=lambda name: name)
def test_invalid_frame_cases_reject_with_expected_code(authority, case):
    fields, expected_code = ERROR_CASES[case]
    port, token = _endpoint(authority)
    response = _exchange(port, _frame(_request(token, **fields)))
    assert response is not None and response['ok'] is False, response
    assert response['error']['code'] == expected_code, response


def test_ok_wire_queries_and_maintenance(authority):
    port, token = _endpoint(authority)
    schema_reply = _exchange(port, _frame(_request(token)))
    assert schema_reply is not None and schema_reply['ok'] is True
    assert isinstance(schema_reply['result']['version'], int)

    reclaim = _exchange(port, _frame(_request(
        token, operation='system.reclaim', kind='command', payload={'min_free_pages': 0})))
    assert reclaim is not None and reclaim['ok'] is True

    integrity = _exchange(port, _frame(_request(
        token, operation='system.integrity_check', kind='maintenance')))
    assert integrity is not None and integrity['ok'] is True


def _operation_reply(authority: _Authority, request_id: str, operation: str, payload: dict) -> dict:
    port, token = _endpoint(authority)
    reply = _exchange(port, _frame(_request(
        token, request_id=request_id, operation=operation, payload=payload)))
    assert reply is not None, request_id
    return reply


def _success_reply(request_id: str, result: dict) -> dict:
    return {'protocol': 'storage.v1', 'request_id': request_id, 'ok': True, 'result': result}


def _failure_reply(request_id: str, code: str, message: str) -> dict:
    return {
        'protocol': 'storage.v1', 'request_id': request_id, 'ok': False,
        'error': {'code': code, 'message': message, 'operation_id': request_id,
                  'retryable': False, 'retry_after_ms': None},
    }


def _durable_snapshot(authority: _Authority) -> tuple[str, ...]:
    with closing(sqlite3.connect(f'{authority.database.as_uri()}?mode=ro', uri=True)) as connection:
        connection.execute('BEGIN')
        return tuple(connection.iterdump())


def _wait_for_seed_projection(authority: _Authority) -> None:
    deadline = time.monotonic() + 15
    with closing(sqlite3.connect(f'{authority.database.as_uri()}?mode=ro', uri=True)) as connection:
        while connection.execute('SELECT 1 FROM storage_projection_outbox LIMIT 1').fetchone():
            assert time.monotonic() < deadline, 'seed projection did not drain'
            time.sleep(0.01)


def test_tofusql_query_refuses_native_only_operation(authority, record_property):
    record_property('sql_authority_wire_operation', 'tofusql.query')
    request_id = 'tofusql-native-only'
    expected = _failure_reply(request_id, 'database_unavailable',
                              'tofusql.query is served only by the Tofu-DB engine')
    before = _durable_snapshot(authority)
    reply = _operation_reply(authority, request_id, 'tofusql.query',
                             {'query': 'SELECT count(*) AS n FROM storage_records'})
    assert reply == expected
    assert _durable_snapshot(authority) == before


def _seed_resume_sources(authority: _Authority) -> dict[str, dict]:
    client = authority.supervisor.client
    scope = {'conversation_id': 'wire-resume-plan', 'user_id': 7}
    client.command('conversation.create', {
        'conv_id': scope['conversation_id'], 'user_id': scope['user_id'],
        'title': 'Wire resume plan', 'settings': {},
    }, 'resume-create')
    sources = {}
    for status in ('failed', 'interrupted', 'truncated', 'completed'):
        turn_id = f'resume-{status}'
        settled = client.command('turn.append_settled', {
            **scope, 'turn_id': turn_id, 'command_id': turn_id, 'actor': 'assistant',
            'status': status, 'projection': {'content': 'private projection sentinel'},
            'config': {'privateSentinel': 'accepted configuration'},
        }, turn_id)
        sources[status] = {
            **scope, 'turn_id': turn_id, 'attempt_id': settled['attempt']['attemptId'],
            'projection_revision': settled['turn']['projectionRevision'],
        }
    return sources


def _resume_plan_wire_cases(sources: dict[str, dict]):
    for status in ('failed', 'interrupted', 'truncated'):
        request_id = f'pin-{status}'
        source = sources[status]
        yield request_id, source, _success_reply(request_id, {
            'status': 'source_pinned', 'sourceStatus': status,
            'conversationId': source['conversation_id'], 'turnId': source['turn_id'],
            'attemptId': source['attempt_id'], 'projectionRevision': source['projection_revision'],
        })

    failed = sources['failed']
    stale = {'status': 'stale_source'}
    unavailable = {'status': 'source_unavailable'}
    for request_id, payload, expected in (
        ('stale-revision', {**failed, 'projection_revision': failed['projection_revision'] + 1}, stale),
        ('stale-attempt', {**failed, 'attempt_id': sources['truncated']['attempt_id']}, stale),
        ('foreign-owner', {**failed, 'user_id': failed['user_id'] + 1}, unavailable),
        ('missing-conversation', {**failed, 'conversation_id': 'missing-conversation'}, unavailable),
        ('missing-turn', {**failed, 'turn_id': 'missing-turn'}, unavailable),
        ('not-resumable', sources['completed'], unavailable),
    ):
        yield request_id, payload, _success_reply(request_id, expected)

    for request_id, field, value in (
        ('invalid-revision-negative', 'projection_revision', -1),
        ('invalid-revision-bool', 'projection_revision', True),
        ('invalid-revision-overflow', 'projection_revision', 2**63),
        ('invalid-attempt-empty', 'attempt_id', ''),
    ):
        yield request_id, {**failed, field: value}, _failure_reply(
            request_id, 'database_protocol_error', f'Invalid {field} in storage request')


def test_turn_resume_plan_read_wire_contract(authority, record_property):
    record_property('sql_authority_wire_operation', 'turn.resume.plan.read')
    sources = _seed_resume_sources(authority)
    _wait_for_seed_projection(authority)
    before = _durable_snapshot(authority)
    for request_id, payload, expected in _resume_plan_wire_cases(sources):
        reply = _operation_reply(authority, request_id, 'turn.resume.plan.read', payload)
        assert reply == expected, request_id
        assert _durable_snapshot(authority) == before, request_id


RAW_FRAMES = {
    'malformed json': _frame(b'{"protocol": '),
    'non-object frame': _frame(b'[1,2,3]'),
    'zero length': struct.pack('!I', 0),
    'oversized length': struct.pack('!I', 64 * 1024 * 1024 + 1),
}


@pytest.mark.parametrize('case', sorted(RAW_FRAMES), ids=lambda name: name)
def test_malformed_frames_reject_and_keep_serving(authority, case):
    port, token = _endpoint(authority)
    reply = _exchange(port, RAW_FRAMES[case])
    if reply is not None:
        assert reply['ok'] is False
    after = _exchange(port, _frame(_request(token)))
    assert after is not None and after['ok'] is True, after


def test_torn_frame_disconnect_never_dispatches_and_authority_survives(authority):
    port, token = _endpoint(authority)
    body = json.dumps(_request(token)).encode()
    with socket.create_connection(('127.0.0.1', port), timeout=5) as connection:
        connection.sendall(struct.pack('!I', len(body)) + body[: len(body) // 2])
    after = _exchange(port, _frame(_request(token)))
    assert after is not None and after['ok'] is True


def test_keep_alive_serves_consecutive_frames(authority):
    port, token = _endpoint(authority)
    replies = []
    with socket.create_connection(('127.0.0.1', port), timeout=15) as connection:
        for index in range(3):
            connection.sendall(_frame(_request(token, request_id=f'k{index}', keep_alive=True)))
            header = connection.recv(4, socket.MSG_WAITALL)
            (size,) = struct.unpack('!I', header)
            replies.append(json.loads(connection.recv(size, socket.MSG_WAITALL)))
    assert [r['request_id'] for r in replies] == ['k0', 'k1', 'k2']
    assert all(r['ok'] is True for r in replies)
    assert all(r['keep_alive']['idle_timeout_ms'] == 5000 for r in replies)


def test_unauthenticated_keep_alive_is_not_honored(authority):
    port, _token = _endpoint(authority)
    reply = _exchange(port, _frame(_request('bad-token' * 8, keep_alive=True)))
    assert reply['ok'] is False and 'keep_alive' not in reply


def test_health_and_watch_shapes(authority):
    port, token = _endpoint(authority)
    health = _exchange(port, _frame(_request(token, kind='health', operation='system.health')))
    assert health['ok'] and health['result']['ready'] is True
    assert {'ready', 'backend', 'protocol', 'preflight'} <= set(health['result'])
    watch = _exchange(port, _frame(_request(
        token, operation='worker_control.watch', payload={'cursor': None},
        deadline_unix_ms=int(time.time() * 1000) + 300)))
    assert watch['ok'], watch
    assert 'cursor' in watch['result']


def test_receipt_replay_and_reuse_conflict(authority):
    port, token = _endpoint(authority)
    put = dict(kind='command', operation='record.put', command_id='same-command',
               payload={'namespace': 'wire', 'key': 'k', 'value': {'n': 1}})
    first = _exchange(port, _frame(_request(token, **put)))
    replay = _exchange(port, _frame(_request(token, **put)))
    reused = _exchange(port, _frame(_request(token, **{**put, 'payload': {**put['payload'], 'value': 2}})))
    missing_id = _exchange(port, _frame(_request(token, **{**put, 'command_id': _ABSENT})))
    assert first['ok'] is True and first['result'] == replay['result']
    assert reused['ok'] is False and reused['error']['code'] == 'database_conflict'
    assert missing_id['ok'] is False and missing_id['error']['code'] == 'database_protocol_error'


def test_committed_command_survives_sigkill(authority):
    port, token = _endpoint(authority)
    put = dict(kind='command', operation='record.put', command_id='durable',
               payload={'namespace': 'wire', 'key': 'durable', 'value': {'kept': True}})
    acked = _exchange(port, _frame(_request(token, **put)))
    assert acked['ok'], acked
    process = authority.supervisor._process
    os.kill(process.pid, signal.SIGKILL)
    assert process.wait(timeout=30) == -signal.SIGKILL
    authority.supervisor.stop()
    authority.supervisor.start()
    port, token = _endpoint(authority)
    replay = _exchange(port, _frame(_request(token, **put)))
    read = _exchange(port, _frame(_request(
        token, operation='record.get', payload={'namespace': 'wire', 'key': 'durable'})))
    assert replay['result'] == acked['result']
    assert (read['result']['value'], read['result']['version']) == ({'kept': True}, 1)
