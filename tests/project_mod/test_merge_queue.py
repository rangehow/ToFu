"""The durable lane merge queue: submit, retry conditions, repair routing, verification.

Every test builds its own repository and lane under ``tmp_path``. The queue's
global repository registry is redirected there too, so no test reads or writes
the running instance's data root.
"""
from __future__ import annotations

import os
from pathlib import Path
import subprocess
import sys
from types import SimpleNamespace

import pytest

from lib.project_mod import branch_landing, lanes, merge_queue, workspace_binding

pytestmark = pytest.mark.unit


def git(cwd, *args: str) -> str:
    environment = {key: value for key, value in os.environ.items()
                   if not key.startswith('GIT_')}
    result = subprocess.run(['git', '-C', str(cwd), *args], env=environment,
                            text=True, capture_output=True, timeout=60)
    assert result.returncode == 0, (args, result.stderr)
    return result.stdout


def rev(cwd, revision: str = 'HEAD') -> str:
    return git(cwd, 'rev-parse', revision).strip()


def commit_all(checkout: Path, message: str) -> str:
    git(checkout, 'add', '-A')
    git(checkout, 'commit', '-qm', message)
    return rev(checkout)


@pytest.fixture(autouse=True)
def isolated_queue(tmp_path: Path, monkeypatch):
    monkeypatch.setenv('HOME', str(tmp_path / 'home'))
    monkeypatch.setenv('TOFU_LOCAL_DIR', str(tmp_path / 'local'))
    monkeypatch.setattr(merge_queue, '_registry_path',
                        lambda: tmp_path / 'registry' / 'repos.json')


@pytest.fixture()
def shared(tmp_path: Path) -> Path:
    repo = tmp_path / 'shared'
    repo.mkdir()
    git(repo, 'init', '-q', '-b', 'main')
    git(repo, 'config', 'user.name', 'Queue')
    git(repo, 'config', 'user.email', 'queue@example.invalid')
    (repo / 'notes.txt').write_text('base line\n')
    git(repo, 'add', '-A')
    git(repo, 'commit', '-qm', 'base')
    return repo


@pytest.fixture()
def lane(shared: Path):
    checkout, _recycled = lanes.create_lane(shared, 'feature')
    return checkout


def test_a_queued_lane_lands_and_its_checkout_is_retired(shared, lane):
    (lane / 'notes.txt').write_text('landed from the lane\n')
    commit_all(lane, 'lane work')

    record = merge_queue.submit(shared, 'feature')
    assert record.state == 'queued' and record.source_tip == rev(shared, 'feature')

    report = merge_queue.drain(shared)

    assert report['processed'] == ['feature']
    assert git(shared, 'show', 'HEAD:notes.txt') == 'landed from the lane\n'
    assert merge_queue.records(shared) == []
    assert git(shared, 'branch', '--list', 'feature') == ''
    assert not lane.exists()


def test_a_dirty_lane_is_checkpointed_before_it_lands(shared, lane):
    """Uncommitted lane work used to be invisible to ``git_land``."""
    (lane / 'notes.txt').write_text('never committed\n')

    result = branch_landing.land('feature', cwd=shared, verify=False,
                                 submit_on_refusal=True)

    assert result['status'] == 'landed'
    assert git(shared, 'show', 'HEAD:notes.txt') == 'never committed\n'


def test_a_clean_landing_clears_a_previous_queue_intent(shared, lane):
    (lane / 'notes.txt').write_text('first version\n')
    commit_all(lane, 'first')
    assert merge_queue.submit(shared, 'feature').state == 'queued'

    result = branch_landing.land('feature', cwd=shared, verify=False,
                                 submit_on_refusal=True)

    assert result['status'] == 'landed'
    assert merge_queue.records(shared) == []


def _conflict_lander(calls: list[str]):
    def land(repo, branch):
        calls.append(branch)
        return {'status': 'refused',
                'reason': 'the branch conflicts with the current branch',
                'paths': ['notes.txt']}
    return land


def test_a_conflict_is_held_once_per_input_and_never_relands_unchanged(
        shared, lane, monkeypatch):
    (lane / 'notes.txt').write_text('branch version\n')
    commit_all(lane, 'branch side')
    (shared / 'notes.txt').write_text('shared version\n')
    git(shared, 'commit', '-qam', 'shared side')
    merge_queue.submit(shared, 'feature')
    calls: list[str] = []
    monkeypatch.setattr(merge_queue, '_LANDER', _conflict_lander(calls))

    merge_queue.drain(shared)

    record = merge_queue.branch_state(shared, 'feature')
    assert record is not None
    assert record.state == 'blocked' and record.reason == 'conflict'
    assert record.paths == ('notes.txt',)
    assert record.repair['disposition'] == 'owner_unavailable'
    assert calls == ['feature']

    # Same trunk and branch: the expensive attempt and its repair are not repeated.
    merge_queue.drain(shared)
    assert calls == ['feature']

    # A branch commit is a new input; the queue retries.
    (lane / 'extra.txt').write_text('new work\n')
    commit_all(lane, 'branch moved')
    merge_queue.drain(shared)
    assert calls == ['feature', 'feature']


def test_a_regressed_merged_result_is_held_for_repair(shared, lane, monkeypatch):
    (lane / 'notes.txt').write_text('branch version\n')
    commit_all(lane, 'branch side')
    merge_queue.submit(shared, 'feature')
    monkeypatch.setattr(merge_queue, '_LANDER', lambda repo, branch: {
        'status': 'refused',
        'reason': 'the merged result regressed tests',
        'paths': ['tests/test_calc.py::test_add'],
        'verification': {'status': 'regressed',
                         'regressions': ['tests/test_calc.py::test_add']},
    })

    merge_queue.drain(shared)

    record = merge_queue.branch_state(shared, 'feature')
    assert record is not None
    assert record.state == 'blocked' and record.reason == 'verification'
    text = merge_queue._repair_text(record.as_dict(), 'main')
    assert 'tests/test_calc.py::test_add' in text
    assert 'Fix the branch' in text


def test_repair_is_one_nonhuman_turn_for_the_lane_owner(shared, lane, monkeypatch):
    (lane / 'notes.txt').write_text('branch version\n')
    commit_all(lane, 'branch side')
    (shared / 'notes.txt').write_text('shared version\n')
    git(shared, 'commit', '-qam', 'shared side')
    workspace_binding.write_binding(shared, 'conv-1', lane, 'feature', user_id=7)
    merge_queue.submit(shared, 'feature')
    monkeypatch.setattr(merge_queue, '_LANDER', _conflict_lander([]))

    sent: dict = {}

    def dispatch(conversation_id, message, tools, **kwargs):
        sent.update(conversation_id=conversation_id, message=message,
                    tools=tools, **kwargs)
        return SimpleNamespace(disposition='started')

    import lib.scheduler.conversation_dispatch as conversation_dispatch
    monkeypatch.setattr(conversation_dispatch, 'dispatch_scheduled_turn', dispatch)

    merge_queue.drain(shared)

    assert sent['conversation_id'] == 'conv-1'
    assert sent['user_id'] == 7 and sent['inject_mode'] == 'queue'
    assert sent['message']['_initiator'] == 'operator'
    assert sent['message']['origin']['source'] == 'merge_queue'
    assert 'feature' in sent['message']['content']
    assert 'notes.txt' in sent['message']['content']
    assert 'git merge main' in sent['message']['content']
    record = merge_queue.branch_state(shared, 'feature')
    assert record is not None and record.repair['disposition'] == 'started'


def test_a_newer_submission_survives_the_older_landing_cleanup(shared, lane):
    (lane / 'notes.txt').write_text('first\n')
    first = commit_all(lane, 'first')
    merge_queue.submit(shared, 'feature', source_tip=first)
    (lane / 'notes.txt').write_text('second\n')
    second = commit_all(lane, 'second')
    merge_queue.submit(shared, 'feature', source_tip=second)

    assert merge_queue.clear(shared, 'feature', through=first) is False
    current = merge_queue.branch_state(shared, 'feature')
    assert current is not None and current.source_tip == second

    assert merge_queue.clear(shared, 'feature', through=second) is True
    assert merge_queue.records(shared) == []


def test_checkout_busy_waits_for_the_refused_bytes_to_change(shared, lane, monkeypatch):
    (lane / 'notes.txt').write_text('branch\n')
    commit_all(lane, 'branch')
    (shared / 'notes.txt').write_text('shared uncommitted\n')
    merge_queue.submit(shared, 'feature')
    calls: list[str] = []

    def busy(repo, branch):
        calls.append(branch)
        return {'status': 'refused',
                'reason': 'the checkout has uncommitted work this landing would overwrite',
                'paths': ['notes.txt: the branch and uncommitted edits change the same lines']}

    monkeypatch.setattr(merge_queue, '_LANDER', busy)

    merge_queue.drain(shared)
    record = merge_queue.branch_state(shared, 'feature')
    assert record is not None and record.state == 'blocked' and record.reason == 'checkout_busy'
    merge_queue.drain(shared)
    assert calls == ['feature']

    (shared / 'notes.txt').write_text('shared changed again\n')
    merge_queue.drain(shared)
    assert calls == ['feature', 'feature']


def test_a_lander_exception_stays_durable_debt(shared, lane, monkeypatch):
    (lane / 'notes.txt').write_text('branch\n')
    commit_all(lane, 'branch')
    merge_queue.submit(shared, 'feature')

    def boom(repo, branch):
        raise RuntimeError('git died')

    monkeypatch.setattr(merge_queue, '_LANDER', boom)
    merge_queue.drain(shared)  # never raises out of the driver

    record = merge_queue.branch_state(shared, 'feature')
    assert record is not None and record.state == 'queued' and record.reason == 'error'
    assert 'git died' in record.error and record.attempts == 1


def test_resume_due_lands_a_registered_intent(shared, lane, monkeypatch):
    (lane / 'notes.txt').write_text('background landing\n')
    commit_all(lane, 'lane work')
    merge_queue.submit(shared, 'feature')
    assert merge_queue.resume_due() is True
    assert merge_queue.stop(10.0) is True

    assert git(shared, 'show', 'HEAD:notes.txt') == 'background landing\n'
    assert merge_queue.records(shared) == []


def test_lane_list_and_queue_show_the_landing_state(shared, lane, capsys):
    (lane / 'notes.txt').write_text('queued work\n')
    commit_all(lane, 'lane work')
    merge_queue.submit(shared, 'feature')

    from lib.project_mod import lane_cli
    assert lane_cli.main(['queue'], cwd=shared, environ={}) == 0
    printed = capsys.readouterr().out
    assert 'queued' in printed and 'feature' in printed

    assert lane_cli.main(['list'], cwd=shared, environ={}) == 0
    printed = capsys.readouterr().out
    assert 'landing=queued' in printed
