"""A re-check with unchanged evidence must not cost a Watchdog model turn.

Production measurement (2026-12-02, 5.25 h after-window): 85 Watchdog turns
(16.2/h) against a baseline of 1.36/h, while per-turn cost fell to $0.00827.
The log shows the driver: a 32-signal snapshot that never changes, and one
self-armed one-shot re-check every 6-10 minutes, each waking the model even
though it had judged the identical snapshot when it armed the re-check.

This suite drives the real ``run_scheduled_review`` entry point with a
recorded scheduler handler. It replays 24 re-check firings over the measured
5.25 h window, once with the old always-wake semantics and once with the
evidence gate, and asserts the gate removes only unchanged wakes: every
evidence change still reaches the handler.
"""
from __future__ import annotations

import pytest

from lib.router.watchdog import review

pytestmark = pytest.mark.unit

# Measured in the after-window; the gate changes turn count, not turn content.
COST_PER_ROUND = 0.00827
WINDOW_HOURS = 5.25
EVENTS = 24
CHANGES = {6: 'F6', 13: 'F13', 20: 'F20'}


class Recorder:
    def __init__(self):
        self.calls = []

    def run_scheduled_review_task(self, task, deps):
        self.calls.append(task)
        return True, 'woken'


def _task(*, fingerprint):
    task = {'id': 'watchdog-recheck-evidence', 'user_id': 7,
            'task_type': review.REVIEW_TASK_TYPE, 'command': 'check',
            'schedule': 'once:2030-01-01 12:10', 'enabled': True}
    if fingerprint is not None:
        task['tools_config'] = {review._EVIDENCE_KEY: {
            'fingerprint': fingerprint, 'idempotencyKey': 'k'}}
    return task


def _use_handler(monkeypatch):
    recorder = Recorder()
    monkeypatch.setattr(review, '_native', recorder)
    return recorder


def test_unchanged_recheck_returns_without_a_model_turn(monkeypatch):
    recorder = _use_handler(monkeypatch)
    monkeypatch.setattr(review, '_current_fingerprint', lambda owner: 'same')
    accepted, result = review.run_scheduled_review(_task(fingerprint='same'))
    assert accepted and 'No change since this re-check was armed' in result
    assert recorder.calls == []


def test_changed_recheck_reaches_the_handler(monkeypatch):
    recorder = _use_handler(monkeypatch)
    monkeypatch.setattr(review, '_current_fingerprint', lambda owner: 'new')
    task = _task(fingerprint='old')
    accepted, result = review.run_scheduled_review(task)
    assert accepted and result == 'woken'
    assert recorder.calls == [task]


def test_periodic_review_is_never_evidence_gated(monkeypatch):
    recorder = _use_handler(monkeypatch)
    monkeypatch.setattr(review, '_current_fingerprint', lambda owner: 'same')
    task = _task(fingerprint='same')
    task['system_key'] = review.REVIEW_SYSTEM_KEY
    accepted, result = review.run_scheduled_review(task)
    assert accepted and result == 'woken'
    assert recorder.calls == [task]


def test_unstamped_recheck_always_wakes_without_reading_evidence(monkeypatch):
    recorder = _use_handler(monkeypatch)
    reads = []
    monkeypatch.setattr(review, '_current_fingerprint', lambda owner: reads.append(owner) or 'same')
    accepted, result = review.run_scheduled_review(_task(fingerprint=None))
    assert accepted and result == 'woken'
    assert reads == [] and recorder.calls


def test_unreadable_evidence_fails_open(monkeypatch):
    recorder = _use_handler(monkeypatch)

    def unavailable(owner):
        raise RuntimeError('storage unavailable')

    monkeypatch.setattr(review, '_current_fingerprint', unavailable)
    accepted, result = review.run_scheduled_review(_task(fingerprint='stamp'))
    assert accepted and result == 'woken'
    assert recorder.calls


def _replay(monkeypatch, *, gated):
    recorder = _use_handler(monkeypatch)
    state = {'fingerprint': 'F0'}
    monkeypatch.setattr(review, '_current_fingerprint', lambda owner: state['fingerprint'])
    armed = 'F0'
    woke = []
    for index in range(EVENTS):
        state['fingerprint'] = CHANGES.get(index, state['fingerprint'])
        review.run_scheduled_review(_task(fingerprint=armed if gated else None))
        if recorder.calls:
            woke.append(index)
            recorder.calls.clear()
            armed = state['fingerprint']
    return woke


def test_recheck_gate_replay_over_the_measured_window(monkeypatch):
    baseline = _replay(monkeypatch, gated=False)
    fixed = _replay(monkeypatch, gated=True)
    assert baseline == list(range(EVENTS))
    assert fixed == sorted(CHANGES)
    assert set(CHANGES) <= set(fixed)
    baseline_rate = len(baseline) / WINDOW_HOURS
    fixed_rate = len(fixed) / WINDOW_HOURS
    assert baseline_rate == pytest.approx(4.571, rel=1e-3)
    assert fixed_rate == pytest.approx(0.571, rel=1e-3)
    baseline_cost = len(baseline) * COST_PER_ROUND
    fixed_cost = len(fixed) * COST_PER_ROUND
    # The gate changes how many turns run, not what one turn costs.
    assert baseline_cost / len(baseline) == pytest.approx(COST_PER_ROUND)
    assert fixed_cost / len(fixed) == pytest.approx(COST_PER_ROUND)
    assert fixed_cost == pytest.approx(baseline_cost * len(fixed) / len(baseline))
