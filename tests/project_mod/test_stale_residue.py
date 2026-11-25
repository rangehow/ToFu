"""Uncommitted bytes are disposed only when a proof says they are not live work.

A landing may not replace another writer's uncommitted edits. It must not be
blocked forever by bytes that are provably not live: content Git already holds
at that path, or the exact content of a delivery that can never publish
(a discarded work row, a cancelled/failed/closed receipt). These cases are the
executable form of docs/modules/project_integration.md, "Stale residue never
blocks a landing".
"""
import subprocess

import pytest

from lib.project_mod import checkout_landing, stale_residue

pytestmark = pytest.mark.unit


def git(root, *args, stdin=None):
    cp = subprocess.run(['git', '-C', str(root), *args], text=True, capture_output=True,
                        input=stdin, timeout=30)
    assert cp.returncode == 0, cp.stderr
    return cp.stdout.strip()


@pytest.fixture
def repo(tmp_path):
    root = tmp_path / 'canonical'
    root.mkdir()
    git(root, 'init', '-b', 'main')
    git(root, 'config', 'user.name', 'Residue test')
    git(root, 'config', 'user.email', 'residue@example.invalid')
    (root / 'notes.txt').write_text('v1\n')
    git(root, 'add', 'notes.txt')
    git(root, 'commit', '-m', 'v1')
    (root / 'notes.txt').write_text('v2\n')
    git(root, 'add', 'notes.txt')
    git(root, 'commit', '-m', 'v2')
    return root


def head(root):
    return git(root, 'rev-parse', 'HEAD')


def working_oid(root, path='notes.txt'):
    return checkout_landing.git(root, 'hash-object', '--stdin-paths',
                                stdin=(path + '\n').encode(), binary=True).stdout.decode().strip()


def checkpoint_commit(root, files, message='abandoned delivery'):
    """A commit holding FILES, as a working-tree delivery's capture would."""
    git(root, 'checkout', '-q', '-b', 'abandoned')
    for path, data in files.items():
        (root / path).write_text(data)
        git(root, 'add', path)
    git(root, 'commit', '-m', message)
    sha = git(root, 'rev-parse', 'HEAD')
    git(root, 'checkout', '-q', 'main')
    return sha


class Audit:
    def __init__(self):
        self.entries = []

    def __call__(self, event, **details):
        self.entries.append((event, details))


@pytest.fixture
def audit(monkeypatch):
    recorder = Audit()
    monkeypatch.setattr(stale_residue, 'audit_log', recorder)
    return recorder


def evidence(checkpoint, snapshot, head_sha=''):
    return [{'label': 'work abandoned (cancelled)', 'checkpoint': checkpoint,
             'source_head': head_sha, 'source_snapshot': snapshot}]


def test_content_git_already_holds_at_that_path_is_superseded(repo):
    """(a) A stale echo of a committed version is not a writer's live edit."""
    (repo / 'notes.txt').write_text('v1\n')

    proof = stale_residue.prove(repo, head(repo), {'notes.txt': working_oid(repo)})

    assert proof['notes.txt']['kind'] == stale_residue.SUPERSEDED
    assert 'is committed at' in proof['notes.txt']['evidence']


def test_bytes_history_holds_only_under_a_child_path_are_not_proved(repo):
    """A pathspec alone also matches ``notes.txt/x``; the entry must be at that path."""
    git(repo, 'rm', '-q', 'notes.txt')
    (repo / 'notes.txt').mkdir()
    (repo / 'notes.txt' / 'inner.txt').write_text('shared bytes\n')
    git(repo, 'add', 'notes.txt/inner.txt')
    git(repo, 'commit', '-m', 'nested')
    git(repo, 'rm', '-q', '-r', 'notes.txt')
    git(repo, 'commit', '-m', 'unnest')
    (repo / 'notes.txt').write_text('shared bytes\n')

    assert stale_residue.prove(repo, head(repo), {'notes.txt': working_oid(repo)}) == {}


def test_a_live_edit_is_never_proved(repo):
    (repo / 'notes.txt').write_text('live work nobody committed\n')

    assert stale_residue.prove(repo, head(repo), {'notes.txt': working_oid(repo)}) == {}


def test_discard_restores_superseded_bytes_and_writes_an_audit_entry(repo, audit):
    (repo / 'notes.txt').write_text('v1\n')

    result = stale_residue.discard(repo, ['notes.txt'])

    assert result[0]['status'] == 'restored', result
    assert (repo / 'notes.txt').read_text() == 'v2\n'
    assert git(repo, 'status', '--porcelain') == ''
    assert [event for event, _ in audit.entries] == ['checkout_residue_disposed']
    details = audit.entries[0][1]
    assert details['path'] == 'notes.txt' and details['status'] == 'restored'
    assert details['proof'].startswith('superseded:')


def test_discard_refuses_a_live_edit_and_leaves_the_bytes(repo, audit):
    (repo / 'notes.txt').write_text('live work nobody committed\n')

    result = stale_residue.discard(repo, ['notes.txt'])

    assert result[0]['status'] == 'refused' and 'no proof disposes' in result[0]['reason']
    assert (repo / 'notes.txt').read_text() == 'live work nobody committed\n'
    assert audit.entries == []


def test_discard_refuses_a_deleted_path_even_when_its_bytes_are_superseded(repo, audit):
    """A deletion is its owner's decision; disposal only replaces stale bytes."""
    (repo / 'notes.txt').unlink()

    result = stale_residue.discard(repo, ['notes.txt'])

    assert result[0]['status'] == 'refused' and 'deleted this path' in result[0]['reason']
    assert not (repo / 'notes.txt').exists()
    assert audit.entries == []


def test_discard_refuses_a_staged_path(repo, audit):
    """A staged change is its owner's deliberate intent; no proof covers it."""
    (repo / 'notes.txt').write_text('v1\n')
    git(repo, 'add', 'notes.txt')

    result = stale_residue.discard(repo, ['notes.txt'])

    assert result[0]['status'] == 'refused' and 'staged' in result[0]['reason']
    assert audit.entries == []


def test_a_cancelled_deliverys_own_bytes_are_disposable(repo):
    """(b) The exact content a delivery that can never publish recorded is residue."""
    abandoned = checkpoint_commit(repo, {'notes.txt': 'abandoned work\n'})
    base = git(repo, 'rev-parse', 'main')
    (repo / 'notes.txt').write_text('abandoned work\n')

    proof = stale_residue.prove(repo, base, {'notes.txt': working_oid(repo)},
                                discarded=evidence(abandoned, base, head_sha=base))

    assert proof['notes.txt']['kind'] == stale_residue.DISCARDED_DELIVERY
    assert 'work abandoned (cancelled)' in proof['notes.txt']['evidence']


def test_borrowed_bytes_in_a_discarded_capture_are_not_its_own(repo):
    """A whole-checkout capture holds other writers' bytes; only its delta counts."""
    borrowed = checkpoint_commit(repo, {'notes.txt': 'another writer\n'}, message='capture')
    base = git(repo, 'rev-parse', 'main')
    # sourceHead..sourceSnapshot already changed the path: the bytes came from a writer.
    (repo / 'notes.txt').write_text('another writer\n')

    proof = stale_residue.prove(repo, base, {'notes.txt': working_oid(repo)},
                                discarded=[{'label': 'work capture (cancelled)',
                                            'checkpoint': borrowed, 'source_head': base,
                                            'source_snapshot': borrowed}])

    assert proof == {}


def test_discard_removes_an_untracked_file_the_delivery_recorded(repo, audit):
    abandoned = checkpoint_commit(repo, {'fresh.txt': 'abandoned new file\n'})
    base = git(repo, 'rev-parse', 'main')
    (repo / 'fresh.txt').write_text('abandoned new file\n')

    result = stale_residue.discard(repo, ['fresh.txt'],
                                   discarded=evidence(abandoned, base, head_sha=base))

    assert result[0]['status'] == 'removed', result
    assert not (repo / 'fresh.txt').exists()
    assert audit.entries[0][1]['status'] == 'removed'


def landing_tree(repo):
    """A commit holding notes.txt = 'v3'; its tree is what a landing would publish."""
    git(repo, 'checkout', '-q', '-b', 'landing')
    (repo / 'notes.txt').write_text('v3\n')
    git(repo, 'add', 'notes.txt')
    git(repo, 'commit', '-m', 'landed')
    tree = git(repo, 'rev-parse', 'HEAD^{tree}')
    git(repo, 'checkout', '-q', 'main')
    git(repo, 'branch', '-D', 'landing')
    return tree


def test_plan_replaces_proven_residue_and_reports_the_proof(repo):
    tree = landing_tree(repo)
    (repo / 'notes.txt').write_text('v1\n')  # superseded echo of the first commit

    steps = checkout_landing.plan(repo, head(repo), tree, True,
                                  residue=lambda top, sha, candidates: stale_residue.prove(
                                      top, sha, candidates))

    step = next(step for step in steps if step.path == 'notes.txt')
    assert step.action == 'write' and step.data == b'v3\n'
    assert step.disposed.startswith('superseded:')
    assert not step.carried


def test_plan_still_refuses_a_live_edit_with_the_adjudicator_available(repo):
    """(3) Protection: an unproven overlap is refused exactly as before."""
    tree = landing_tree(repo)
    (repo / 'notes.txt').write_text('live work nobody committed\n')

    with pytest.raises(checkout_landing.Refused) as refused:
        checkout_landing.plan(repo, head(repo), tree, True,
                              residue=lambda top, sha, candidates: stale_residue.prove(
                                  top, sha, candidates))

    assert refused.value.paths == [
        'notes.txt: the branch and uncommitted edits in the checkout change the same lines']
    assert refused.value.advice.startswith('Uncommitted edits in the checkout belong')
    assert 'scripts/drop_stale_residue.py --path' in refused.value.advice
    assert (repo / 'notes.txt').read_text() == 'live work nobody committed\n'
