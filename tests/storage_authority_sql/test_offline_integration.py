"""The persisted evidence read returns exactly the live ``integration.status`` rows.

``offline_integration`` exists so a process with no Sidecar attachment can prove
a stale-residue receipt from the durable authority. It must not become a second
projection: the read-only connection runs the live operation's SQL and document
functions, and it fails closed when no authority can be proven.
"""
from __future__ import annotations

import json
import sqlite3

import pytest

from lib.project_mod.offline_integration import readonly_status
from lib.storage_authority_sql.operation_domains.integration import _status, status_documents

pytestmark = pytest.mark.unit

SCHEMA = """
CREATE TABLE integration_workspaces (
    id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, project_root TEXT NOT NULL,
    task_id TEXT NOT NULL, title TEXT NOT NULL DEFAULT '', workspace_path TEXT NOT NULL,
    managed INTEGER NOT NULL DEFAULT 0, state TEXT NOT NULL DEFAULT 'running',
    base_sha TEXT NOT NULL DEFAULT '', checkpoint_sha TEXT NOT NULL DEFAULT '',
    candidate_sha TEXT NOT NULL DEFAULT '', error TEXT NOT NULL DEFAULT '',
    created_at REAL NOT NULL, updated_at REAL NOT NULL,
    UNIQUE(user_id, project_root, task_id));
CREATE TABLE integration_workspace_meta (
    user_id INTEGER NOT NULL, project_root TEXT NOT NULL, task_id TEXT NOT NULL,
    origin_json TEXT NOT NULL DEFAULT '{}', updated_at REAL NOT NULL,
    PRIMARY KEY (user_id, project_root, task_id));
CREATE TABLE integration_events (
    id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, project_root TEXT NOT NULL,
    task_id TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL, message TEXT NOT NULL DEFAULT '',
    detail TEXT NOT NULL DEFAULT '', created_at REAL NOT NULL);
"""


def populate(connection):
    connection.executescript(SCHEMA)
    connection.execute(
        'INSERT INTO integration_workspaces VALUES '
        '(1,1,?,?,?,?,1,?,?,?,?,?,1.0,2.0)',
        ('/project/a', 'task-a', 'A', '/work/a', 'discarded', 'a' * 40, 'b' * 40, '', ''))
    connection.execute(
        'INSERT INTO integration_workspaces VALUES '
        '(2,1,?,?,?,?,0,?,?,?,?,?,1.0,1.0)',
        ('/project/a', 'task-b', 'B', '/work/b', 'running', '', '', '', ''))
    connection.execute(
        'INSERT INTO integration_workspaces VALUES '
        '(3,1,?,?,?,?,0,?,?,?,?,?,1.0,1.0)',
        ('/project/other', 'task-c', 'C', '/work/c', 'running', '', '', '', ''))
    connection.execute('INSERT INTO integration_workspace_meta VALUES (1,?,?,?,1.0)',
                       ('/project/a', 'task-a',
                        json.dumps({'sourceHead': 'a' * 40,
                                    'delivery': {'state': 'blocked',
                                                 'taskOutcome': 'cancelled'}})))
    connection.execute(
        'INSERT INTO integration_events VALUES (1,1,?,?,?,?,?,1.0)',
        ('/project/a', 'task-a', 'checkpointed', 'saved', ''))
    connection.commit()


class _Session:
    """The operation's session port over one read-only SQLite connection."""

    def __init__(self, connection):
        self.connection = connection

    def fetch_all(self, sql, params=()):
        return [dict(row) for row in self.connection.execute(sql, params)]


def test_persisted_read_returns_the_live_operation_documents(tmp_path):
    data_dir = tmp_path / 'data'
    data_dir.mkdir()
    writer = sqlite3.connect(data_dir / 'tofu.db')
    writer.row_factory = sqlite3.Row
    populate(writer)

    persisted = readonly_status('/project/a', user_id=1, data_dir=data_dir)
    live = _status(_Session(writer), {'user_id': 1, 'project_root': '/project/a'})
    writer.close()

    assert persisted == live
    assert [row['task_id'] for row in persisted['rows']] == ['task-a', 'task-b']
    assert persisted['rows'][0]['origin']['delivery']['taskOutcome'] == 'cancelled'
    assert [event['kind'] for event in persisted['events']] == ['checkpointed']


def test_status_documents_projects_an_existing_rows_fields():
    connection = sqlite3.connect(':memory:')
    connection.row_factory = sqlite3.Row
    populate(connection)

    documents = status_documents(connection, user_id=1, project_root='/project/a')
    connection.close()

    assert [row['task_id'] for row in documents['rows']] == ['task-a', 'task-b']
    assert documents['rows'][0]['base_sha'] == 'a' * 40
    assert documents['rows'][0]['checkpoint_sha'] == 'b' * 40
    assert documents['rows'][0]['origin']['sourceHead'] == 'a' * 40


def test_persisted_read_fails_closed_without_a_provable_authority(tmp_path):
    empty = tmp_path / 'data'
    empty.mkdir()

    with pytest.raises(FileNotFoundError):
        readonly_status('/project/a', user_id=1, data_dir=empty)
    assert sorted(path.name for path in empty.iterdir()) == []


def test_persisted_read_delegates_to_rust_cli_when_present_with_exact_parity(tmp_path, monkeypatch):
    import lib.storage.supervisor as supervisor_mod

    data_dir = tmp_path / 'data'
    data_dir.mkdir()
    writer = sqlite3.connect(data_dir / 'tofu.db')
    writer.row_factory = sqlite3.Row
    populate(writer)
    live = _status(_Session(writer), {'user_id': 1, 'project_root': '/project/a'})
    writer.close()

    # Python fallback path when Rust binary is absent.
    monkeypatch.setattr(supervisor_mod, '_resolve_sql_authority_binary', lambda: None)
    python_result = readonly_status('/project/a', user_id=1, data_dir=data_dir)
    assert python_result == live

    # Rust binary path when present (via checkout build or PATH).
    monkeypatch.undo()
    rust_binary = supervisor_mod._resolve_sql_authority_binary()
    if rust_binary is None:
        pytest.skip('tofu-sql-authority binary not built or on PATH')
    rust_result = readonly_status('/project/a', user_id=1, data_dir=data_dir)
    assert rust_result == live
    assert rust_result == python_result

    # Missing authority via Rust CLI raises FileNotFoundError and creates nothing.
    empty = tmp_path / 'empty-data'
    empty.mkdir()
    with pytest.raises(FileNotFoundError):
        readonly_status('/project/a', user_id=1, data_dir=empty)
    assert sorted(path.name for path in empty.iterdir()) == []
