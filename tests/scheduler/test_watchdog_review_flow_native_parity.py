"""Native watchdog-review flow matches the Python handler oracle."""
from __future__ import annotations

import pytest

from lib.router.watchdog import review

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(review._native is None,
                       reason='native scheduler extension absent'),
]

TASK = {'id': 'review-task', 'user_id': 7,
        'system_key': review.REVIEW_SYSTEM_KEY,
        'schedule': '0 * * * *'}
WATCHDOG = {'availability': 'available', 'conversationId': 'watchdog-conv'}


class Recorder:
    def __init__(self, pages=None, disposition='started'):
        self.pages = list(pages or [])
        self.disposition = disposition
        self.reads = []
        self.records = []
        self.wakes = []
        self.ingests = []
        self.settles = []

    def deps(self):
        return {
            'owner': lambda: 7,
            'watchdog_read': lambda owner: WATCHDOG,
            'ingest_patrols': lambda owner: self.ingests.append(owner),
            'settle_quota': lambda owner: self.settles.append(owner),
            'read_page': self.read_page,
            'record_review': lambda owner, schedule: self.records.append(
                (owner, schedule)),
            'wake': self.wake,
            'occurrence': lambda: '2026-11-30T09:00',
            'owner_wide_counts': review._OWNER_WIDE_COUNTS,
            'review_system_key': review.REVIEW_SYSTEM_KEY,
            'default_schedule': review.DEFAULT_REVIEW_SCHEDULE,
        }

    def read_page(self, cursor):
        self.reads.append(cursor)
        return self.pages.pop(0) if self.pages else {
            'counts': {}, 'next_cursor': None}

    def wake(self, content, command_id):
        self.wakes.append((content, command_id))
        return self.disposition


def _page(counts, next_cursor=None):
    return {'counts': counts, 'next_cursor': next_cursor}


def test_unavailable_watchdog_fails_before_any_work():
    recorder = Recorder()
    deps = recorder.deps()
    deps['watchdog_read'] = lambda owner: {'availability': 'missing'}
    result = review._native.run_scheduled_review_task(TASK, deps)
    assert result == (
        False,
        'The Watchdog conversation is unavailable; open the main coordinator '
        'to restore it.')
    assert recorder.reads == [] and recorder.wakes == []


def test_periodic_review_with_no_faults_records_and_skips_wake():
    recorder = Recorder([_page({})])
    result = review._native.run_scheduled_review_task(TASK, recorder.deps())
    assert result == (
        True,
        'Nothing to review: no stalled lead, open signal, outbox item or '
        'channel fault.')
    assert recorder.records == [(7, '0 * * * *')]
    assert recorder.wakes == []
    assert recorder.ingests == [7] and recorder.settles == [7]


def test_nonperiodic_recheck_wakes_even_when_empty():
    recorder = Recorder([_page({})])
    task = {**TASK, 'system_key': 'watchdog-recheck', 'command': 'because'}
    result = review._native.run_scheduled_review_task(task, recorder.deps())
    assert result == (True, 'Watchdog woken (started); ')
    assert recorder.records == []
    assert len(recorder.wakes) == 1
    assert 'You armed this re-check. Reason:\nbecause' in recorder.wakes[0][0]


def test_paging_skips_owner_wide_counts_after_the_first_page():
    recorder = Recorder([
        _page({'open_signals': 2, 'stalled_leads': 1}, 'cursor-2'),
        _page({'open_signals': 5, 'stalled_leads': 3}, None),
    ])
    result = review._native.run_scheduled_review_task(TASK, recorder.deps())
    assert result == (
        True,
        'Watchdog woken (started); open_signals=2, stalled_leads=4')
    assert recorder.reads == [None, 'cursor-2']
    assert recorder.records == [(7, '0 * * * *')]
    assert 'open signals=2, stalled leads=4' in recorder.wakes[0][0]


def test_failed_disposition_still_records_the_review():
    recorder = Recorder([_page({'open_signals': 1})], disposition='failed')
    result = review._native.run_scheduled_review_task(TASK, recorder.deps())
    assert result == (False, 'Watchdog woken (failed); open_signals=1')
    assert recorder.records == [(7, '0 * * * *')]


def test_command_id_is_deterministic():
    recorder = Recorder([_page({'open_signals': 1})])
    review._native.run_scheduled_review_task(TASK, recorder.deps())
    content, command_id = recorder.wakes[0]
    assert command_id.startswith('router-watchdog-review:')
    assert len(command_id.rsplit(':', 1)[1]) == 64


def test_command_id_follows_the_occurrence_dependency():
    same = []
    for _ in range(2):
        recorder = Recorder([_page({'open_signals': 1})])
        review._native.run_scheduled_review_task(TASK, recorder.deps())
        same.append(recorder.wakes[0][1])
    assert same[0] == same[1]

    recorder = Recorder([_page({'open_signals': 1})])
    deps = recorder.deps()
    deps['occurrence'] = lambda: '2026-11-30T09:30'
    review._native.run_scheduled_review_task(TASK, deps)
    assert recorder.wakes[0][1] != same[0]


def test_command_id_matches_the_python_oracle_for_one_occurrence():
    import hashlib
    import json

    occurrence = '2026-11-30T09:00'
    expected = 'router-watchdog-review:' + hashlib.sha256(json.dumps(
        [7, 'review-task', occurrence], separators=(',', ':')).encode()).hexdigest()
    assert review._native.watchdog_review_command_id(
        7, 'review-task', occurrence) == expected


def test_native_wrapper_matches_python_handler(monkeypatch):
    from lib.router.watchdog import binding, compute_patrol, heartbeat, quota, signals, snapshot

    pages = [_page({'open_signals': 2, 'stalled_leads': 1}, 'c2'),
             _page({'open_signals': 5, 'stalled_leads': 3}, None)]
    monkeypatch.setattr(review, 'require_user_id', lambda user_id, **kw: int(user_id))
    monkeypatch.setattr(binding, 'router_watchdog',
                        lambda owner, create=False: WATCHDOG)
    monkeypatch.setattr(compute_patrol, 'ingest_compute_patrols', lambda owner: None)
    monkeypatch.setattr(quota, 'settle_quota_alerts', lambda owner: None)
    monkeypatch.setattr(snapshot, 'health_snapshot',
                        lambda owner, after_id=None: (
                            pages.pop(0) if pages else {'next_cursor': None}))
    monkeypatch.setattr(snapshot, 'needs_review', lambda page: page.get('counts', {}))
    records = []
    monkeypatch.setattr(heartbeat, 'record_review',
                        lambda owner, schedule: records.append((owner, schedule)))
    wakes = []
    monkeypatch.setattr(signals, 'wake_watchdog',
                        lambda *args, **kwargs: wakes.append(kwargs) or 'started')

    native = review.run_scheduled_review(dict(TASK))
    pages[:] = [_page({'open_signals': 2, 'stalled_leads': 1}, 'c2'),
                _page({'open_signals': 5, 'stalled_leads': 3}, None)]
    oracle = review._python_run_scheduled_review(dict(TASK))
    assert native == oracle
    assert records == [(7, '0 * * * *')] * 2
    assert len(wakes) == 2
    assert wakes[0]['content'] == wakes[1]['content']
