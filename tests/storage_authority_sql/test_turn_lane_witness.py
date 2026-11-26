"""A lane fence and the restart sweep agree on what keeps an Attempt live.

2026-11-26 incident: ``turn.create_pair`` answered ``turn_in_progress`` on
lanes whose only "live" Attempt was a row whose bound Worker job had already
ended — the settlement was refused or rolled back, so ``status='running'``
survived the work. Every later Turn of that conversation (a Coordinator wake
included) was refused, and ``turn.recover`` could never settle the row because
conversation attempts were excluded from its scope outright.
"""

from __future__ import annotations

from concurrent.futures import ThreadPoolExecutor
import hashlib
import sqlite3
import threading
import time

import pytest

from lib.storage.errors import StorageError
from lib.storage_authority_sql.adapters.sqlite import SQLiteBackend, SQLiteSession
from lib.storage_authority_sql.operations_pkg._common import _dump, _load
from lib.storage_authority_sql.operations_pkg._records import _record_put_owned
from lib.storage_authority_sql.operations_pkg._turns_lifecycle import _turn_recover
from lib.storage_authority_sql.operations_pkg._turns_write import _turn_create_pair
from lib.storage_authority_sql.schema import initialize_schema
from tests.storage_authority_sql.test_sqlite_read_pool import _config

pytestmark = pytest.mark.unit

_CONVERSATION = 'conv-lane-witness'
_USER = 41


def _seed_conversation(session):
    session.execute(
        'INSERT INTO storage_conversations '
        '(id,user_id,title,messages_json,created_at_ms,updated_at_ms,'
        'settings_json,msg_count,search_text,rev) VALUES (?,?,?,?,?,?,?,?,?,?)',
        (_CONVERSATION, _USER, 'witness', _dump([]), 1000, 1000, _dump({}), 0, '', 1),
    )


@pytest.fixture()
def session():
    connection = sqlite3.connect(':memory:')
    connection.row_factory = sqlite3.Row
    value = SQLiteSession(connection)
    initialize_schema(value)
    _seed_conversation(value)
    try:
        yield value
    finally:
        connection.close()


def _create(session, command_id, *, actor='human'):
    return _turn_create_pair(session, {
        'conversation_id': _CONVERSATION,
        'user_id': _USER,
        'command_id': command_id,
        'input_projection': {'content': command_id},
        'config': {},
        'input_actor': actor,
    })


def _bind_job(session, attempt_id, *, status='running'):
    """Give the Attempt its durable Worker job, as dispatch does."""
    task_id = f'conversation-attempt:{attempt_id}'
    session.execute(
        'INSERT INTO storage_worker_jobs '
        '(task_id,user_id,tenant_id,task_kind,payload_json,idempotency_key,'
        'request_digest,status,available_at_ms,created_at_ms,updated_at_ms,'
        'terminal_at_ms) VALUES (?,?,?,?,?,?,?,?,?,?,?,?)',
        (task_id, _USER, '', 'conversation-attempt', _dump({'attemptId': attempt_id}),
         f'job:{attempt_id}', '0' * 64, status, 1000, 1000, 1000,
         2000 if status in {'succeeded', 'failed', 'cancelled'} else 0),
    )
    session.execute(
        "UPDATE storage_generation_attempts SET status='running',task_id=?,started_at=? "
        'WHERE attempt_id=?',
        (task_id, 1500, attempt_id),
    )
    return task_id


def _end_job(session, task_id, status='cancelled'):
    session.execute(
        'UPDATE storage_worker_jobs SET status=?,terminal_at_ms=?,updated_at_ms=? '
        'WHERE task_id=?',
        (status, 2500, 2500, task_id),
    )


def test_a_live_attempt_still_refuses_a_second_turn(session):
    """The fence keeps refusing while the Attempt's own work may still run."""
    first = _create(session, 'witness-first')
    _bind_job(session, first['attempt']['attemptId'])
    with pytest.raises(StorageError) as busy:
        _create(session, 'witness-second')
    assert busy.value.code == 'turn_in_progress'


@pytest.mark.parametrize('job_status', ['succeeded', 'failed', 'cancelled'])
def test_an_attempt_whose_job_ended_no_longer_holds_the_lane(session, job_status):
    """A ``running`` Attempt whose job is terminal is provably dead: admit."""
    first = _create(session, 'witness-first')
    task_id = _bind_job(session, first['attempt']['attemptId'])
    _end_job(session, task_id, job_status)
    second = _create(session, 'witness-second')
    assert second['turn']['turnId'] != first['turn']['turnId']
    assert second['idempotentReplay'] is False


def test_a_goal_continuation_wake_is_admitted_after_the_job_ended(session):
    """The refused-forever Coordinator wake (``require_lane_idle``) recovers."""
    first = _create(session, 'witness-first')
    task_id = _bind_job(session, first['attempt']['attemptId'])
    _end_job(session, task_id, 'cancelled')
    wake = _create(session, 'witness-wake', actor='virtual_user')
    assert wake['attempt']['status'] == 'pending'


def test_recovery_settles_a_conversation_attempt_whose_job_ended(session):
    """``turn.recover`` may settle the dead row it used to exclude outright."""
    first = _create(session, 'witness-first')
    task_id = _bind_job(session, first['attempt']['attemptId'])
    _end_job(session, task_id, 'failed')
    result = _turn_recover(session, {'created_before_ms': int(time.time() * 1000) + 60_000})
    assert result['recovered'] == 1
    attempt = session.fetch_one(
        'SELECT status FROM storage_generation_attempts WHERE attempt_id=?',
        (first['attempt']['attemptId'],),
    )
    assert attempt['status'] not in {'pending', 'running'}


def test_recovery_leaves_a_conversation_attempt_whose_job_still_runs(session):
    """The sweep never settles work another process may still be executing."""
    first = _create(session, 'witness-first')
    _bind_job(session, first['attempt']['attemptId'], status='running')
    result = _turn_recover(session, {'created_before_ms': int(time.time() * 1000) + 60_000})
    assert result['recovered'] == 0
    attempt = session.fetch_one(
        'SELECT status FROM storage_generation_attempts WHERE attempt_id=?',
        (first['attempt']['attemptId'],),
    )
    assert attempt['status'] == 'running'


@pytest.fixture()
def backend(tmp_path):
    value = SQLiteBackend(_config(tmp_path))
    value.start()
    try:
        yield value
    finally:
        value.close()


def _command(backend, name, callback, *, deadline=10.0):
    return backend.command(
        'test.lane_witness', hashlib.sha256(name.encode()).hexdigest(), None,
        'user', callback, time.monotonic() + deadline, receipt_required=False)


def test_two_racing_turns_admit_exactly_one(backend):
    """Real contention through the sole writer: no weakening of the fence."""
    _command(backend, 'seed', _seed_conversation)

    def turn(command_id):
        return lambda session: _create(session, command_id)

    with ThreadPoolExecutor(max_workers=2) as executor:
        futures = [
            executor.submit(_command, backend, f'race-{index}', turn(f'race-{index}'))
            for index in range(2)
        ]
        outcomes = []
        for future in futures:
            try:
                outcomes.append(future.result(10)['turn']['turnId'])
            except StorageError as exc:
                assert exc.code == 'turn_in_progress'
                outcomes.append(None)
    assert outcomes.count(None) == 1
    assert len({turn_id for turn_id in outcomes if turn_id}) == 1


def test_writer_classifies_domain_verdicts_out_of_the_failure_stream(backend, caplog):
    """A replayed CAS race is not a refusal; real faults stay WARNING.

    2026-11-26: every ``record.put`` CAS conflict printed
    ``SQLite writer job failed`` beside genuine acquisition timeouts, so the
    actual stall was invisible in the log. The owner re-reads and replays a
    concurrency verdict; only a final request refusal belongs in the INFO
    stream, and a server fault stays WARNING.
    """
    import logging

    def conflict(_session):
        raise StorageError('database_conflict', 'Storage record version conflict')

    def rejection(_session):
        raise StorageError('storage_payload_too_large', 'Storage request is too large')

    def fault(_session):
        raise StorageError('database_internal', 'Storage operation failed')

    def lane_busy(_session):
        raise StorageError('turn_in_progress', 'This lane already has a live generation attempt.')

    with caplog.at_level(logging.DEBUG):
        with pytest.raises(StorageError) as verdict:
            _command(backend, 'verdict', conflict)
        with pytest.raises(StorageError) as busy:
            _command(backend, 'busy', lane_busy)
        with pytest.raises(StorageError) as refused:
            _command(backend, 'refused', rejection)
        with pytest.raises(StorageError) as failure:
            _command(backend, 'fault', fault)

    assert verdict.value.code == 'database_conflict'
    assert busy.value.code == 'turn_in_progress'
    assert refused.value.code == 'storage_payload_too_large'
    assert failure.value.code == 'database_internal'
    concurrency = [r for r in caplog.records if 'concurrency verdict' in r.getMessage()]
    rejections = [r for r in caplog.records if 'refused a domain request' in r.getMessage()]
    failed = [r for r in caplog.records if 'writer job failed' in r.getMessage()]
    assert [record.levelno for record in concurrency] == [logging.DEBUG, logging.DEBUG]
    assert any('code=turn_in_progress' in record.getMessage()
               for record in concurrency)
    assert [record.levelno for record in rejections] == [logging.INFO]
    assert [record.levelno for record in failed] == [logging.WARNING]
    assert any('code=storage_payload_too_large' in record.getMessage()
               for record in rejections)
    assert any('code=database_internal' in record.getMessage()
               for record in failed)
    assert not any('refused a domain verdict' in r.getMessage() for r in caplog.records)
    # The verdict is retrievable but adds no INFO/WARNING noise; the always-on
    # code channel is the client RPC histogram, not this log stream.
    assert not any('turn_in_progress' in r.getMessage()
                   for r in caplog.records
                   if r.levelno >= logging.INFO)


def test_record_put_conflict_is_a_verdict_not_a_lost_write(backend):
    """``record.put`` refuses a stale CAS and never clobbers the winner."""
    payload = {'namespace': 'lane-witness', 'key': 'k', 'value': {'n': 1}}
    assert _command(backend, 'put', lambda session: _record_put_owned(session, payload))['version'] == 1
    stale = {**payload, 'expected_version': 0, 'value': {'n': 2}}
    with pytest.raises(StorageError) as conflict:
        _command(backend, 'stale', lambda session: _record_put_owned(session, stale))
    assert conflict.value.code == 'database_conflict'
    stored = _command(backend, 'read', lambda session: session.fetch_one(
        'SELECT version,value_json FROM storage_records WHERE namespace=? AND record_key=?',
        ('lane-witness', 'k')))
    assert stored['version'] == 1
    assert _load(stored['value_json']) == {'n': 1}
    # The rebase loop the callers own converges at the witnessed version.
    rebased = _command(backend, 'rebase', lambda session: _record_put_owned(
        session, {**payload, 'expected_version': stored['version'], 'value': {'n': 2}}))
    assert rebased['version'] == 2
