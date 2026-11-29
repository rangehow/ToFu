"""Conversation-to-lane binding records and the lane CLI's bind commands.

A lane command run under a task command environment records which lane the
conversation is working in. The record is what lets the next tool call resolve
relative paths in the lane instead of the shared checkout.
"""
from __future__ import annotations

import shutil
import subprocess
from pathlib import Path

import pytest

from lib.project_mod import lane_cli, lanes, workspace_binding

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


def _no_spare(monkeypatch) -> None:
    monkeypatch.setattr(lanes, 'ensure_next_spare', lambda *args, **kwargs: True)


def test_new_binds_the_command_conversation(monkeypatch, tmp_path, capsys):
    repo = _repo(tmp_path)
    _no_spare(monkeypatch)
    env = {'TOFU_CONV_ID': 'conv-cli'}

    assert lane_cli.main(['new', 'feat/cli'], cwd=repo, environ=env) == 0

    checkout = Path(capsys.readouterr().out.strip())
    binding = workspace_binding.read_binding(repo, 'conv-cli')
    assert binding is not None
    assert binding.branch == 'feat/cli'
    assert binding.root == checkout.resolve()
    assert binding.canonical == repo.resolve()


def test_use_and_release_move_the_conversation_binding(monkeypatch, tmp_path):
    repo = _repo(tmp_path)
    _no_spare(monkeypatch)
    env = {'TOFU_CONV_ID': 'conv-cli'}
    assert lane_cli.main(['new', 'feat/use'], cwd=repo, environ=env) == 0
    original = workspace_binding.read_binding(repo, 'conv-cli')

    assert lane_cli.main(['release'], cwd=repo, environ=env) == 0
    assert workspace_binding.read_binding(repo, 'conv-cli') is None

    assert lane_cli.main(['use', 'feat/use'], cwd=repo, environ=env) == 0
    rebound = workspace_binding.read_binding(repo, 'conv-cli')
    assert rebound is not None and rebound.root == original.root


def test_record_is_scoped_and_refuses_a_missing_root(tmp_path):
    repo = _repo(tmp_path)
    lane = repo / '.tofu' / 'worktrees' / 'lane'
    lane.mkdir(parents=True)

    workspace_binding.write_binding(repo, 'conv-a', lane, 'feat/a')
    binding = workspace_binding.read_binding(repo, 'conv-a')
    assert binding is not None and binding.root == lane.resolve()
    assert workspace_binding.read_binding(repo, 'conv-b') is None

    lane.rmdir()
    assert workspace_binding.read_binding(repo, 'conv-a') is None
    assert workspace_binding.clear_binding(repo, 'conv-a') is True
    assert workspace_binding.clear_binding(repo, 'conv-a') is False


def test_new_lane_clears_a_stale_path_binding(monkeypatch, tmp_path):
    repo = _repo(tmp_path)
    _no_spare(monkeypatch)
    monkeypatch.setattr(
        lanes, 'lane_root', lambda repo: repo.top / '.tofu' / 'worktrees')
    stale = repo / '.tofu' / 'worktrees' / 'feat-reuse'
    stale.mkdir(parents=True)
    workspace_binding.write_binding(repo, 'conv-old', stale, 'feat/old')
    stale.rmdir()

    assert lane_cli.main(['new', 'feat/reuse'], cwd=repo,
                         environ={'TOFU_CONV_ID': 'conv-new'}) == 0

    assert workspace_binding.read_binding(repo, 'conv-old') is None
    assert workspace_binding.read_binding(repo, 'conv-new') is not None


def test_status_reports_the_bound_lane(monkeypatch, tmp_path, capsys):
    repo = _repo(tmp_path)
    _no_spare(monkeypatch)
    env = {'TOFU_CONV_ID': 'conv-cli'}
    assert lane_cli.main(['new', 'feat/status'], cwd=repo, environ=env) == 0
    capsys.readouterr()

    assert lane_cli.main(['status'], cwd=repo, environ=env) == 0
    output = capsys.readouterr().out
    assert 'workspace: lane feat/status' in output
    assert str(repo) in output
