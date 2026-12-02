"""Lane checkpointing and forward trunk sync at settlement.

The lane branch is the durable work; a settlement commits the working tree and
merges the shared branch forward. A conflict leaves the checkpoint untouched.
"""
from __future__ import annotations

import os
from pathlib import Path
import subprocess

import pytest

from lib.project_mod import lanes

pytestmark = pytest.mark.unit


def git(cwd, *args: str) -> str:
    environment = {key: value for key, value in os.environ.items()
                   if not key.startswith('GIT_')}
    result = subprocess.run(['git', '-C', str(cwd), *args], env=environment,
                            text=True, capture_output=True, timeout=60)
    assert result.returncode == 0, (args, result.stderr)
    return result.stdout


def try_git(cwd, *args: str):
    environment = {key: value for key, value in os.environ.items()
                   if not key.startswith('GIT_')}
    return subprocess.run(['git', '-C', str(cwd), *args], env=environment,
                          text=True, capture_output=True, timeout=60)


def git_path(cwd, name: str) -> Path:
    return Path(git(cwd, 'rev-parse', '--path-format=absolute', '--git-path', name).strip())


def rev(cwd, revision: str = 'HEAD') -> str:
    return git(cwd, 'rev-parse', revision).strip()


def commit_all(checkout: Path, message: str) -> str:
    git(checkout, 'add', '-A')
    git(checkout, 'commit', '-qm', message)
    return rev(checkout)


@pytest.fixture(autouse=True)
def private_local_root(tmp_path: Path, monkeypatch):
    monkeypatch.setenv('HOME', str(tmp_path / 'home'))
    monkeypatch.setenv('TOFU_LOCAL_DIR', str(tmp_path / 'local'))


@pytest.fixture()
def shared(tmp_path: Path) -> Path:
    repo = tmp_path / 'shared'
    repo.mkdir()
    git(repo, 'init', '-q', '-b', 'main')
    git(repo, 'config', 'user.name', 'Sync')
    git(repo, 'config', 'user.email', 'sync@example.invalid')
    (repo / 'notes.txt').write_text('base line\n')
    git(repo, 'add', '-A')
    git(repo, 'commit', '-qm', 'base')
    return repo


@pytest.fixture()
def lane(shared: Path):
    checkout, _recycled = lanes.create_lane(shared, 'feature')
    return checkout


def test_checkpoint_moves_the_branch_and_leaves_the_files(lane):
    before = rev(lane)
    (lane / 'notes.txt').write_text('dirty work\n')

    tip = lanes.commit_checkpoint(lane, message='checkpoint')

    assert tip and tip != before
    assert rev(lane) == tip
    assert (lane / 'notes.txt').read_text() == 'dirty work\n'
    assert git(lane, 'status', '--porcelain') == ''
    assert git(lane, 'show', 'HEAD:notes.txt') == 'dirty work\n'


def test_checkpoint_refuses_to_replay_a_state_the_branch_left(lane):
    original = (lane / 'notes.txt').read_text()
    (lane / 'notes.txt').write_text('dirty work\n')
    checkpoint = lanes.commit_checkpoint(lane, message='checkpoint')
    git(lane, 'checkout', 'HEAD~1', '--', 'notes.txt')

    with pytest.raises(lanes.StaleCheckoutError, match='reproduces the tree of'):
        lanes.commit_checkpoint(lane)

    assert rev(lane) == checkpoint
    assert (lane / 'notes.txt').read_text() == original


def test_save_wip_refuses_to_replay_a_state_the_branch_left(lane):
    (lane / 'notes.txt').write_text('dirty work\n')
    lanes.commit_checkpoint(lane, message='checkpoint')
    git(lane, 'checkout', 'HEAD~1', '--', 'notes.txt')

    with pytest.raises(lanes.StaleCheckoutError):
        lanes.save_wip(lane)

    assert try_git(lane, 'rev-parse', '--verify', '--quiet',
                   'refs/tofu/lanes/feature').returncode != 0


def test_a_dangling_lane_alias_does_not_force_a_suffixed_path(shared):
    repo = lanes.repository(shared)
    alias = lanes.lane_root(repo) / 'feature'
    alias.symlink_to(shared / 'gone')

    checkout, _recycled = lanes.create_lane(shared, 'feature')

    assert checkout == alias
    assert checkout.is_dir() and not checkout.is_symlink()


def test_restore_does_not_apply_saved_work_that_replays_an_old_state(shared, lane):
    (lane / 'notes.txt').write_text('dirty work\n')
    checkpoint = lanes.commit_checkpoint(lane, message='checkpoint')
    base_tree = git(lane, 'rev-parse', 'HEAD~1^{tree}').strip()
    stale = git(lane, 'commit-tree', base_tree, '-p', checkpoint,
                '-m', 'stale saved work').strip()
    git(lane, 'update-ref', 'refs/tofu/lanes/feature', stale)
    git(shared, 'worktree', 'remove', str(lane))

    restored, message = lanes.restore_lane(shared, 'feature')

    assert 'reproduces the tree of' in message
    assert (restored / 'notes.txt').read_text() == 'dirty work\n'
    assert rev(restored) == checkpoint


def test_sync_merges_clean_trunk_content_into_the_lane(shared, lane):
    (shared / 'other.txt').write_text('landed elsewhere\n')
    commit_all(shared, 'shared work')

    result = lanes.sync_lane_with_trunk(lane)

    assert result['status'] == 'merged'
    assert (lane / 'other.txt').read_text() == 'landed elsewhere\n'
    assert git(lane, 'merge-base', '--is-ancestor', rev(shared), 'HEAD') == ''


def test_sync_conflict_leaves_the_lane_at_its_checkpoint(shared, lane):
    (lane / 'notes.txt').write_text('branch line\n')
    checkpoint = commit_all(lane, 'branch work')
    (shared / 'notes.txt').write_text('shared line\n')
    commit_all(shared, 'shared work')

    result = lanes.sync_lane_with_trunk(lane)

    assert result['status'] == 'conflict' and result['paths'] == ['notes.txt']
    assert rev(lane) == checkpoint
    assert git(lane, 'status', '--porcelain') == ''
    assert not (Path(lane) / '.git' / 'MERGE_HEAD').exists()


def test_settlement_checkpoints_and_syncs_every_written_lane(shared, lane):
    (lane / 'notes.txt').write_text('task work\n')
    (shared / 'other.txt').write_text('shared work\n')
    commit_all(shared, 'shared work')
    task = {'id': 'task-1', '_radarCheckouts': [str(lane)]}

    saved = lanes.save_task_lanes(task)

    assert len(saved) == 1
    entry = saved[0]
    assert entry['checkpoint'] and entry['sync']['status'] == 'merged'
    assert (lane / 'notes.txt').read_text() == 'task work\n'
    assert (lane / 'other.txt').read_text() == 'shared work\n'
    assert git(lane, 'status', '--porcelain') == ''


def test_a_sync_conflict_becomes_advice_for_the_next_round():
    from lib.project_mod.integration_radar import take_transient_advisories
    from lib.tasks_pkg.commit_round._commit import _queue_lane_sync_advice

    task: dict = {}
    _queue_lane_sync_advice(task, [{
        'checkout': '/tmp/lane',
        'sync': {'status': 'conflict', 'tip': 'abc123', 'paths': ['lib/x.py']},
    }])

    advice = take_transient_advisories(task)
    assert len(advice) == 1
    assert '[Trunk sync]' in advice[0]['value']
    assert 'lib/x.py' in advice[0]['value']


def _leave_conflicting_merge(shared: Path, lane: Path) -> str:
    (lane / 'notes.txt').write_text('branch line\n')
    checkpoint = commit_all(lane, 'branch work')
    (shared / 'notes.txt').write_text('shared line\n')
    commit_all(shared, 'shared work')
    merged = try_git(lane, 'merge', 'main')
    assert merged.returncode != 0
    assert git_path(lane, 'MERGE_HEAD').exists()
    return checkpoint


def test_an_in_progress_merge_is_never_checkpointed_or_aborted(shared, lane):
    checkpoint = _leave_conflicting_merge(shared, lane)

    with pytest.raises(lanes.LaneError, match='operation in progress'):
        lanes.commit_checkpoint(lane)

    result = lanes.sync_lane_with_trunk(lane)

    assert result['status'] == 'busy'
    assert rev(lane) == checkpoint
    assert git_path(lane, 'MERGE_HEAD').exists(), 'the owner\'s merge was aborted'


def test_settlement_keeps_the_branch_when_a_merge_is_in_progress(shared, lane):
    checkpoint = _leave_conflicting_merge(shared, lane)

    saved = lanes.save_task_lanes({'id': 'task-2', '_radarCheckouts': [str(lane)]})

    entry = saved[0]
    assert entry.get('wip') and 'operation in progress' in entry.get('error', '')
    assert 'checkpoint' not in entry and 'sync' not in entry
    assert rev(lane) == checkpoint
    assert git_path(lane, 'MERGE_HEAD').exists()


def test_a_landing_queues_an_in_progress_lane_merge_instead_of_committing_it(shared, lane):
    from lib.project_mod import branch_landing, merge_queue

    checkpoint = _leave_conflicting_merge(shared, lane)
    shared_head = rev(shared)

    result = branch_landing.land('feature', cwd=shared, verify=False,
                                 submit_on_refusal=True)

    assert result['status'] == 'queued'
    assert 'operation in progress' in result['reason']
    assert rev(shared) == shared_head
    assert rev(lane) == checkpoint
    assert git_path(lane, 'MERGE_HEAD').exists()
    record = merge_queue.branch_state(shared, 'feature')
    assert record is not None and 'operation in progress' in record.reason
