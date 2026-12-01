"""One Watchdog review occurrence keeps one command identity across retries.

A failed scheduled occurrence is retried on later ticks. Its command id must
name the occurrence (the cron slot), not the retry's wall-clock minute: only
then does the conversation command service replay the first Turn instead of
opening another one.
"""
from __future__ import annotations

from datetime import datetime

import pytest

pytestmark = pytest.mark.unit


SCHEDULE = '7,37 * * * *'
RETRY_MINUTES = (8, 9, 10)


def test_scheduled_occurrence_reuses_one_cron_slot_across_retries():
    from lib.scheduler.cron import scheduled_occurrence

    occurrences = {
        scheduled_occurrence(SCHEDULE, datetime(2026, 12, 1, 23, minute))
        for minute in RETRY_MINUTES
    }
    assert occurrences == {'2026-12-01T23:07'}


def test_scheduled_occurrence_changes_at_the_next_cron_point():
    from lib.scheduler.cron import scheduled_occurrence

    assert scheduled_occurrence(
        SCHEDULE, datetime(2026, 12, 1, 23, 36, 59)) == '2026-12-01T23:07'
    assert scheduled_occurrence(
        SCHEDULE, datetime(2026, 12, 1, 23, 37, 0)) == '2026-12-01T23:37'


def test_previous_cron_run_handles_day_boundaries_and_daily_schedules():
    from lib.scheduler.cron import previous_cron_run

    assert previous_cron_run(
        '0 9 * * *', datetime(2026, 12, 1, 9, 5)) == datetime(2026, 12, 1, 9, 0)
    assert previous_cron_run(
        '0 9 * * *', datetime(2026, 12, 1, 8, 59)) == datetime(2026, 11, 30, 9, 0)
    assert previous_cron_run(
        '0 0 31 2 *', datetime(2026, 1, 1)) is None


def test_once_schedule_is_its_own_single_occurrence():
    from lib.scheduler.cron import scheduled_occurrence

    schedule = 'once:2026-12-01 23:30'
    assert scheduled_occurrence(schedule, datetime(2026, 12, 1, 23, 31)) == schedule


class _Recorder:
    def __init__(self, occurrence: str):
        self.occurrence = occurrence
        self.wakes: list[dict] = []

    def task(self, **overrides):
        task = {
            'id': 'review-task',
            'user_id': 7,
            'system_key': 'router-watchdog-review',
            'schedule': SCHEDULE,
            '_occurrence': self.occurrence,
        }
        task.update(overrides)
        return task


@pytest.fixture
def review_seams(monkeypatch):
    from lib.router.watchdog import (
        binding, compute_patrol, heartbeat, quota, review, signals, snapshot,
    )

    monkeypatch.setattr(review, 'require_user_id', lambda user_id, **kw: int(user_id))
    monkeypatch.setattr(
        binding, 'router_watchdog',
        lambda owner, create=False: {'availability': 'available',
                                     'conversationId': 'watchdog-conv'})
    monkeypatch.setattr(compute_patrol, 'ingest_compute_patrols', lambda owner: None)
    monkeypatch.setattr(quota, 'settle_quota_alerts', lambda owner: None)
    monkeypatch.setattr(
        snapshot, 'health_snapshot',
        lambda owner, after_id=None: {'counts': {'open_signals': 1},
                                      'next_cursor': None})
    monkeypatch.setattr(snapshot, 'needs_review', lambda page: page.get('counts', {}))
    monkeypatch.setattr(heartbeat, 'record_review', lambda owner, schedule: None)

    wakes: list[dict] = []

    def wake(owner, watchdog, *, content, command_id, initiator, origin=None,
             dispatch=None):
        wakes.append({'content': content, 'command_id': command_id})
        return 'started'

    monkeypatch.setattr(signals, 'wake_watchdog', wake)
    return review, wakes


def test_review_retries_in_three_minutes_keep_one_command_id(review_seams):
    review, wakes = review_seams
    recorder = _Recorder('2026-12-01T23:07')

    for _ in RETRY_MINUTES:
        assert review._python_run_scheduled_review(recorder.task())[0] is True

    assert len(wakes) == len(RETRY_MINUTES)
    assert {wake['command_id'] for wake in wakes} == {wakes[0]['command_id']}


def test_review_next_occurrence_gets_a_new_command_id(review_seams):
    review, wakes = review_seams

    review._python_run_scheduled_review(_Recorder('2026-12-01T23:07').task())
    review._python_run_scheduled_review(_Recorder('2026-12-01T23:37').task())

    assert len(wakes) == 2
    assert wakes[0]['command_id'] != wakes[1]['command_id']


def test_review_occurrence_attached_by_the_scheduler_wins(review_seams):
    review, _wakes = review_seams
    task = _Recorder('2026-12-01T23:07').task(schedule='* * * * *')
    assert review._review_occurrence(task) == '2026-12-01T23:07'
