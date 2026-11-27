"""The persisted delivery receipts are proof evidence when no client is attached.

A standalone tool process holds no Sidecar attachment, so the live delivery
store can be unavailable while the configured authority is healthy and its
committed rows stay readable. ``delivery.persisted_disposable_checkpoints``
reads the same ``integration.status`` documents from that file read-only; the
proof itself is still ``stale_residue``'s exact blob equality and the
delivery's own delta. These cases are the executable form of
docs/modules/project_integration.md, "Stale residue never blocks a landing".
"""
from __future__ import annotations

import json
import sqlite3
import types

import pytest

from lib.project_mod import checkout_landing, delivery, stale_residue
from lib.storage.errors import StorageError

pytestmark = pytest.mark.unit


def git(root, *args, stdin=None):
    return checkout_landing.git(root, *args, stdin=stdin, binary=True)


def commit(root, files, message):
    git(root, 'checkout', '-q', '-b', 'abandoned')
    for path, data in files.items():
        (root / path).parent.mkdir(parents=True, exist_ok=True)
        (root / path).write_text(data)
        git(root, 'add', path)
    git(root, 'commit', '-q', '-m', message)
    sha = git(root, 'rev-parse', 'HEAD').stdout.decode().strip()
    git(root, 'checkout', '-q', 'main')
    return sha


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
    return root


def head(root):
    return git(root, 'rev-parse', 'HEAD').stdout.decode().strip()


def authority(tmp_path, *, project_root, checkpoint, source_head, source_snapshot,
              workspace_state='discarded', receipt_state='blocked', outcome='cancelled'):
    """A minimal durable authority holding one workspace row and its receipt."""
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
    origin = {'sourceHead': source_head, 'sourceSnapshot': source_snapshot,
              'delivery': {'state': receipt_state, 'taskOutcome': outcome,
                           'checkpointSha': checkpoint}}
    connection.execute(
        'INSERT INTO integration_workspaces('
        'id,user_id,project_root,task_id,title,workspace_path,managed,state,'
        'base_sha,checkpoint_sha,candidate_sha,error,created_at,updated_at) '
        'VALUES (1,1,?,?,?,?,1,?,?,?,?,?,1.0,1.0)',
        (str(project_root), 'abandoned-delivery', 'abandoned', str(tmp_path / 'work'),
         workspace_state, source_head, checkpoint, '', ''))
    connection.execute(
        'INSERT INTO integration_workspace_meta VALUES (1,?,?,?,1.0)',
        (str(project_root), 'abandoned-delivery', json.dumps(origin)))
    connection.commit()
    connection.close()
    return data_dir


def live_store_unavailable(monkeypatch):
    def unavailable(*_args, **_kwargs):
        raise StorageError('database_unavailable', 'Storage sidecar is unavailable',
                           retryable=True)
    monkeypatch.setattr(delivery, 'disposable_checkpoints', unavailable)


def residue(repo):
    (repo / 'review').mkdir()
    (repo / 'review' / 'gate-report.md').write_text('gate report v1\n')
    (repo / 'review' / 'gate.json').write_text('{"gate":"v1"}\n')
    return ['review/gate-report.md', 'review/gate.json']


def test_persisted_receipt_proves_a_cancelled_deliverys_own_bytes(tmp_path, repo, monkeypatch):
    """The durable row is readable without the live store, and it proves.

    This is the reported case: a terminal delivery's checkpoint holds exactly
    the bytes left in the checkout. The tool process has no Sidecar client, so
    only the persisted read can supply the evidence.
    """
    abandoned = commit(repo, {'review/gate-report.md': 'gate report v1\n',
                              'review/gate.json': '{"gate":"v1"}\n'}, 'abandoned')
    base = head(repo)
    residue(repo)
    data_dir = authority(tmp_path, project_root=repo, checkpoint=abandoned,
                         source_head=base, source_snapshot=base)
    live_store_unavailable(monkeypatch)

    evidence = delivery.disposable_checkpoints_or_persisted(
        str(repo), user_id=1, data_dir=data_dir)
    candidates = {path: git(repo, 'hash-object', '--stdin-paths',
                            stdin=(path + '\n').encode()).stdout.decode().strip()
                  for path in ('review/gate-report.md', 'review/gate.json')}
    proofs = stale_residue.prove(repo, base, candidates, discarded=evidence)

    assert set(proofs) == set(candidates)
    assert all(proof['kind'] == stale_residue.DISCARDED_DELIVERY for proof in proofs.values())

    disposed = stale_residue.discard(repo, list(candidates), discarded=evidence)
    assert [result['status'] for result in disposed] == ['removed', 'removed']
    assert not (repo / 'review' / 'gate-report.md').exists()
    assert not (repo / 'review' / 'gate.json').exists()


def test_persisted_evidence_never_proves_bytes_the_delivery_did_not_write(
        tmp_path, repo, monkeypatch):
    """A capture that already held the path in its input did not write those bytes."""
    abandoned = commit(repo, {'review/gate-report.md': 'borrowed from a writer\n',
                              'review/gate.json': '{"gate":"v1"}\n'}, 'capture')
    residue(repo)
    # The path was already this content in the delivery's own input snapshot,
    # so sourceSnapshot..checkpoint changes nothing at it.
    data_dir = authority(tmp_path, project_root=repo, checkpoint=abandoned,
                         source_head=head(repo), source_snapshot=abandoned)
    live_store_unavailable(monkeypatch)

    evidence = delivery.disposable_checkpoints_or_persisted(
        str(repo), user_id=1, data_dir=data_dir)
    candidates = {path: git(repo, 'hash-object', '--stdin-paths',
                            stdin=(path + '\n').encode()).stdout.decode().strip()
                  for path in ('review/gate-report.md', 'review/gate.json')}

    assert stale_residue.prove(repo, head(repo), candidates, discarded=evidence) == {}


def test_persisted_evidence_never_proves_a_live_edit(tmp_path, repo, monkeypatch):
    """The row is terminal, but the checkout's bytes are not its content."""
    abandoned = commit(repo, {'review/gate-report.md': 'gate report v1\n'},
                       'abandoned')
    base = head(repo)
    (repo / 'review').mkdir()
    (repo / 'review' / 'gate-report.md').write_text('live work nobody committed\n')
    data_dir = authority(tmp_path, project_root=repo, checkpoint=abandoned,
                         source_head=base, source_snapshot=base)
    live_store_unavailable(monkeypatch)

    evidence = delivery.disposable_checkpoints_or_persisted(
        str(repo), user_id=1, data_dir=data_dir)
    candidates = {'review/gate-report.md': git(
        repo, 'hash-object', '--stdin-paths',
        stdin=b'review/gate-report.md\n').stdout.decode().strip()}

    assert stale_residue.prove(repo, base, candidates, discarded=evidence) == {}
    assert stale_residue.discard(repo, ['review/gate-report.md'],
                                 discarded=evidence)[0]['status'] == 'refused'
    assert (repo / 'review' / 'gate-report.md').read_text() == 'live work nobody committed\n'


def test_a_reopened_delivery_is_not_evidence(tmp_path, repo, monkeypatch):
    """A later attempt's fresh ``working`` receipt replaces the old denial."""
    abandoned = commit(repo, {'review/gate-report.md': 'gate report v1\n'},
                       'abandoned')
    base = head(repo)
    residue(repo)
    data_dir = authority(tmp_path, project_root=repo, checkpoint=abandoned,
                         source_head=base, source_snapshot=base,
                         workspace_state='running', receipt_state='working', outcome='')
    live_store_unavailable(monkeypatch)

    assert delivery.disposable_checkpoints_or_persisted(
        str(repo), user_id=1, data_dir=data_dir) == []


def test_a_non_sqlite_configuration_never_reads_a_leftover_sqlite_file(
        tmp_path, repo, monkeypatch):
    """A migrated installation's old file is not authority for another backend."""
    abandoned = commit(repo, {'review/gate-report.md': 'gate report v1\n'}, 'abandoned')
    base = head(repo)
    residue(repo)
    data_dir = authority(tmp_path, project_root=repo, checkpoint=abandoned,
                         source_head=base, source_snapshot=base)
    live_store_unavailable(monkeypatch)
    import runtime_guards
    monkeypatch.setattr(runtime_guards, 'load_deployment_configuration',
                        lambda _environment: types.SimpleNamespace(storage_backend='tofudb'))

    with pytest.raises(RuntimeError, match='not SQLite'):
        delivery.disposable_checkpoints_or_persisted(
            str(repo), user_id=1, data_dir=data_dir)
    assert (repo / 'review' / 'gate-report.md').read_text() == 'gate report v1\n'


def test_unreadable_authority_proves_nothing_and_leaves_the_bytes(tmp_path, repo, monkeypatch):
    """No evidence source is a wait, never a verdict about the bytes."""
    abandoned = commit(repo, {'review/gate-report.md': 'gate report v1\n'},
                       'abandoned')
    base = head(repo)
    residue(repo)
    empty = tmp_path / 'empty'
    empty.mkdir()
    live_store_unavailable(monkeypatch)

    with pytest.raises(stale_residue.EvidenceUnavailable,
                       match='could not read the delivery store'):
        delivery.disposable_checkpoints_or_persisted(
            str(repo), user_id=1, data_dir=empty)
    result = stale_residue.discard(repo, ['review/gate-report.md'], discarded=[])
    assert result[0]['status'] == 'refused'
    assert (repo / 'review' / 'gate-report.md').read_text() == 'gate report v1\n'
