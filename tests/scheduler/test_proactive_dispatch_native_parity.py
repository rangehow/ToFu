"""Native proactive turn dispatch builds and sends the scheduled-turn request."""
from __future__ import annotations

from types import SimpleNamespace

import pytest

from lib.scheduler import manager

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(manager._native is None,
                       reason='native scheduler extension absent'),
]

TASK = {'id': 'task', 'name': 'Name', 'command': 'do work',
        'target_conv_id': 'conv', 'tools_config': {'a': 1},
        'user_id': '7', 'poll_count': 2}


def test_run_proactive_turn_starts_dispatch():
    calls = []

    def dispatch(**kwargs):
        calls.append(kwargs)
        return SimpleNamespace(disposition='started', task_id='agent-task')

    result = manager._native.run_proactive_turn(
        TASK, '2026-11-30T09:00:00', '[Proactive:x]', dispatch)
    assert result == ('started', 'agent-task')
    assert calls == [{
        'conversation_id': 'conv',
        'user_message': {
            'role': 'user',
            'content': '⏰ **[Proactive Agent — Poll #3]** "Name"\n\ndo work',
            'timestamp': '2026-11-30T09:00:00',
            '_proactive': True, '_proactiveTaskId': 'task',
        },
        'tools_config': {'a': 1}, 'user_id': 7,
        'command_id': 'proactive:task:3', 'log_prefix': '[Proactive:x]',
    }]


def test_run_proactive_turn_reports_non_started():
    result = manager._native.run_proactive_turn(
        TASK, 'now', 'p',
        lambda **kw: SimpleNamespace(disposition='queued', task_id='ignored'))
    assert result == ('queued', 'ignored')


def test_run_proactive_turn_missing_target_returns_none():
    task = {**TASK}
    task.pop('target_conv_id')
    assert manager._native.run_proactive_turn(task, 'now', 'p', lambda **kw: None) is None
