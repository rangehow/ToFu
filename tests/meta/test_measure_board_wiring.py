"""The board-wiring measurement counts links and stale rows from one read-only SQLite file."""
import importlib.util
import json
from pathlib import Path
import sqlite3

import pytest

pytestmark = pytest.mark.unit


def _script():
    path = Path(__file__).resolve().parents[2] / 'scripts/measure_board_wiring.py'
    spec = importlib.util.spec_from_file_location('measure_board_wiring', path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def _db(path):
    con = sqlite3.connect(path)
    con.executescript('''
        create table storage_records (namespace text, record_key text, value_json text);
        create table storage_generation_attempts (
            attempt_id text, status text, turn_id text, conversation_id text,
            created_at integer, started_at integer, settled_at integer);
        create table storage_conversation_turns (
            conversation_id text, turn_id text, created_at integer, updated_at integer);
    ''')
    return con


def test_counts_links_live_attempts_and_stale_in_progress(tmp_path, capsys):
    now = 1_800_000_000
    db = tmp_path / 'evidence.db'
    con = _db(db)
    scope = {'owner': 1, 'projectPath': '/p', 'coordinatorId': 'c', 'bindingRevision': 1}
    live = {'id': 'a1', 'request': {'projectPath': '/p', 'coordinatorId': 'c',
                                    'recipientId': 'worker-1', 'boardTaskKeys': ['A' * 32]},
            'grant': {'owner': 1, 'bindingRevision': 1, 'revoked': False, 'createdAt': now - 60},
            'execution': {'attemptId': 't1', 'turnId': 'u1'}}
    history_only = {'id': 'a2', 'request': {'projectPath': '/p', 'coordinatorId': 'c',
                                            'recipientId': 'worker-2'},
                    'grant': {'owner': 1, 'bindingRevision': 1, 'revoked': False, 'createdAt': now - 60},
                    'execution': {'attemptId': 't2', 'turnId': 'u2'}}
    head = {'scope': scope, 'board': {'revision': 2, 'updatedAt': now * 1000, 'summary': 'Work', 'tasks': [
        {'title': 'Live', 'status': 'in_progress',
         'blocker': {'kind': 'active_dispatch', 'assignmentId': 'a1'}},
        {'title': 'Stale', 'status': 'in_progress',
         'blocker': {'kind': 'next_action', 'action': 'Dispatch it'}},
        {'title': 'Done', 'status': 'completed'},
        {'title': 'Waiting on dependency', 'status': 'in_progress',
         'blocker': {'kind': 'blocked_by_dependency', 'assignmentId': 'a2', 'revision': 1}},
        {'title': 'No claim', 'status': 'in_progress'},
        {'title': 'Limit', 'status': 'in_progress',
         'blocker': {'kind': 'needs_external_resource', 'resource': 'GPU', 'check': 'nvidia-smi',
                     'unavailable': True, 'limit': 'none now'}}]},
        'taskKeys': ['A' * 32, 'B' * 32, 'C' * 32, 'D' * 32, 'E' * 32, 'F' * 32]}
    history = {
        'B' * 32: {'key': 'B' * 32, 'scope': scope, 'changedAt': (now - 7 * 3600) * 1000},
        'C' * 32: {'key': 'C' * 32, 'scope': scope, 'changedAt': (now - 60) * 1000,
                   'lastAssignmentId': 'a2'},
    }
    rows = [
        ('project.dispatch.documents.v2', 'p:assignments:a1', json.dumps({'record': live, 'sequence': 1})),
        ('project.dispatch.documents.v2', 'p:assignments:a2', json.dumps({'record': history_only, 'sequence': 2})),
        ('project.dispatch.documents.v2', 'p:indexes:order:1',
         json.dumps({'id': 'a1', 'sequence': 1})),
        ('project.coordinator.progress.v1', 'head', json.dumps(head)),
        ('project.coordinator.progress.history.v1', 'B', json.dumps(history['B' * 32])),
        ('project.coordinator.progress.history.v1', 'C', json.dumps(history['C' * 32])),
    ]
    con.executemany('insert into storage_records values (?, ?, ?)', rows)
    con.executemany('insert into storage_generation_attempts values (?, ?, ?, ?, ?, ?, ?)', [
        ('t1', 'running', 'u1', 'worker-1', now * 1000 - 50, now * 1000 - 40, None),
        ('t2', 'completed', 'u2', 'worker-2', now * 1000 - 50, now * 1000 - 40, now * 1000 - 30),
    ])
    con.execute('insert into storage_conversation_turns values (?, ?, ?, ?)',
                ('worker-1', 'u1', now * 1000 - 50, now * 1000 - 10))
    con.commit()
    con.close()

    assert _script().main(['--db', str(db), '--json', '--now', str(now)]) == 0
    result = json.loads(capsys.readouterr().out)
    assert result['dispatch'] == {'namespace_rows': 3, 'assignment_documents': 2,
                                  'with_board_task_keys': 1, 'non_assignment_rows': 1,
                                  'attempt_status_readable': True}
    assert result['board'] == {'heads': 1, 'tasks': 6, 'completed': 1, 'in_progress': 5,
                               'pending': 0, 'cancelled': 0, 'rows_without_key': 0}
    assert result['completed_linked'] == {'total': 1, 'by_keys': 0, 'by_blocker': 0,
                                          'by_history': 1, 'any': 1}
    assert result['in_progress'] == {'total': 5, 'linked': 1, 'live': 1, 'has_event_time': 1,
                                     'unlinked_next_action': 1, 'unlinked_next_action_gt6h': 1,
                                     'unlinked_waiting': 1, 'unlinked_limit': 1,
                                     'unlinked_unverified': 1}
