"""Automatic retirement of lanes whose work is already on trunk.

A merged lane's checkout is recycled and its branch deleted. Uncommitted bytes
are captured at the WIP ref first; unmerged saved work keeps its branch/ref and
stays visible in ``lane.py list`` so it can be restored, never silently lost.
"""
from __future__ import annotations

import shutil
import subprocess
import uuid
from pathlib import Path

import pytest

from lib.project_mod import lane_cli, lanes, workspace_binding as records

pytestmark = pytest.mark.unit


def _git(repo: Path, *args: str) -> subprocess.CompletedProcess:
    return subprocess.run(['git', *args], cwd=repo, check=True, capture_output=True,
                          text=True)


def _repo(tmp_path: Path) -> Path:
    if not shutil.which('git'):
        pytest.skip('git binary not available')
    repo = tmp_path / 'repo'
    repo.mkdir()

    def git(*args: str) -> None:
        _git(repo, *args)

    git('init', '-q')
    git('config', 'user.email', 't@t')
    git('config', 'user.name', 't')
    (repo / 'README').write_text('x\n', encoding='utf-8')
    git('add', 'README')
    git('commit', '-qm', 'init')
    return repo


def _branch_exists(repo: Path, branch: str) -> bool:
    return bool(lanes._branch_tip(lanes.repository(repo), branch))


def _wip(repo: Path, branch: str) -> str:
    return subprocess.run(
        ['git', 'rev-parse', '--verify', '--quiet', f'refs/tofu/lanes/{branch}'],
        cwd=repo, capture_output=True, text=True).stdout.strip()


def test_merged_clean_lane_is_recycled_and_binding_cleared(tmp_path):
    repo = _repo(tmp_path)
    lane, _ = lanes.create_lane(repo, 'feat/merged')
    (lane / 'merged.txt').write_text('m\n', encoding='utf-8')
    _git(lane, 'add', 'merged.txt')
    _git(lane, 'commit', '-qm', 'merged work')
    _git(repo, 'merge', '--no-ff', '-qm', 'merge feat/merged', 'feat/merged')
    records.write_binding(repo, 'conv-merged', lane, 'feat/merged')

    result = lanes.cleanup_merged_lanes(repo, force=True)

    assert [item['branch'] for item in result['cleaned']] == ['feat/merged']
    assert not lane.exists()
    assert not _branch_exists(repo, 'feat/merged')
    assert records.read_binding(repo, 'conv-merged') is None


def test_retire_lane_releases_a_conversation_binding(tmp_path):
    repo = _repo(tmp_path)
    lane, _ = lanes.create_lane(repo, 'feat/release')
    records.write_binding(repo, 'conv-release', lane, 'feat/release')
    repository = lanes.repository(repo)
    tip = lanes._branch_tip(repository, 'feat/release')

    outcome = lanes.retire_lane(repository, lane, tip, release_bindings=True)

    assert outcome in ('spare', 'removed')
    assert not lane.exists()
    assert not records.record_path(repo, 'conv-release').exists()


def test_bound_merged_lane_waits_for_an_explicit_force(tmp_path):
    repo = _repo(tmp_path)
    lane, _ = lanes.create_lane(repo, 'feat/bound')
    (lane / 'bound.txt').write_text('b\n', encoding='utf-8')
    _git(lane, 'add', 'bound.txt')
    _git(lane, 'commit', '-qm', 'bound work')
    _git(repo, 'merge', '--no-ff', '-qm', 'merge bound', 'feat/bound')
    records.write_binding(repo, 'conv-bound', lane, 'feat/bound')

    automatic = lanes.cleanup_merged_lanes(repo)
    assert automatic['kept'][0]['reason'] == 'active-binding'
    assert lane.exists()

    forced = lanes.cleanup_merged_lanes(repo, force=True)
    assert forced['cleaned'][0]['branch'] == 'feat/bound'
    assert not lane.exists()


def test_a_synced_branch_whose_content_is_on_trunk_is_contained(tmp_path):
    """A forward-sync merge commit must not hide that nothing is left to land."""
    repo = _repo(tmp_path)
    lane, _ = lanes.create_lane(repo, 'feat/synced')
    (lane / 'feature.txt').write_text('same change\n', encoding='utf-8')
    _git(lane, 'add', 'feature.txt')
    _git(lane, 'commit', '-qm', 'feature work')
    work = _git(lane, 'rev-parse', 'HEAD').stdout.strip()
    (repo / 'other.txt').write_text('shared advance\n', encoding='utf-8')
    _git(repo, 'add', 'other.txt')
    _git(repo, 'commit', '-qm', 'shared advance')
    trunk = lanes._trunk(lanes.repository(repo)).removeprefix('refs/heads/')
    _git(lane, 'merge', '-q', '--no-edit', trunk)
    _git(repo, 'cherry-pick', work)

    assert lanes._branch_contained(lanes.repository(repo), f'refs/heads/{trunk}',
                                   'feat/synced') == (True, 0)
    result = lanes.cleanup_merged_lanes(repo)
    assert [item['branch'] for item in result['cleaned']] == ['feat/synced']
    assert not _branch_exists(repo, 'feat/synced')


def test_retiring_two_lanes_keeps_one_warm_spare(tmp_path):
    repo = _repo(tmp_path)
    lanes_to_clean = []
    for branch, name in (('feat/one', 'one.txt'), ('feat/two', 'two.txt')):
        lane, _ = lanes.create_lane(repo, branch)
        (lane / name).write_text(name, encoding='utf-8')
        _git(lane, 'add', name)
        _git(lane, 'commit', '-qm', branch)
        _git(repo, 'merge', '--no-ff', '-qm', f'merge {branch}', branch)
        lanes_to_clean.append(lane)

    result = lanes.cleanup_merged_lanes(repo)

    assert len(result['cleaned']) == 2
    assert all(not lane.exists() for lane in lanes_to_clean)
    assert lanes.spare_count(lanes.repository(repo)) == 1


def test_unmerged_commits_keep_their_checkout(tmp_path):
    repo = _repo(tmp_path)
    lane, _ = lanes.create_lane(repo, 'feat/unlanded')
    (lane / 'unlanded.txt').write_text('u\n', encoding='utf-8')
    _git(lane, 'add', 'unlanded.txt')
    _git(lane, 'commit', '-qm', 'unlanded work')

    result = lanes.cleanup_merged_lanes(repo)

    assert lane.exists()
    assert _branch_exists(repo, 'feat/unlanded')
    assert result['kept'][0]['reason'] == 'unmerged-commits'
    assert result['kept'][0]['ahead'] == 1


def test_merged_branch_with_unmerged_work_saves_wip_and_keeps_checkout(tmp_path):
    repo = _repo(tmp_path)
    lane, _ = lanes.create_lane(repo, 'feat/wip')
    (lane / 'wip.txt').write_text('saved\n', encoding='utf-8')

    automatic = lanes.cleanup_merged_lanes(repo)

    assert lane.exists()
    assert _branch_exists(repo, 'feat/wip')
    assert _wip(repo, 'feat/wip')
    assert automatic['saved'][0]['reason'] == 'unmerged-working-tree'
    assert automatic['saved'][0]['kept'] is True

    forced = lanes.cleanup_merged_lanes(repo, force=True)

    assert not lane.exists()
    assert _branch_exists(repo, 'feat/wip')
    assert _wip(repo, 'feat/wip')
    assert forced['saved'][0]['reason'] == 'unmerged-working-tree'
    listed = lanes.list_lanes(repo)
    row = next(item for item in listed if item['branch'] == 'feat/wip')
    assert row['checkout'] == ''
    assert row['savedWork']

    restored, outcome = lanes.restore_lane(repo, 'feat/wip')
    assert 'saved uncommitted work' in outcome
    assert (restored / 'wip.txt').read_text(encoding='utf-8') == 'saved\n'


def test_wip_already_on_trunk_is_dropped(tmp_path):
    repo = _repo(tmp_path)
    lane, _ = lanes.create_lane(repo, 'feat/wipmerged')
    (lane / 'same.txt').write_text('already landed\n', encoding='utf-8')
    wip = lanes.save_wip(lane)
    assert wip
    (repo / 'same.txt').write_text('already landed\n', encoding='utf-8')
    _git(repo, 'add', 'same.txt')
    _git(repo, 'commit', '-qm', 'apply the saved change')

    result = lanes.cleanup_merged_lanes(repo, force=True)

    assert not lane.exists()
    assert not _branch_exists(repo, 'feat/wipmerged')
    assert not _wip(repo, 'feat/wipmerged')
    assert result['cleaned'][0]['branch'] == 'feat/wipmerged'


def test_wip_only_branch_is_recovered_after_cleanup(tmp_path):
    repo = _repo(tmp_path)
    lane, _ = lanes.create_lane(repo, 'feat/recover')
    (lane / 'recover.txt').write_text('keep me\n', encoding='utf-8')
    assert lanes.cleanup_merged_lanes(repo, force=True)['saved']
    _git(repo, 'branch', '-D', 'feat/recover')
    assert not _branch_exists(repo, 'feat/recover')

    restored, outcome = lanes.restore_lane(repo, 'feat/recover')

    assert 'recovered the branch' in outcome
    assert (restored / 'recover.txt').read_text(encoding='utf-8') == 'keep me\n'


def test_dry_run_changes_nothing(tmp_path):
    repo = _repo(tmp_path)
    lane, _ = lanes.create_lane(repo, 'feat/dry')
    (lane / 'dry.txt').write_text('d\n', encoding='utf-8')
    _git(lane, 'add', 'dry.txt')
    _git(lane, 'commit', '-qm', 'dry work')
    _git(repo, 'merge', '--no-ff', '-qm', 'merge dry', 'feat/dry')

    result = lanes.cleanup_merged_lanes(repo, dry_run=True)

    assert result['cleaned'][0]['outcome'] == 'would-clean'
    assert lane.exists()
    assert _branch_exists(repo, 'feat/dry')


def test_the_current_checkout_is_never_swept(tmp_path, monkeypatch):
    repo = _repo(tmp_path)
    lane, _ = lanes.create_lane(repo, 'feat/cwd')
    (lane / 'cwd.txt').write_text('still editing\n', encoding='utf-8')
    monkeypatch.chdir(lane)

    result = lanes.cleanup_merged_lanes(repo)

    assert result['kept'][0]['reason'] == 'current-checkout'
    assert lane.exists()
    assert (lane / 'cwd.txt').read_text(encoding='utf-8') == 'still editing\n'


def test_new_lane_sweeps_the_same_conversation_old_merged_lane(tmp_path, monkeypatch, capsys):
    repo = _repo(tmp_path)
    lane, _ = lanes.create_lane(repo, 'feat/old')
    (lane / 'old.txt').write_text('old\n', encoding='utf-8')
    _git(lane, 'add', 'old.txt')
    _git(lane, 'commit', '-qm', 'old work')
    _git(repo, 'merge', '--no-ff', '-qm', 'merge old', 'feat/old')
    records.write_binding(repo, 'conv-new', lane, 'feat/old')
    monkeypatch.setattr(lanes, 'ensure_next_spare', lambda *args, **kwargs: True)

    assert lane_cli.main(['new', 'feat/new'], cwd=repo,
                         environ={'TOFU_CONV_ID': 'conv-new'}) == 0

    assert not lane.exists()
    assert not _branch_exists(repo, 'feat/old')
    binding = records.read_binding(repo, 'conv-new')
    assert binding is not None and binding.branch == 'feat/new'


def test_cli_cleanup_reports_and_list_shows_saved_work(tmp_path, capsys):
    repo = _repo(tmp_path)
    lane, _ = lanes.create_lane(repo, 'feat/cli')
    (lane / 'cli.txt').write_text('c\n', encoding='utf-8')
    lanes.save_wip(lane)

    assert lane_cli.main(['cleanup', '--force', '--json'], cwd=repo, environ={}) == 0
    import json
    report = json.loads(capsys.readouterr().out)
    assert report['saved'][0]['branch'] == 'feat/cli'

    assert lane_cli.main(['list'], cwd=repo, environ={}) == 0
    output = capsys.readouterr().out
    assert 'feat/cli' in output
    assert 'saved only' in output
