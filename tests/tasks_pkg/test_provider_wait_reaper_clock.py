"""A provider 429 wait and a true no-progress worker under one injected clock.

Companion to ``tests/llm_dispatch/test_provider_quota_wait.py``'s 429+reset
test, which proves the SAME dispatch resumes at the provider's deadline. These
reaper-level specifications pin the two liveness verdicts at the same instant:

* a live ``_providerWait`` marker whose reset is three hours out keeps the
  worker out of ``worker_lost`` even after the ordinary no-progress bound;
* the identical silence without that marker is still force-failed.

The clock is injected into ``manager._maintenance`` only; no wall-clock sleep,
thread or provider is involved. Both clocks are aged on the task itself, so
the pair differs only in the provider-wait evidence.
"""

import threading

import pytest

pytestmark = pytest.mark.unit


@pytest.fixture()
def clock(monkeypatch):
    """One writable wall clock for the reaper; markers use its instants."""
    from types import SimpleNamespace
    from lib.tasks_pkg.manager import _maintenance

    now = [1_700_000_000.0]
    monkeypatch.setenv('TOFU_STUCK_TASK_MAX_SILENT_SECS', '1800')
    monkeypatch.setattr(_maintenance, 'time',
                        SimpleNamespace(time=lambda: now[0]), raising=True)
    return now


@pytest.fixture()
def reaper_tasks(monkeypatch):
    """A registry holding only this test's tasks, with terminal writes stubbed."""
    from lib.tasks_pkg.manager import _maintenance
    from tests.support.chat_tasks import isolated_reaper_registry

    tasks = isolated_reaper_registry(monkeypatch)
    monkeypatch.setattr(_maintenance, '_finalize_reaped_stuck_task',
                        lambda _task: None, raising=True)
    return tasks


def _task(task_id, now, **fields):
    task = {
        'id': task_id,
        'convId': 'cv-' + task_id,
        'status': 'running',
        'aborted': False,
        'content': 'ok',
        'thinking': '',
        'events': [{'type': 'delta', 'seq': 0}],
        'events_lock': threading.Lock(),
        'config': {'model': 'aws.claude-opus-4.8'},
        'created_at': now,
        '_t_last_event': now,
        '_dispatch_heartbeat': now,
        '_activeWorkerCount': 0,
        '_workerFinishedAt': now,
        'updated_at': now,
    }
    task.update(fields)
    return task


def test_live_provider_wait_survives_the_no_progress_threshold(
        clock, reaper_tasks):
    """3-hour reset: cross 1800 s of silence without losing the worker."""
    from lib.tasks_pkg.manager import reap_stuck_running_tasks
    from lib.tasks_pkg.provider_wait import (
        PROVIDER_WAIT_KEY, provider_wait_snapshot,
    )

    now = clock[0]
    task = _task(
        'provider-wait-clock-1', now,
        _activeWorkerCount=1,
        _workerFinishedAt=None,
        **{PROVIDER_WAIT_KEY: {
            'reason': 'quota',
            'model': 'qwen-plus',
            'provider': 'fake-provider',
            'since': now,
            'until': now + 3 * 3600,
            'action': 'recharge',
            'action_hint': 'top up the provider plan',
        }})
    reaper_tasks[task['id']] = task

    # The clock crosses the ordinary no-progress bound. Without the wait
    # evidence this exact task is wedged; with it, the worker is waiting.
    clock[0] += 1900
    from lib.tasks_pkg.liveness import judge
    unwaited = dict(task)
    unwaited.pop(PROVIDER_WAIT_KEY, None)
    assert judge(unwaited, clock[0], 1800).state == 'wedged'

    assert reap_stuck_running_tasks() == 0
    assert task['status'] == 'running' and task['aborted'] is False
    assert task.get('error') is None and '_abort_reason' not in task
    # The sweep stamps the observed wait so the next silence starts at its end.
    assert task['_livenessExplainedAt'] == clock[0]

    snapshot = provider_wait_snapshot(task, clock[0])
    assert snapshot['reason'] == 'quota'
    assert snapshot['model'] == 'qwen-plus'
    assert snapshot['until'] == now + 3 * 3600
    assert 8800 < snapshot['secondsRemaining'] <= 9000
    assert snapshot['requiresUserAction'] is True


def test_same_silence_without_a_provider_wait_is_still_reaped(
        clock, reaper_tasks):
    """Matched control: a dead worker with no wait evidence still fails."""
    from lib.tasks_pkg.manager import reap_stuck_running_tasks

    now = clock[0]
    task = _task('true-wedge-clock-1', now)
    reaper_tasks[task['id']] = task

    clock[0] += 1900
    assert reap_stuck_running_tasks() == 1
    assert task['status'] == 'error'
    assert task['aborted'] is True
    assert task['_abort_reason'] == 'stuck_no_progress'
    assert task['error']['kind'] == 'worker_lost'
    assert 'no progress' in task['error']['detail']
