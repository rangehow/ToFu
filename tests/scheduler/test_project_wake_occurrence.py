"""One project-wake occurrence keeps one command identity across retries.

The scheduler retries a failed occurrence on later ticks (claims are allowed
again after ``DUE_CLAIM_INTERVAL_SECONDS``). The wake's command id must name
the occurrence — the cron slot — not the retry's wall-clock minute: only then
does the conversation command service replay the first Turn instead of opening
another one. The next cron point is a new occurrence and wakes anew.
"""
from __future__ import annotations

from datetime import datetime
import json

import pytest

pytestmark = pytest.mark.unit

SCHEDULE = '7,37 * * * *'
COORDINATOR = 'coordinator-project'
GRANT = {
    'version': 1,
    'scope': 'project',
    'projectPath': '/work/project',
    'coordinatorId': COORDINATOR,
    'bindingRevision': 1,
    'creator': {'role': 'coordinator', 'conversationId': 'lead-conversation'},
    'reason': 'Resume stalled Workers.',
}


def _task(occurrence: str | None = None, *, schedule: str = SCHEDULE) -> dict:
    task = {
        'id': 'wake-1',
        'user_id': 7,
        'task_type': 'project_wake',
        'schedule': schedule,
        'command': json.dumps(GRANT),
    }
    if occurrence is not None:
        task['_occurrence'] = occurrence
    return task


class _Bindings:
    def read(self, project):
        return {'availability': 'available', 'conversationId': COORDINATOR,
                'revision': GRANT['bindingRevision']}


class _Dispatcher:
    def __init__(self):
        self.command_ids: list[str] = []

    def __call__(self, conversation_id, message, tools, **kwargs):
        self.command_ids.append(kwargs['command_id'])
        return type('Dispatch', (), {'disposition': 'started'})()


def _wake(task, dispatcher):
    from lib.scheduler.project_wake import run_project_wake
    return run_project_wake(task, bindings=_Bindings(),
                            dispatch=dispatcher)


def test_occurrence_prefers_the_slot_the_scheduler_attached():
    from lib.scheduler.project_wake import _occurrence

    assert _occurrence(_task('2026-12-01T23:07')) == '2026-12-01T23:07'
    assert _occurrence(_task('manual:2026-12-01T23:09:30')) == (
        'manual:2026-12-01T23:09:30')


def test_occurrence_falls_back_to_the_cron_slot(monkeypatch):
    from lib.scheduler import project_wake

    class _Clock:
        @staticmethod
        def now():
            return datetime(2026, 12, 1, 23, 9)

    monkeypatch.setattr(project_wake, 'datetime', _Clock)
    assert project_wake._occurrence(_task()) == '2026-12-01T23:07'


def test_once_schedule_is_its_own_occurrence_without_an_attached_slot(monkeypatch):
    from lib.scheduler import project_wake

    class _Clock:
        @staticmethod
        def now():
            return datetime(2026, 12, 1, 23, 31)

    monkeypatch.setattr(project_wake, 'datetime', _Clock)
    schedule = 'once:2026-12-01 23:30'
    assert project_wake._occurrence(_task(schedule=schedule)) == schedule


def test_retries_of_one_occurrence_reuse_one_command_id():
    dispatcher = _Dispatcher()
    for _ in range(3):
        ok, result = _wake(_task('2026-12-01T23:07'), dispatcher)
        assert ok is True and result == f'Woke {COORDINATOR} (started).'

    assert len(dispatcher.command_ids) == 3
    assert len(set(dispatcher.command_ids)) == 1


def test_the_next_occurrence_gets_its_own_command_id():
    dispatcher = _Dispatcher()
    assert _wake(_task('2026-12-01T23:07'), dispatcher)[0] is True
    assert _wake(_task('2026-12-01T23:37'), dispatcher)[0] is True

    assert len(dispatcher.command_ids) == 2
    assert dispatcher.command_ids[0] != dispatcher.command_ids[1]
