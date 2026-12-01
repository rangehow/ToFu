"""Rust proactive request builders via tofu-scheduler-cli."""
from __future__ import annotations

import pytest

from lib.scheduler import _rust_bridge

pytestmark = [pytest.mark.unit]


def test_poll_append_request_matches_payload_and_key():
    operation, payload, command_id = _rust_bridge.call('proactive.poll_append_request', {
        'task_id': 'task',
        'decision': 'act',
        'reason': 'reason',
        'model': 'cheap',
        'tokens_used': 12,
        'status_snapshot': 'status',
        'execution_task_id': 'exec',
        'tier': 'hybrid',
        'predicate_matched': 1,
        'llm_agreed': 0,
        'user_id': 7,
        'now_text': '2026-11-30T09:00:00',
    })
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
    req = _rust_bridge.call('proactive.turn_request', {
        'task': task, 'now_text': '2026-11-30T09:00:00',
    })
    assert req['target_conv_id'] == 'conv'
    assert req['tools_config'] == {'a': 1}
    assert req['user_id'] == 7
    assert req['command_id'] == 'proactive:task:3'
    assert req['user_message'] == {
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
    assert _rust_bridge.call('proactive.turn_request', {'task': task, 'now_text': 'now'}) is None
