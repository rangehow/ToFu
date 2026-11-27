"""The disposal tool reads persisted receipts when its process has no client.

A Coordinator's shell is not a Sidecar owner: the managed child's token and
port are process-private, so ``get_storage_client`` fences reads even while the
authority is healthy. The tool must still be able to prove a cancelled
delivery's own residue from the durable authority, and must keep refusing when
that evidence cannot be read at all.
"""
from __future__ import annotations

import json
import sqlite3

import pytest

from lib.project_mod import checkout_landing, delivery, stale_residue
from lib.storage.errors import StorageError
from scripts import drop_stale_residue

pytestmark = pytest.mark.unit


def git(root, *args):
    return checkout_landing.git(root, *args, binary=True)


@pytest.fixture
def repo(tmp_path):
    root = tmp_path / 'canonical'
    root.mkdir()
    git(root, 'init', '-q', '-b', 'main')
    git(root, 'config', 'user.name', 'Residue test')
    git(root, 'config', 'user.email', 'residue@example.invalid')
    (root / 'base.txt').write_text('base\n')
    git(root, 'add', 'base.txt')
    git(root, 'commit', '-q', '-m', 'base')
    base = git(root, 'rev-parse', 'HEAD').stdout.decode().strip()
    git(root, 'checkout', '-q', '-b', 'abandoned')
    (root / 'review').mkdir()
    (root / 'review' / 'gate-report.md').write_text('gate report v1\n')
    git(root, 'add', 'review/gate-report.md')
    git(root, 'commit', '-q', '-m', 'abandoned')
    abandoned = git(root, 'rev-parse', 'HEAD').stdout.decode().strip()
    git(root, 'checkout', '-q', 'main')
    (root / 'review').mkdir()
    (root / 'review' / 'gate-report.md').write_text('gate report v1\n')
    return root, base, abandoned


def authority(tmp_path, project_root, base, abandoned):
    data_dir = tmp_path / 'data'
    data_dir.mkdir()
    connection = sqlite3.connect(data_dir / 'tofu.db')
    connection.executescript("""
        CREATE TABLE integration_workspaces (
            id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL,
            project_root TEXT NOT NULL, task_id TEXT NOT NULL,
            title TEXT NOT NULL DEFAULT '', workspace_path TEXT NOT NULL,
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
            task_id TEXT NOT NULL DEFAULT '', kind TEXT NOT NULL,
            message TEXT NOT NULL DEFAULT '', detail TEXT NOT NULL DEFAULT '',
            created_at REAL NOT NULL);
    """)
    origin = {'sourceHead': base, 'sourceSnapshot': base,
              'delivery': {'state': 'blocked', 'taskOutcome': 'cancelled',
                           'checkpointSha': abandoned}}
    connection.execute(
        'INSERT INTO integration_workspaces VALUES '
        '(1,1,?,?,?,?,1,?,?,?,?,?,1.0,1.0)',
        (str(project_root), 'abandoned-delivery', 'abandoned', str(tmp_path / 'work'),
         'discarded', base, abandoned, '', ''))
    connection.execute('INSERT INTO integration_workspace_meta VALUES (1,?,?,?,1.0)',
                       (str(project_root), 'abandoned-delivery', json.dumps(origin)))
    connection.commit()
    connection.close()
    return data_dir


def no_live_client(monkeypatch):
    def unavailable(*_args, **_kwargs):
        raise StorageError('database_unavailable', 'Storage sidecar is unavailable',
                           retryable=True)
    monkeypatch.setattr(delivery, 'disposable_checkpoints', unavailable)


def test_tool_disposes_from_the_persisted_receipt_without_a_live_client(
        tmp_path, repo, monkeypatch, capsys):
    root, base, abandoned = repo
    data_dir = authority(tmp_path, root, base, abandoned)
    no_live_client(monkeypatch)
    monkeypatch.setattr('lib.runtime.runtime_paths.data_root', lambda: str(data_dir))
    recorded = []
    monkeypatch.setattr(stale_residue, 'audit_log',
                        lambda event, **details: recorded.append((event, details)))

    status = drop_stale_residue.main(['--into', str(root), '--path',
                                      'review/gate-report.md'])

    assert status == 0, capsys.readouterr()
    assert not (root / 'review' / 'gate-report.md').exists()
    assert [event for event, _ in recorded] == ['checkout_residue_disposed']
    assert recorded[0][1]['proof'].startswith('discarded_delivery:')


def test_tool_waits_when_no_evidence_source_is_readable(
        tmp_path, repo, monkeypatch, capsys):
    root, _base, _abandoned = repo
    empty = tmp_path / 'empty'
    empty.mkdir()
    no_live_client(monkeypatch)
    monkeypatch.setattr('lib.runtime.runtime_paths.data_root', lambda: str(empty))

    status = drop_stale_residue.main(['--into', str(root), '--path',
                                      'review/gate-report.md'])

    captured = capsys.readouterr()
    assert status == 1
    assert 'retry when the delivery store is readable' in captured.err
    assert (root / 'review' / 'gate-report.md').read_text() == 'gate report v1\n'


def test_tool_still_refuses_live_bytes_with_the_persisted_receipt_readable(
        tmp_path, repo, monkeypatch, capsys):
    root, base, abandoned = repo
    data_dir = authority(tmp_path, root, base, abandoned)
    no_live_client(monkeypatch)
    monkeypatch.setattr('lib.runtime.runtime_paths.data_root', lambda: str(data_dir))
    (root / 'review' / 'gate-report.md').write_text('live work nobody committed\n')

    status = drop_stale_residue.main(['--into', str(root), '--path',
                                      'review/gate-report.md'])

    assert status == 1
    assert (root / 'review' / 'gate-report.md').read_text() == 'live work nobody committed\n'
    assert 'no proof disposes these bytes' in capsys.readouterr().out
