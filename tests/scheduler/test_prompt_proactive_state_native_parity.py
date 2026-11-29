"""Native prompt and proactive poll-state helpers match manager semantics."""
from __future__ import annotations

import pytest

from lib.scheduler import manager

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(manager._native is None,
                       reason='native scheduler extension absent'),
]


def test_run_prompt_task_calls_smart_chat_with_owner():
    calls = []

    def smart_chat(**kwargs):
        calls.append(kwargs)
        return 'answer', {'tokens': 1}

    assert manager._native.run_prompt_task('question', 7, smart_chat) == 'answer'
    assert calls == [{
        'messages': [{'role': 'user', 'content': 'question'}],
        'max_tokens': 4096, 'owner_user_id': 7, 'log_prefix': '[Scheduler]',
    }]


@pytest.mark.parametrize('current,expected', [
    ({}, 1), ({'poll_count': 2}, 3), ({'poll_count': '4'}, 5),
    ({'poll_count': None}, 1), ({'poll_count': 0}, 1),
])
def test_poll_update_fields(current, expected):
    fields = manager._native.poll_update_fields(
        'act', 'x' * 600, 'now', current)
    assert fields == {
        'poll_count': expected, 'last_poll_at': 'now',
        'last_poll_decision': 'act', 'last_poll_reason': 'x' * 500,
        'last_run': 'now',
    }


@pytest.mark.parametrize('current,expected', [
    ({}, 1), ({'execution_count': 2}, 3), ({'execution_count': '4'}, 5),
    ({'execution_count': None}, 1), ({'execution_count': 0}, 1),
])
def test_execution_update_fields(current, expected):
    assert manager._native.execution_update_fields(
        'exec-task', 'now', current) == {
        'last_execution_at': 'now',
        'last_execution_task_id': 'exec-task',
        'last_execution_status': 'running',
        'execution_count': expected,
    }
