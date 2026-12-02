"""Rust proactive poll-state helpers via tofu-scheduler-cli."""
from __future__ import annotations

import pytest

from lib.scheduler import _rust_bridge

pytestmark = [pytest.mark.unit]


@pytest.mark.parametrize('current,expected', [
    ({}, 1), ({'poll_count': 2}, 3), ({'poll_count': '4'}, 5),
    ({'poll_count': None}, 1), ({'poll_count': 0}, 1),
])
def test_poll_update_fields(current, expected):
    fields = _rust_bridge.call('proactive.poll_update_fields', {
        'decision': 'act', 'reason': 'x' * 600, 'now_text': 'now', 'current': current,
    })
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
    assert _rust_bridge.call('proactive.execution_update_fields', {
        'execution_task_id': 'exec-task', 'now_text': 'now', 'current': current,
    }) == {
        'last_execution_at': 'now',
        'last_execution_task_id': 'exec-task',
        'last_execution_status': 'running',
        'execution_count': expected,
    }
