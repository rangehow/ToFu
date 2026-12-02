"""Task-owned workspace binding to a conversation lane.

The lane record is restored before model/tool resolution and after every lane
command, so the task's relative paths, default search root, command start
directory and write fence all follow the lane instead of the shared checkout.
"""
from __future__ import annotations

import os
import shutil
import subprocess
import uuid
from pathlib import Path

import pytest

from lib.project_mod import lanes, workspace_binding as records
from lib.tasks_pkg.workspace_binding import (
    active_project_path,
    release_task_binding,
    restore_task_binding,
)

pytestmark = pytest.mark.unit


def _repo(tmp_path: Path) -> Path:
    if not shutil.which('git'):
        pytest.skip('git binary not available')
    repo = tmp_path / 'repo'
    repo.mkdir()

    def git(*args: str) -> None:
        subprocess.run(['git', *args], cwd=repo, check=True, capture_output=True)

    git('init', '-q')
    git('config', 'user.email', 't@t')
    git('config', 'user.name', 't')
    (repo / 'README').write_text('x\n', encoding='utf-8')
    git('add', 'README')
    git('commit', '-qm', 'init')
    return repo


def _bound(tmp_path: Path, conversation: str = 'conv-bind'):
    repo = _repo(tmp_path)
    lane, _recycled = lanes.create_lane(repo, 'feat/bind')
    records.write_binding(repo, conversation, lane, 'feat/bind')
    task = {
        'id': f'task-{uuid.uuid4().hex[:8]}',
        'convId': conversation,
        'config': {'projectPath': str(repo), 'projectPaths': [], 'readOnlyPaths': []},
    }
    return repo, lane, task


def test_restore_moves_the_primary_root_and_fences_the_canonical_checkout(tmp_path):
    repo, lane, task = _bound(tmp_path)

    cfg = restore_task_binding(task, force=True)

    assert Path(cfg['projectPath']) == lane.resolve()
    assert Path(cfg['canonicalProjectPath']) == repo.resolve()
    policy = task['_workspaceRootPolicy']
    assert Path(policy['primaryPath']) == lane.resolve()
    canonical = next(state for state in policy['roots'].values()
                     if Path(state['path']) == repo.resolve())
    assert canonical['access'] == 'ro'
    assert active_project_path(task, str(repo)) == str(lane.resolve())


def test_lane_command_then_the_first_tool_call_uses_the_lane(tmp_path, monkeypatch, capsys):
    repo = _repo(tmp_path)
    monkeypatch.setattr(lanes, 'ensure_next_spare', lambda *args, **kwargs: True)
    from lib.project_mod import lane_cli

    assert lane_cli.main(['new', 'feat/flow'], cwd=repo,
                         environ={'TOFU_CONV_ID': 'conv-flow'}) == 0
    checkout = Path(capsys.readouterr().out.strip())
    task = {
        'id': 'task-flow',
        'convId': 'conv-flow',
        'config': {'projectPath': str(repo), 'projectPaths': [], 'readOnlyPaths': []},
    }
    from lib.tasks_pkg.workspace_delivery import ensure_execution_roots

    policy = ensure_execution_roots(task)

    assert Path(policy['primaryPath']) == checkout.resolve()
    assert Path(task['config']['projectPath']) == checkout.resolve()


def test_ensure_execution_roots_restores_before_the_first_tool_call(tmp_path):
    repo, lane, task = _bound(tmp_path, 'conv-auto')
    from lib.tasks_pkg.workspace_delivery import ensure_execution_roots

    policy = ensure_execution_roots(task)

    assert Path(policy['primaryPath']) == lane.resolve()
    assert Path(task['config']['projectPath']) == lane.resolve()


def test_explicit_canonical_paths_rebind_to_the_lane(tmp_path):
    repo, lane, task = _bound(tmp_path, 'conv-route')
    restore_task_binding(task, force=True)
    from lib.tasks_pkg.workspace_delivery import route_project_tool_args

    routed = route_project_tool_args(
        task, 'read_files', {'path': str(repo / 'README')})

    assert routed['path'] == str(lane.resolve() / 'README')


def test_canonical_write_is_refused_but_the_lane_is_writable(tmp_path):
    repo, lane, task = _bound(tmp_path, 'conv-fence')
    restore_task_binding(task, force=True)
    from lib.tasks_pkg.workspace_delivery import (
        command_workspace_refusal, workspace_target_refusal)

    assert workspace_target_refusal(task, str(repo / 'README'))
    assert workspace_target_refusal(task, str(lane / 'README')) == ''
    refused = command_workspace_refusal(
        task, f'touch {repo}/new.txt', str(lane))
    assert 'workspace-isolation' in refused
    assert 'lane.py new' in refused
    assert command_workspace_refusal(task, 'touch new.txt', str(lane)) == ''


def test_a_new_lane_record_moves_the_task_from_its_previous_lane(tmp_path):
    repo, old_lane, task = _bound(tmp_path, 'conv-rebind')
    restore_task_binding(task, force=True)
    assert Path(task['config']['projectPath']) == old_lane.resolve()

    new_lane, _recycled = lanes.create_lane(repo, 'feat/rebind')
    records.write_binding(repo, 'conv-rebind', new_lane, 'feat/rebind')

    cfg = restore_task_binding(task, force=True)

    assert Path(cfg['projectPath']) == new_lane.resolve()
    assert Path(cfg['canonicalProjectPath']) == repo.resolve()
    assert task['_workspaceBinding']['branch'] == 'feat/rebind'


def test_rebinding_removes_the_previous_lane_root_from_the_root_policy(tmp_path):
    repo, old_lane, task = _bound(tmp_path, 'conv-leave')
    restore_task_binding(task, force=True)
    extra = tmp_path / 'extra'
    extra.mkdir()
    task['config']['projectPaths'] = [str(old_lane), str(extra)]
    task['config']['readOnlyPaths'] = [str(old_lane)]
    new_lane, _recycled = lanes.create_lane(repo, 'feat/leave')
    records.write_binding(repo, 'conv-leave', new_lane, 'feat/leave')

    cfg = restore_task_binding(task, force=True)

    paths = {Path(value).resolve() for value in cfg['projectPaths']}
    readonly = {Path(value).resolve() for value in cfg['readOnlyPaths']}
    assert old_lane.resolve() not in paths
    assert old_lane.resolve() not in readonly
    assert extra.resolve() in paths


def test_a_new_lane_record_is_applied_at_the_next_tool_admission(tmp_path):
    repo, old_lane, task = _bound(tmp_path, 'conv-rebind-auto')
    restore_task_binding(task, force=True)
    new_lane, _recycled = lanes.create_lane(repo, 'feat/rebind-auto')
    records.write_binding(repo, 'conv-rebind-auto', new_lane, 'feat/rebind-auto')
    from lib.tasks_pkg.workspace_delivery import ensure_execution_roots

    policy = ensure_execution_roots(task)

    assert Path(policy['primaryPath']) == new_lane.resolve()
    assert Path(task['config']['projectPath']) == new_lane.resolve()


def test_release_returns_to_the_canonical_checkout(tmp_path):
    repo, lane, task = _bound(tmp_path, 'conv-release')
    restore_task_binding(task, force=True)

    cfg = release_task_binding(task)

    assert Path(cfg['projectPath']) == repo.resolve()
    assert task.get('_workspaceBinding') is None
    policy = task['_workspaceRootPolicy']
    assert Path(policy['primaryPath']) == repo.resolve()
    canonical = next(state for state in policy['roots'].values()
                     if Path(state['path']) == repo.resolve())
    assert canonical['access'] == 'rw'


def test_a_platform_worker_checkout_is_not_rebound(tmp_path):
    repo, lane, task = _bound(tmp_path, 'conv-worker')
    worker = tmp_path / 'task-checkout'
    worker.mkdir()
    task['config'] = {
        'projectPath': str(worker),
        'canonicalProjectPath': str(repo),
        'projectPaths': [],
        'readOnlyPaths': [str(repo)],
    }

    restore_task_binding(task, force=True)

    assert Path(task['config']['projectPath']) == worker.resolve()


def test_command_start_directory_follows_the_bound_lane(tmp_path):
    repo, lane, task = _bound(tmp_path, 'conv-cwd')
    restore_task_binding(task, force=True)
    from lib.tasks_pkg.project_guidance import freeze_project_command_cwd

    arguments = freeze_project_command_cwd(task, {'command': 'pwd'})

    assert Path(arguments['working_dir']) == lane.resolve()


def test_run_command_children_receive_the_conversation_identity():
    from lib.project_mod.run_command import _get_cmd_env

    env = _get_cmd_env(task={'convId': 'conv-env', 'id': 'task-env'})

    assert env['TOFU_CONV_ID'] == 'conv-env'
    assert env['TOFU_TASK_ID'] == 'task-env'


def test_missing_lane_root_clears_the_record_and_releases(tmp_path):
    repo, lane, task = _bound(tmp_path, 'conv-missing')
    restore_task_binding(task, force=True)
    shutil.rmtree(lane)

    cfg = restore_task_binding(task, force=True)

    assert Path(cfg['projectPath']) == repo.resolve()
    assert task.get('_workspaceBinding') is None
    assert records.record_path(repo, 'conv-missing').exists() is False


def test_a_vanished_current_root_returns_to_canonical_without_a_binding(tmp_path):
    repo, lane, task = _bound(tmp_path, 'conv-vanished')
    restore_task_binding(task, force=True)
    records.clear_binding(repo, 'conv-vanished')
    task.pop('_workspaceBinding', None)
    shutil.rmtree(lane)

    cfg = restore_task_binding(task, force=True)

    assert Path(cfg['projectPath']) == repo.resolve()
    assert task.get('_workspaceBinding') is None


def test_stale_record_releases_a_bound_task(tmp_path):
    repo, lane, task = _bound(tmp_path, 'conv-stale')
    restore_task_binding(task, force=True)
    records.clear_binding(repo, 'conv-stale')

    cfg = restore_task_binding(task, force=True)

    assert Path(cfg['projectPath']) == repo.resolve()
    assert task.get('_workspaceBinding') is None
