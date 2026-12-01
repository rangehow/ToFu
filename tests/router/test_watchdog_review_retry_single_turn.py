"""A Watchdog review occurrence opens one Turn, not one per failed retry.

The scheduler retries a failed occurrence on later ticks. The review command id
must follow the occurrence (the cron slot), so the conversation command service
replays the first Turn; the next cron point is a new occurrence and opens its
own Turn.
"""
from __future__ import annotations

from datetime import datetime

import pytest

from tests.support.semantic_authorities import semantic_authority as semantic_authority

pytest_plugins = ('tests.support.postgres_cluster',)
pytestmark = [
    pytest.mark.unit,
    pytest.mark.parametrize('semantic_authority', ['sqlite', 'native'], indirect=True),
]

SCHEDULE = '7,37 * * * *'
RETRY_MINUTES = (8, 9, 10)


@pytest.fixture
def watchdog_review(semantic_authority, monkeypatch, tmp_path):
    from lib.router.watchdog.binding import router_watchdog
    from tests.support.conversation_workers import observe_admissions

    client, owner, _engine = semantic_authority
    monkeypatch.setattr('lib.storage.get_storage_client', client)
    monkeypatch.setattr('lib.scheduler.conversation_dispatch.get_storage_client', client)
    monkeypatch.setattr('lib.integration_state_repository.get_storage_client', client)
    monkeypatch.setattr('lib.router.home.router_home_root', lambda: str(tmp_path / 'router'))
    binding = router_watchdog(owner, create=True)
    assert binding['availability'] == 'available'

    from lib.router.watchdog import compute_patrol, heartbeat, quota, snapshot

    monkeypatch.setattr(compute_patrol, 'ingest_compute_patrols', lambda owner: None)
    monkeypatch.setattr(quota, 'settle_quota_alerts', lambda owner: None)
    monkeypatch.setattr(
        snapshot, 'health_snapshot',
        lambda owner, after_id=None: {
            'counts': {'open_signals': 1}, 'next_cursor': None})
    monkeypatch.setattr(snapshot, 'needs_review', lambda page: page.get('counts', {}))
    monkeypatch.setattr(heartbeat, 'record_review', lambda owner, schedule: None)
    return owner, binding, observe_admissions(monkeypatch)


def _review_task(owner: int, occurrence: str) -> dict:
    from lib.router.watchdog import review

    return {
        'id': 'system-1-router-watchdog-review',
        'user_id': owner,
        'system_key': review.REVIEW_SYSTEM_KEY,
        'schedule': SCHEDULE,
        '_occurrence': occurrence,
    }


def _turn_count(conversation_id: str, owner: int) -> int:
    from lib.turn_lifecycle import list_turns

    return len(list_turns(conversation_id, user_id=owner)['turns'])


def test_failed_retries_inside_one_occurrence_open_one_turn(watchdog_review):
    from lib.router.watchdog import review
    from lib.scheduler.cron import scheduled_occurrence

    owner, binding, admissions = watchdog_review
    conversation_id = binding['conversationId']
    baseline = _turn_count(conversation_id, owner)

    occurrences = [
        scheduled_occurrence(SCHEDULE, datetime(2026, 12, 1, 23, minute))
        for minute in RETRY_MINUTES
    ]
    assert occurrences == ['2026-12-01T23:07'] * len(RETRY_MINUTES)

    accepted, _result = review.run_scheduled_review(
        _review_task(owner, occurrences[0]))
    assert accepted is True
    assert _turn_count(conversation_id, owner) == baseline + 2
    assert len(admissions) == 1

    # The review Turn failed (the worker settles it interrupted); the
    # occurrence's remaining retries replay that same Turn.
    from tests.support.conversation_workers import ConversationWorkers

    attempt_id = admissions[0]['taskId'].removeprefix('conversation-attempt:')
    workers = ConversationWorkers(owner)
    try:
        workers.fail(attempt_id, RuntimeError('storage timeout'))
    finally:
        workers.close()
    assert _turn_count(conversation_id, owner) == baseline + 2
    for occurrence in occurrences[1:]:
        accepted, _result = review.run_scheduled_review(
            _review_task(owner, occurrence))
        assert accepted is True
        assert _turn_count(conversation_id, owner) == baseline + 2
    assert len(admissions) == 1

    next_occurrence = scheduled_occurrence(
        SCHEDULE, datetime(2026, 12, 1, 23, 37))
    assert next_occurrence == '2026-12-01T23:37'
    accepted, _result = review.run_scheduled_review(
        _review_task(owner, next_occurrence))
    assert accepted is True
    assert _turn_count(conversation_id, owner) == baseline + 4
    assert len(admissions) == 2
