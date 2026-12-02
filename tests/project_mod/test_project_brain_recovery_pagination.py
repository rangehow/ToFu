"""Startup recovery visits every bounded page without skipping owner scopes."""

import json
import sqlite3
from types import SimpleNamespace

import pytest

from lib.storage.protocol import StorageError
from tests.support.rust_sql_authority import rust_sql_authority


pytestmark = pytest.mark.unit


@pytest.fixture
def recovery_database(tmp_path):
    root = tmp_path / 'recovery-authority'
    with rust_sql_authority(root) as supervisor:
        connection = sqlite3.connect(root / 'data' / 'tofu.db', isolation_level=None)
        connection.row_factory = sqlite3.Row
        try:
            yield SimpleNamespace(db=connection, client=supervisor.client)
        finally:
            connection.close()


@pytest.fixture(autouse=True)
def _no_history_repair(monkeypatch):
    # These fakes specify active-work recovery only; the restart-cancel repair
    # walk has its own specification (test_project_brain_restart_interruption).
    monkeypatch.setattr(
        'lib.conversations.project_brain_startup.repair_restart_cancelled_work_items',
        lambda: 0)


def test_repair_walk_lists_cancelled_work_only_on_request(recovery_database):
    db, client = recovery_database.db, recovery_database.client
    db.execute(
        'INSERT INTO storage_project_brain_projects'
        '(owner_user_id, project_key, head_sequence, checkpoint_sequence, projection_json, updated_at_ms) '
        'VALUES (?, ?, 1, 0, ?, ?)',
        (1, '/history', json.dumps({'workItems': [
            {'id': 'c', 'taskId': 'c', 'status': 'cancelled'},
            {'id': 'i', 'taskId': 'i', 'status': 'interrupted'},
            {'id': 'd', 'taskId': 'd', 'status': 'completed'}]}), 50))
    assert client.maintenance('project_brain.recovery.snapshot', {}) == {
        'projects': [], 'capped': False}
    page = client.maintenance('project_brain.recovery.snapshot', {'include_cancelled': True})
    assert page['includesCancelled'] is True
    assert [item['taskId'] for item in page['projects'][0]['cancelledWorkItems']] == ['c']
    assert page['projects'][0]['workItems'] == []
    with pytest.raises(StorageError):
        client.maintenance('project_brain.recovery.snapshot', {'include_cancelled': 'yes'})


@pytest.mark.parametrize('count', [1000, 1001, 2001])
def test_pages_include_inactive_projects_and_continue_after_settlement(
        recovery_database, count):
    db, client = recovery_database.db, recovery_database.client
    db.execute('BEGIN')
    db.executemany(
        'INSERT INTO storage_project_brain_projects'
        '(owner_user_id, project_key, head_sequence, checkpoint_sequence, projection_json, updated_at_ms) '
        'VALUES (?, ?, 1, 0, ?, ?)',
        [(1 + i // 1000, f'/project-{i:04}', json.dumps({'workItems': [
            {'id': str(i), 'taskId': str(i), 'status': 'active'}]}), 50)
         for i in range(count)])
    db.execute('COMMIT')
    seen = []
    payload = {}
    while True:
        page = client.maintenance('project_brain.recovery.snapshot', payload)
        assert len(page['projects']) <= 1000
        if not seen:
            assert page['capped'] is (count > 1000)
        db.execute('BEGIN')
        for project in page['projects']:
            identity = (project['ownerUserId'], project['projectKey'])
            seen.append(identity)
            # Real settlement rewrites this row with a newer update time.
            db.execute(
                'UPDATE storage_project_brain_projects SET updated_at_ms=100, '
                'projection_json=? WHERE owner_user_id=? AND project_key=?',
                (json.dumps({'workItems': []}), *identity))
        db.execute('COMMIT')
        if not page['capped']:
            break
        payload = {'cursor': page['nextCursor']}
    assert len(seen) == len(set(seen)) == count


def test_recovery_deduplicates_acknowledged_work_without_aliasing_owners(monkeypatch):
    from lib.conversations import project_brain_startup as startup
    from lib.tasks_pkg import workspace_delivery as delivery

    queries, finishes, intents = [], [], []
    scopes = [(7, '/project-a'), (7, '/project-a'),
              (8, '/project-a'), (7, '/project-b')]

    class Client:
        def maintenance(self, operation, payload, **kwargs):
            return {'capped': False, 'projects': [
                {'ownerUserId': owner, 'projectKey': project, 'workItems': [
                    {'id': 'work', 'taskId': 'task', 'status': 'active'}]}
                for owner, project in scopes]}

        def query(self, operation, payload, **kwargs):
            if operation == "record.list":
                return []
            queries.append(payload)
            return {'status': 'done', 'finishReason': 'stop'}

        def command(self, operation, payload, command_id):
            finishes.append((payload['owner_user_id'], payload['project_key'],
                             payload['work_id']))

    monkeypatch.setattr(startup, 'get_storage_client', lambda **kw: Client())
    monkeypatch.setattr(delivery, 'record_task_workspace_intents',
                        lambda task, root, **_: intents.append((task['_userId'], root)))

    assert startup.recover_active_work_items() == 3
    assert len(queries) == 3
    assert finishes == [(7, '/project-a', 'work'), (8, '/project-a', 'work'),
                        (7, '/project-b', 'work')]
    assert intents == [(7, '/project-a'), (8, '/project-a'), (7, '/project-b')]


def test_a_recovery_page_reads_its_tasks_in_one_exchange_and_each_checkout_once(monkeypatch):
    """2026-11-17: 32 paused items over 4 projects cost 10 s of boot, one replay read and
    one checkout identity (an ancestor walk and two Git children) per item."""
    from lib.conversations import project_brain_startup as startup
    from lib.tasks_pkg import workspace_delivery as delivery

    exchanges, resolved = [], []
    projects = [f'/project-{index}' for index in range(3)]

    class Client:
        def maintenance(self, operation, payload, **kwargs):
            return {'capped': False, 'projects': [
                {'ownerUserId': 7, 'projectKey': project, 'workItems': [
                    {'id': f'work-{project}-{index}', 'taskId': f'task-{project}-{index}',
                     'status': 'active'} for index in range(4)]}
                for project in projects]}

        def query(self, operation, payload, **kwargs):
            assert operation == 'record.list', 'task results are read through query_many'
            return []

        def query_many(self, requests, deadline=None):
            exchanges.append([payload['key'] for _operation, payload in requests])
            return [{'status': 'interrupted', 'config': {}} for _request in requests]

        def command(self, operation, payload, command_id):
            raise AssertionError('restart-paused work stays active')

    def checkout(path, **_kwargs):
        resolved.append(path)
        return None

    monkeypatch.setattr(startup, 'get_storage_client', lambda **kw: Client())
    monkeypatch.setattr(delivery, '_checkout', checkout)
    monkeypatch.setattr(delivery, '_read_only', lambda path, task: False)

    assert startup.recover_active_work_items() == 0
    assert exchanges == [[f'task-{project}-{index}' for project in projects for index in range(4)]]
    assert sorted(resolved) == sorted(set(resolved)) and len(resolved) == len(projects)


def test_empty_active_page_still_has_continuation(recovery_database):
    db, client = recovery_database.db, recovery_database.client
    db.execute('BEGIN')
    db.executemany(
        'INSERT INTO storage_project_brain_projects'
        '(owner_user_id, project_key, head_sequence, checkpoint_sequence, projection_json, updated_at_ms) '
        'VALUES (1, ?, 1, 0, ?, 50)',
        [(f'/project-{i:04}', json.dumps({'workItems': []})) for i in range(1001)])
    db.execute('COMMIT')
    first = client.maintenance('project_brain.recovery.snapshot', {})
    assert first['projects'] == []
    assert first['capped'] is True
    last = client.maintenance('project_brain.recovery.snapshot', {'cursor': first['nextCursor']})
    assert last == {'projects': [], 'capped': False}


@pytest.mark.parametrize('cursor', [
    [], {}, {'ownerUserId': True, 'projectKey': '/project'},
    {'ownerUserId': 0, 'projectKey': '/project'},
    {'ownerUserId': 1, 'projectKey': ''},
    # Update-order continuations are retired; they cannot be reinterpreted.
    {'updatedAt': 50, 'ownerUserId': 1, 'projectKey': '/project'}])
def test_invalid_cursor_fails_closed(recovery_database, cursor):
    with pytest.raises(StorageError):
        recovery_database.client.maintenance('project_brain.recovery.snapshot', {'cursor': cursor})


def test_startup_continues_empty_pages_and_preserves_task_owner(monkeypatch):
    from lib.conversations import project_brain_startup as startup

    cursor = {'ownerUserId': 7, 'projectKey': '/earlier'}
    requests, commands = [], []

    class Client:
        def maintenance(self, operation, payload, **kwargs):
            assert operation == 'project_brain.recovery.snapshot'
            requests.append(payload)
            if len(requests) == 1:
                return {'projects': [], 'capped': True, 'nextCursor': cursor}
            return {'projects': [{'ownerUserId': 7, 'projectKey': '/later',
                                 'workItems': [{'id': 'work', 'taskId': 'task', 'status': 'active'}]}],
                    'capped': False}

        def query(self, operation, payload, **kwargs):
            if operation == "record.list":
                return []
            assert payload['user_id'] == 7
            return {'status': 'done', 'finishReason': 'stop'}

        def command(self, operation, payload, command_id):
            commands.append(payload)

    monkeypatch.setattr(startup, 'get_storage_client', lambda **kwargs: Client())
    assert startup.recover_active_work_items() == 1
    assert requests == [{}, {'cursor': cursor}]
    assert commands[0]['status'] == 'completed'
    assert commands[0]['owner_user_id'] == 7
    assert commands[0]['project_key'] == '/later'


@pytest.mark.parametrize('repeat', [False, True])
def test_startup_rejects_missing_or_repeated_continuation(monkeypatch, repeat):
    from lib.conversations import project_brain_startup as startup

    class Client:
        def maintenance(self, *args, **kwargs):
            result = {'projects': [], 'capped': True}
            if repeat:
                result['nextCursor'] = {'ownerUserId': 7, 'projectKey': '/same'}
            return result

    monkeypatch.setattr(startup, 'get_storage_client', lambda **kwargs: Client())
    with pytest.raises(RuntimeError, match='advancing cursor'):
        startup.recover_active_work_items()



def test_startup_ignores_terminal_history_from_older_native_snapshot(monkeypatch):
    from lib.conversations import project_brain_startup as startup

    queries, commands = [], []

    class Client:
        def maintenance(self, *args, **kwargs):
            history = [{'id': str(i), 'taskId': str(i), 'status': 'completed'}
                       for i in range(7088)]
            return {'projects': [{'ownerUserId': 7, 'projectKey': '/project',
                                  'workItems': history + [
                                      {'id': 'live', 'taskId': 'task', 'status': 'active'}]}],
                    'capped': False}

        def query(self, operation, payload, **kwargs):
            if operation == "record.list":
                return []
            queries.append(payload)
            return {'status': 'done'}

        def command(self, operation, payload, command_id):
            commands.append(payload)

    monkeypatch.setattr(startup, 'get_storage_client', lambda **kwargs: Client())
    assert startup.recover_active_work_items() == 1
    assert len(queries) == len(commands) == 1
    assert queries[0]['key'] == 'task'
    assert commands[0]['work_id'] == 'live'


@pytest.mark.parametrize('failure', ['receipt', 'exception'])
def test_startup_preserves_active_work_until_intent_acknowledged(monkeypatch, failure):
    from lib.conversations import project_brain_startup as startup
    from lib.tasks_pkg import workspace_delivery as delivery

    active = {'pending': 'task-pending', 'healthy': 'task-healthy'}
    finishes, attempts = [], []
    unavailable = True

    class Client:
        def maintenance(self, operation, payload, **kwargs):
            return {'projects': [{'ownerUserId': 7, 'projectKey': '/project',
                                  'workItems': [{'id': work, 'taskId': task, 'status': 'active'}
                                                for work, task in active.items()]}],
                    'capped': False}

        def query(self, operation, payload, **kwargs):
            if operation == "record.list":
                return []
            assert payload['user_id'] == 7
            return {'status': 'done', 'finishReason': 'stop'}

        def command(self, operation, payload, command_id):
            assert operation == 'project_brain.work.finish'
            finishes.append(payload)
            del active[payload['work_id']]

    def settle(task, root, **_):
        attempts.append(task['id'])
        assert task['_userId'] == 7
        assert root == '/project'
        if task['id'] == 'task-pending' and unavailable:
            if failure == 'exception':
                raise RuntimeError('intent store unavailable')
            return {'errors': [{'detail': 'intent store unavailable'}]}
        return {'repositories': [{'status': 'intent_recorded'}]}

    monkeypatch.setattr(startup, 'get_storage_client', lambda **kwargs: Client())
    monkeypatch.setattr(delivery, 'record_task_workspace_intents', settle)
    assert startup.recover_active_work_items() == 1
    assert active == {'pending': 'task-pending'}
    assert [item['work_id'] for item in finishes] == ['healthy']
    unavailable = False
    assert startup.recover_active_work_items() == 1
    assert active == {}
    assert attempts == ['task-pending', 'task-healthy', 'task-pending']
    assert finishes[-1]['status'] == 'completed'
    assert startup.recover_active_work_items() == 0


@pytest.mark.parametrize('stored,expected', [

    ({'status': 'done', 'metadata': {'finishReason': 'stop'}}, 'completed'),
    ({'status': 'done', 'metadata': {'finishReason': 'length'}}, 'failed'),
    ({'status': 'done', 'metadata': {'finishReason': 'stop', 'streamState': 'premature_close'}}, 'failed'),
    ({'status': 'done', 'metadata': {'finishReason': 'stop', 'streamState': 'unknown'}}, 'failed'),
    ({'status': 'done'}, 'failed'),
    ({'status': 'done', 'finishReason': 'length'}, 'failed'),
    ({'status': 'done', 'finishReason': 'premature_close'}, 'failed'),
    ({'status': 'done', 'finishReason': 'stop', 'streamState': 'premature_close'}, 'failed'),
    ({'status': 'done', 'finishReason': 'stop', 'streamState': 'unknown'}, 'failed'),
    ({'status': 'failed', 'finishReason': 'stop'}, 'failed'),
    ({'status': 'done', 'finishReason': 'stop'}, 'completed'),
    ({'status': 'done', 'finishReason': 'stop', 'aborted': True}, 'cancelled'),
])
def test_startup_does_not_synthesize_publication_authority(monkeypatch, stored, expected):
    from lib.conversations import project_brain_startup as startup
    from lib.tasks_pkg import workspace_delivery as delivery

    outcomes, finishes = [], []

    class Client:
        def maintenance(self, *args, **kwargs):
            return {'projects': [{'ownerUserId': 7, 'projectKey': '/project',
                                  'workItems': [{'id': 'work', 'taskId': 'task', 'status': 'active'}]}],
                    'capped': False}

        def query(self, operation, payload, **kwargs):
            if operation == "record.list":
                return []
            assert payload['include_metadata'] is True
            assert payload['include_terminal_payload'] is False
            return dict(stored, config={'readOnlyPaths': ['/readonly']})

        def command(self, operation, payload, command_id):
            finishes.append(payload)

    def settle(task, root, **_):
        assert task['config']['readOnlyPaths'] == ['/readonly']
        evidence = dict(stored.get('metadata') or {}, **stored)
        assert task.get('finishReason') == evidence.get('finishReason')
        assert task.get('streamState') == evidence.get('streamState')
        outcomes.append(delivery.task_outcome(task))
        return {'repositories': [{'status': 'intent_recorded'}]}

    monkeypatch.setattr(startup, 'get_storage_client', lambda **kwargs: Client())
    monkeypatch.setattr(delivery, 'record_task_workspace_intents', settle)
    assert startup.recover_active_work_items() == 1
    assert outcomes == [expected]
    assert finishes[0]['status'] == expected


def test_active_project_list_preserves_all_projects_beyond_the_old_limit(recovery_database):
    db, client = recovery_database.db, recovery_database.client
    rows = [(1, f'/demand-{n:04}', 1, 0, json.dumps({'projectKey': f'/demand-{n:04}', 'workItems': [{'id': 'work', 'taskId': 'task', 'status': 'active'}]}), n) for n in range(1001)]
    db.execute('BEGIN')
    db.executemany(
        'INSERT INTO storage_project_brain_projects'
        '(owner_user_id, project_key, head_sequence, checkpoint_sequence, projection_json, updated_at_ms) '
        'VALUES (?,?,?,?,?,?)',
        rows,
    )
    db.execute('COMMIT')
    result = client.query('project_brain.active.list', {'owner_user_id': 1})
    assert len(result['projects']) == 1001
    assert result['projects'][-1]['projectKey'] == '/demand-0000'
    assert client.query('project_brain.active.list', {'owner_user_id': 2}) == {'projects': []}
