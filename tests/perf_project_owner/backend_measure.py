"""Synthetic coordinator read workload through Quart and a disposable SQL Sidecar.

Run from the repository root:
    PYTHONPATH="$PWD" .venv/bin/python3 -m pytest -q -s -p no:cacheprovider tests/perf_project_owner/backend_measure.py

The JSON line is the result, not a performance assertion. This is deliberately
not browser, TCP HTTP, model, native-engine, or production-latency evidence.
"""
from __future__ import annotations

from collections import Counter
from contextlib import contextmanager
import hashlib
import json
import math
import os
import platform
from pathlib import Path
import sqlite3
import subprocess
import sys
import time
from urllib.parse import urlencode

import pytest

pytestmark = [pytest.mark.api, pytest.mark.auth_mode('open')]
SAMPLES = 20
ROOT = Path(__file__).resolve().parents[2]
BASE = '/api/v4/project/coordination'


def require(condition, detail='fixture consistency or isolation check failed'):
    # Safety and measurement validity must also hold under Python -O.
    if not condition:
        raise RuntimeError(str(detail))


@pytest.fixture
def authority(tmp_path, monkeypatch):
    """A fresh SQL authority whose only possible database lives in this tmp root."""
    from lib.storage import StorageRuntime, StorageSupervisor, storage_status
    from lib.storage.service import install_runtime_for_test
    # Do not let an inherited production cache/shadow/native image path become
    # an output of this disposable child. The repository pytest setup separately
    # scrubs lifecycle identity and protects production API ports.
    for name in tuple(os.environ):
        if (name.startswith('TOFU_STORAGE_LOGICAL_') or name in
                {'TOFU_TURN_SEARCH_PROJECTION_DIR', 'TOFU_STORAGE_NATIVE_CHECKPOINT'}):
            monkeypatch.delenv(name, raising=False)
    root = tmp_path / 'authority'
    root.mkdir()
    runtime = StorageRuntime(StorageSupervisor(
        project_root=root, backend='sqlite', connection_file='',
        sqlite_fastpath_mode='off', startup_timeout=60), auto_restart=False)
    install_runtime_for_test(runtime)
    try:
        runtime.start()
        status = storage_status()
        require(status['ready'] and status['backend'] == 'sqlite' and status['pid'], status)
        db = root / 'data' / 'tofu.db'
        require(db.is_file(), f'authority database is not in the isolated root: {db}')
        yield runtime, root, db
    finally:
        install_runtime_for_test(None)


@pytest.fixture
def flask_app(authority):
    # The isolated authority is installed before importing the real application.
    import server
    server.app.config.update(TESTING=True)
    return server.app


def canonical(value):
    return json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=False).encode('utf-8')


def digest(value):
    return hashlib.sha256(canonical(value)).hexdigest()


def file_sha(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def percentile(samples, percent):
    # Nearest rank: sorted(x)[ceil(p*n)-1], no interpolation.
    return sorted(samples)[math.ceil(percent * len(samples)) - 1]


@contextmanager
def observe_storage(client):
    """Observe attempted calls, without replacing their transport/authority.

    A batch has one _pipeline invocation and N semantic operations; a fallback
    or retry also appears as an _attempt. The pipeline may use more than one
    socket, so we do not claim pipeline calls equal physical round trips.
    """
    counts = Counter()
    attempt = client._attempt
    pipeline = client._pipeline

    def observed_attempt(kind, operation, payload, **kwargs):
        counts[f'{kind}:{operation}'] += 1
        counts['transport_attempts'] += 1
        return attempt(kind, operation, payload, **kwargs)

    def observed_pipeline(requests, **kwargs):
        counts['pipeline_invocations'] += 1
        for operation, _ in requests:
            counts[f'pipeline_query:{operation}'] += 1
        return pipeline(requests, **kwargs)

    client._attempt = observed_attempt
    client._pipeline = observed_pipeline
    try:
        yield counts
    finally:
        client._attempt = attempt
        client._pipeline = pipeline


def request(client, endpoint, params, storage):
    target = endpoint + '?' + urlencode(params)
    with observe_storage(storage) as calls:
        start = time.perf_counter_ns()
        response = client.get(endpoint, query_string=params)
        elapsed_ms = (time.perf_counter_ns() - start) / 1_000_000
    body = response.data
    decoded = response.get_json()
    require(response.status_code == 200, (target, response.status_code, decoded))
    return {'elapsed_ms': round(elapsed_ms, 6), 'status': response.status_code,
            'request_target_bytes': len(target.encode('ascii')),
            'request_body_bytes': 0, 'response_body_bytes': len(body),
            'storage_attempts': dict(sorted(calls.items())), 'payload_sha256': digest(decoded)}, decoded


def samples(client, storage, endpoint, path, expected):
    # Warm imports, schema validators, connection/session pool and route once.
    warm, value = request(client, endpoint, {'path': path}, storage)
    require(expected(value), (endpoint, value))
    rows = []
    for _ in range(SAMPLES):
        row, value = request(client, endpoint, {'path': path}, storage)
        require(expected(value), (endpoint, value))
        rows.append(row)
    # Request metadata can vary; the normalized (compat-v1-shaped) semantic
    # response, not raw v4 envelope request ids, must remain byte-equivalent.
    require(len({row['payload_sha256'] for row in rows}) == 1, 'response changed during measurement')
    values = [row['elapsed_ms'] for row in rows]
    return {'n': len(rows), 'p50_ms': percentile(values, .50),
            'p95_ms': percentile(values, .95), 'warmup_ms': warm['elapsed_ms'],
            'samples': rows}


def task(i):
    return {'title': f'Synthetic task {i:03d}', 'status': 'in_progress'}


def board_query(client, path):
    result = client.get(BASE + '/progress', query_string={'path': path})
    require(result.status_code == 200, result.get_json())
    return result.get_json()


def history_query(client, path):
    result = client.get(BASE + '/progress/history', query_string={'path': path})
    require(result.status_code == 200, result.get_json())
    return result.get_json()


def test_real_coordinator_and_project_event_measurement(flask_client, authority, monkeypatch, tmp_path):
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.conversations.coordinator_task_history import NAMESPACE, scope_prefix
    from lib.conversations.project_brain import deterministic_work_id
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from lib.storage import get_storage_client, storage_status
    from lib.storage.errors import StorageError
    import lib.conversations.coordinator_task_history as history_module
    import routes.api_v1.project_brain as route_module

    runtime, root, db = authority
    path = str(tmp_path / 'synthetic-project')
    binding = ProjectCoordinationRepository(1).create(path, folder_id='synthetic',
                                                       expected_revision=0, command_id='create')
    require(binding['availability'] == 'available', binding)
    scope = {'owner': 1, 'projectPath': path, 'coordinatorId': binding['conversationId'],
             'bindingRevision': binding['revision']}
    progress = CoordinatorTaskProgress(1, path)
    storage = get_storage_client()
    stages = {}
    expected_titles = []
    for label, count in [('zero', 0), ('one', 1), ('several', 8), ('growing', 32)]:
        if count:
            expected_titles = [task(i)['title'] for i in range(count)]
            result = progress.publish(scope, {'summary': f'Stage {label}',
                                              'tasks': [task(i) for i in range(count)]})
            require(result['changed'] and len(result['board']['tasks']) == count, result)
        def expected_progress(value):
            board = value['board']
            return ((board is None and count == 0) or
                    (board is not None and [row['title'] for row in board['tasks']] == expected_titles))
        stages[label] = {
            'task_count': count,
            'binding': samples(flask_client, storage, BASE, path,
                               lambda v: v['conversationId'] == binding['conversationId']),
            'progress': samples(flask_client, storage, BASE + '/progress', path, expected_progress),
            'reports': samples(flask_client, storage, BASE + '/reports', path,
                               lambda v: v['conversationId'] == binding['conversationId']),
            'history': samples(flask_client, storage, BASE + '/progress/history', path,
                               lambda v: len(v['tasks']) == count and v['nextCursor'] is None),
        }

    # Model a committed head whose post-commit history indexing was interrupted.
    # Only that indexing call is fault-injected; CAS, SQL, HTTP and reads are real.
    before = board_query(flask_client, path)
    old_board = before['board']
    key = before['taskKeys'][0]
    record_key = scope_prefix(scope) + key
    record_before = storage.query('record.get', {'namespace': NAMESPACE, 'key': record_key})
    old_index_revision = record_before['value']['changedRevision']
    original_index = history_module.index_committed_history
    injected = []

    def fail_new_head(head, *, client):
        if head and head['board']['summary'] == 'Committed, index delayed':
            injected.append(head['board']['revision'])
            raise StorageError('database_unavailable', 'synthetic post-commit index interruption')
        return original_index(head, client=client)

    changed_tasks = [task(i) for i in range(32)]
    changed_tasks[0]['progress'] = 'New evidence after the old board snapshot.'
    with monkeypatch.context() as patcher:
        patcher.setattr(history_module, 'index_committed_history', fail_new_head)
        committed = progress.publish(scope, {'summary': 'Committed, index delayed', 'tasks': changed_tasks})
    require(committed['changed'] and injected == [old_board['revision'] + 1])
    delayed_index = storage.query('record.get', {'namespace': NAMESPACE, 'key': record_key})
    require(delayed_index['value']['changedRevision'] == old_index_revision)
    latest = board_query(flask_client, path)
    require(latest['board']['revision'] == old_board['revision'] + 1)
    require(old_board['tasks'][0].get('progress') is None)
    require(latest['board']['tasks'][0]['progress'] == changed_tasks[0]['progress'])
    projected_history = history_query(flask_client, path)
    require(next(t for t in projected_history['tasks'] if t['key'] == key)['progress'] == changed_tasks[0]['progress'])

    # An owner with the same project string cannot read the first owner's board.
    with monkeypatch.context() as patcher:
        patcher.setattr(route_module, '_owner', lambda: 2)
        foreign = board_query(flask_client, path)
    require(foreign['board'] is None and foreign['conversationId'] == '', foreign)

    # Separate Project Brain event authority: direct semantic operations seed
    # synthetic signal records (no tasks are launched). One real checkpoint is
    # reached at the source-defined threshold, without changing product limits.
    brain_scope = {'owner_user_id': 1, 'project_key': path}
    work_id = deterministic_work_id('synthetic-task')
    start_payload = {**brain_scope, 'timestamp': 1, 'work_item': {
        'id': work_id, 'taskId': 'synthetic-task', 'conversationId': binding['conversationId'],
        'title': 'Synthetic signal work', 'trigger': 'file_write', 'status': 'active',
        'changedPaths': [], 'artifacts': [], 'resultSummary': '', 'startedAt': 1,
        'finishedAt': None, '_titlePriority': 100, '_titleRefined': False}}
    first = storage.command('project_brain.work.start', start_payload, 'synthetic-start')
    require(storage.command('project_brain.work.start', start_payload, 'synthetic-start') == first)
    old_brain = storage.query('project_brain.get', brain_scope)
    require(old_brain['headSequence'] == 1)
    from lib.storage_authority_sql.operations_pkg._project_brain import EVENT_CHECKPOINT_THRESHOLD
    for i in range(1, EVENT_CHECKPOINT_THRESHOLD):
        storage.command('project_brain.work.change', {**brain_scope, 'work_id': work_id,
            'changed_paths': [f'synthetic/{i % 2}'], 'artifacts': [], 'timestamp': i + 1}, f'change-{i}')
    checkpoint = storage.query('project_brain.get', brain_scope)
    require(checkpoint['checkpointSequence'] == EVENT_CHECKPOINT_THRESHOLD + 1)
    require(old_brain['headSequence'] == 1 and old_brain['workItems'][0]['changedPaths'] == [])
    for i in range(3):
        storage.command('project_brain.work.change', {**brain_scope, 'work_id': work_id,
            'changed_paths': [f'after-checkpoint/{i}'], 'artifacts': [], 'timestamp': 2000 + i}, f'after-{i}')
    before_restart_brain = storage.query('project_brain.get', brain_scope)
    before_pid = storage_status()['pid']
    runtime.stop()
    runtime.start()
    after_pid = storage_status()['pid']
    require(after_pid and before_pid != after_pid, 'sidecar restart did not create a new process')
    storage = get_storage_client()
    after_restart = board_query(flask_client, path)
    after_history = history_query(flask_client, path)
    require(after_restart['board'] == latest['board'])
    require(next(t for t in after_history['tasks'] if t['key'] == key)['progress'] == changed_tasks[0]['progress'])
    require(storage.query('project_brain.get', brain_scope) == before_restart_brain)
    rebuilt = storage.maintenance('project_brain.rebuild', brain_scope)
    require(rebuilt['projection'] == before_restart_brain and rebuilt['replayedEvents'] == 3)
    # A later real board CAS must first repair the previous committed delta.
    repaired = progress.publish(scope, {'summary': 'Index repaired on next board', 'tasks': changed_tasks})
    require(repaired['changed'])
    indexed = storage.query('record.get', {'namespace': NAMESPACE, 'key': record_key})
    require(indexed['value']['changedRevision'] == latest['board']['revision'])
    require(indexed['value']['progress'] == changed_tasks[0]['progress'])
    final_board = board_query(flask_client, path)
    final_history = history_query(flask_client, path)
    require(len(final_board['board']['tasks']) == len(final_history['tasks']) == 32)
    require(all(t['onBoard'] for t in final_history['tasks']))
    require(final_board['board']['revision'] == latest['board']['revision'] + 1)
    # Stop before SQLite inspection: no production/live database is touched.
    runtime.stop()
    with sqlite3.connect(f'{db.as_uri()}?mode=ro', uri=True) as connection:
        integrity = connection.execute('PRAGMA integrity_check').fetchone()[0]
        page_size = connection.execute('PRAGMA page_size').fetchone()[0]
        page_count = connection.execute('PRAGMA page_count').fetchone()[0]
        rows = connection.execute('SELECT COUNT(*), MIN(project_sequence), MAX(project_sequence) '
                                  'FROM storage_events WHERE owner_user_id=? AND project_key=? '
                                  'AND project_sequence>0', (1, path)).fetchone()
    require(integrity == 'ok', integrity)
    database_files = {suffix or 'main': (db.parent / (db.name + suffix)).stat().st_size
                      for suffix in ('', '-wal', '-shm') if (db.parent / (db.name + suffix)).exists()}
    report = {
        'source_commit': subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=ROOT, text=True).strip(),
        'source_tree': subprocess.check_output(['git', 'rev-parse', 'HEAD^{tree}'], cwd=ROOT, text=True).strip(),
        'source_hashes_sha256': {str(p.relative_to(ROOT)): file_sha(p) for p in [
            Path(__file__), ROOT / 'routes/api_v1/project_brain.py',
            ROOT / 'lib/conversations/coordinator_progress.py',
            ROOT / 'lib/conversations/coordinator_task_history.py',
            ROOT / 'lib/storage_authority_sql/operations_pkg/_project_brain.py']},
        'environment': {'python': sys.version, 'platform': platform.platform(), 'sqlite': sqlite3.sqlite_version,
                        'backend': 'supervised SQLite storage.v1', 'database': 'isolated pytest tmp_path',
                        'http': 'in-process Quart test client (no TCP HTTP)',
                        'storage_transport': 'authenticated loopback Sidecar',
                        'measurement': 'perf_counter_ns around synchronous Quart test-client GET; includes its event loop setup; '
                                       'excludes JSON inspection, bootstrap, seeding and warmup',
                        'percentile': 'nearest rank sorted(samples)[ceil(p*n)-1]',
                        'request_bytes': 'ASCII request target only plus empty body; not headers or wire bytes',
                        'response_bytes': 'actual uncompressed response body, excludes HTTP headers',
                        'counts': 'process-wide observed storage client transport attempts and pipeline invocations; '
                                  'may include concurrent health checks; not SQL statements',
                        'samples_per_endpoint': SAMPLES, 'warmups_per_endpoint': 1,
                        'scenario': 'serial independent GETs, NOT browser parallel navigation'},
        'stages': stages,
        'recovery': {'old_board_revision': old_board['revision'], 'committed_revision': latest['board']['revision'],
                     'final_revision': final_board['board']['revision'], 'owner_2_board': None,
                     'fault': 'one injected post-CAS history index failure; ordinary head and authority untouched',
                     'stale_index_revision': old_index_revision, 'overlay_visible_before_restart': True,
                     'overlay_visible_after_clean_sidecar_restart': True, 'indexed_on_next_board_write': True,
                     'sidecar_pid_changed': before_pid != after_pid, 'sqlite_integrity_check': integrity,
                     'sqlite_page_size': page_size, 'sqlite_page_count': page_count,
                     'database_file_bytes_after_shutdown': database_files},
        'project_brain_separate_from_progress': {
            'initial_head': old_brain['headSequence'], 'checkpoint_threshold': EVENT_CHECKPOINT_THRESHOLD,
            'checkpoint_sequence': checkpoint['checkpointSequence'], 'final_head': before_restart_brain['headSequence'],
            'replayed_events_after_checkpoint': rebuilt['replayedEvents'],
            'retained_event_rows': rows[0], 'first_retained_sequence': rows[1], 'last_retained_sequence': rows[2],
            'idempotent_start_replay': True, 'rebuild_equals_live_projection': True,
            'signal_source': 'synthetic direct semantic work.start/work.change commands, no real task execution'},
        'limits': ['one host and one run; not a before/after comparison', 'no browser rendering or frontend concurrency',
                   'no external network, real provider, real Worker, or production data',
                   'clean Sidecar restart, not process crash, power-loss, or full application restart',
                   'history has at most 32 tasks; cursor pagination beyond 64 not measured'],
    }
    print('BACKEND_MEASUREMENT_JSON=' + json.dumps(report, sort_keys=True, separators=(',', ':')))
