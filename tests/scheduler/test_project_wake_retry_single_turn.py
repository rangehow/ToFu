"""A project-wake occurrence opens one Turn, not one per failed retry.

The scheduler retries a failed occurrence on later ticks. The wake command id
must follow the occurrence (the cron slot), so the conversation command service
replays the first Turn; the next cron point is a new occurrence and opens its
own Turn. Only the external execution outcome is synthetic; admission,
command identity and Turn storage are the real authority.
"""
from __future__ import annotations

from datetime import datetime
import json

import pytest

from tests.support.semantic_authorities import semantic_authority as semantic_authority

pytest_plugins = ('tests.support.postgres_cluster',)
pytestmark = [
    pytest.mark.unit,
    pytest.mark.parametrize('semantic_authority', ['sqlite', 'native'], indirect=True),
]

SCHEDULE = '7,37 * * * *'
PROJECT = '/work/project-wake-retry'
RETRY_MINUTES = (8, 9, 10)


@pytest.fixture
def project_wake(semantic_authority, monkeypatch):
    from lib.conversations.project_coordination import ProjectCoordinationRepository
    from tests.support.conversation_workers import observe_admissions

    client, owner, _engine = semantic_authority
    monkeypatch.setattr('lib.storage.get_storage_client', client)
    monkeypatch.setattr('lib.scheduler.conversation_dispatch.get_storage_client', client)
    binding = ProjectCoordinationRepository(owner).create(
        PROJECT, folder_id='test', expected_revision=0, command_id='create')
    assert binding['availability'] == 'available'

    class _Clock:
        current = datetime(2026, 12, 1, 23, 7)

        @classmethod
        def now(cls):
            return cls.current

    from lib.scheduler import project_wake as project_wake_module
    monkeypatch.setattr(project_wake_module, 'datetime', _Clock)
    return owner, binding, observe_admissions(monkeypatch), _Clock


def _wake_task(owner: int, binding: dict, occurrence: str) -> dict:
    grant = {
        'version': 1,
        'scope': 'project',
        'projectPath': binding['projectPath'],
        'coordinatorId': binding['conversationId'],
        'bindingRevision': binding['revision'],
        'creator': {'role': 'coordinator', 'conversationId': 'lead-conversation'},
        'reason': 'Resume stalled Workers.',
    }
    return {
        'id': 'project-wake-retry',
        'user_id': owner,
        'task_type': 'project_wake',
        'schedule': SCHEDULE,
        'command': json.dumps(grant),
        '_occurrence': occurrence,
    }


def _turn_count(conversation_id: str, owner: int) -> int:
    from lib.turn_lifecycle import list_turns

    return len(list_turns(conversation_id, user_id=owner)['turns'])


def test_three_failed_retries_inside_one_occurrence_open_one_turn(project_wake):
    from lib.scheduler.cron import scheduled_occurrence
    from lib.scheduler.project_wake import run_project_wake
    from tests.support.conversation_workers import ConversationWorkers

    owner, binding, admissions, clock = project_wake
    conversation_id = binding['conversationId']
    baseline = _turn_count(conversation_id, owner)

    first = scheduled_occurrence(SCHEDULE, datetime(2026, 12, 1, 23, 7))
    retries = [
        scheduled_occurrence(SCHEDULE, datetime(2026, 12, 1, 23, minute))
        for minute in RETRY_MINUTES
    ]
    assert first == '2026-12-01T23:07'
    assert retries == [first] * len(RETRY_MINUTES)

    accepted, result = run_project_wake(_wake_task(owner, binding, first))
    assert accepted is True and result == f'Woke {conversation_id} (started).'
    assert _turn_count(conversation_id, owner) == baseline + 2
    assert len(admissions) == 1

    # The wake Turn failed; the occurrence's remaining retries replay that Turn.
    attempt_id = admissions[0]['taskId'].removeprefix('conversation-attempt:')
    workers = ConversationWorkers(owner)
    try:
        workers.fail(attempt_id, RuntimeError('storage timeout'))
    finally:
        workers.close()
    assert _turn_count(conversation_id, owner) == baseline + 2

    for minute, occurrence in zip(RETRY_MINUTES, retries):
        # Each retry arrives in a later wall-clock minute of the same occurrence.
        clock.current = datetime(2026, 12, 1, 23, minute)
        accepted, result = run_project_wake(_wake_task(owner, binding, occurrence))
        assert accepted is True
        assert _turn_count(conversation_id, owner) == baseline + 2
    assert len(admissions) == 1

    next_occurrence = scheduled_occurrence(
        SCHEDULE, datetime(2026, 12, 1, 23, 37))
    assert next_occurrence == '2026-12-01T23:37'
    clock.current = datetime(2026, 12, 1, 23, 37)
    accepted, result = run_project_wake(
        _wake_task(owner, binding, next_occurrence))
    assert accepted is True and result == f'Woke {conversation_id} (started).'
    assert _turn_count(conversation_id, owner) == baseline + 4
    assert len(admissions) == 2
