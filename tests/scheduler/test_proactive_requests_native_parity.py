"""Native proactive request builders match scheduler side-effect payloads."""
from __future__ import annotations

import pytest

from lib.scheduler import proactive

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(proactive._native is None,
                       reason='native scheduler extension absent'),
]


def test_poll_append_request_matches_payload_and_key():
    operation, payload, command_id = proactive._native.poll_append_request(
        'task', 'act', 'reason', 'cheap', 12, 'status', 'exec', 'hybrid',
        1, 0, 7, '2026-11-30T09:00:00')
    assert operation == 'scheduler.poll.append'
    assert payload == {
        'task_id': 'task', 'user_id': 7, 'poll_time': '2026-11-30T09:00:00',
        'decision': 'act', 'reason': 'reason', 'status_snapshot': 'status',
        'model': 'cheap', 'tokens_used': 12, 'execution_task_id': 'exec',
        'tier': 'hybrid', 'predicate_matched': 1, 'llm_agreed': 0,
    }
    assert command_id == 'scheduler.poll:task:2026-11-30T09:00:00'


def test_proactive_turn_request_message_and_command():
    task = {'id': 'task', 'name': 'Name', 'command': 'do work',
            'target_conv_id': 'conv', 'tools_config': {'a': 1},
            'user_id': '7', 'poll_count': 2}
    target, message, tools, user_id, command_id = proactive._native.proactive_turn_request(
        task, '2026-11-30T09:00:00')
    assert target == 'conv' and tools == {'a': 1} and user_id == 7
    assert command_id == 'proactive:task:3'
    assert message == {
        'role': 'user',
        'content': '⏰ **[Proactive Agent — Poll #3]** "Name"\n\ndo work',
        'timestamp': '2026-11-30T09:00:00',
        '_proactive': True,
        '_proactiveTaskId': 'task',
    }


@pytest.mark.parametrize('task', [
    {'id': 't', 'name': 'n', 'command': 'x', 'user_id': 1},
    {'id': 't', 'name': 'n', 'command': '', 'target_conv_id': 'c', 'user_id': 1},
    {'id': 't', 'name': 'n', 'target_conv_id': 'c', 'user_id': 1},
])
def test_proactive_turn_request_missing_fields(task):
    assert proactive._native.proactive_turn_request(task, 'now') is None
