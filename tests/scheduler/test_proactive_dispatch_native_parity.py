"""Rust proactive turn request + optional PyO3 run_proactive_turn tests."""
from __future__ import annotations

from types import SimpleNamespace

import pytest

from lib.scheduler import _rust_bridge

try:
    import tofu_scheduler as _pyo3_native
except ImportError:
    _pyo3_native = None

pytestmark = [pytest.mark.unit]

TASK = {'id': 'task', 'name': 'Name', 'command': 'do work',
        'target_conv_id': 'conv', 'tools_config': {'a': 1},
        'user_id': '7', 'poll_count': 2}


def test_rust_proactive_turn_request_builds_payload():
    req = _rust_bridge.call('proactive.turn_request', {
        'task': TASK, 'now_text': '2026-11-30T09:00:00',
    })
    assert req == {
        'target_conv_id': 'conv',
        'user_message': {
            'role': 'user',
            'content': '⏰ **[Proactive Agent — Poll #3]** "Name"\n\ndo work',
            'timestamp': '2026-11-30T09:00:00',
            '_proactive': True, '_proactiveTaskId': 'task',
        },
        'tools_config': {'a': 1},
        'user_id': 7,
        'command_id': 'proactive:task:3',
    }


def test_rust_proactive_turn_request_missing_target_returns_none():
    task = {**TASK}
    task.pop('target_conv_id')
    assert _rust_bridge.call('proactive.turn_request', {
        'task': task, 'now_text': 'now',
    }) is None


@pytest.mark.skipif(_pyo3_native is None, reason='optional PyO3 extension absent')
def test_pyo3_run_proactive_turn_starts_dispatch():
    calls = []

    def dispatch(**kwargs):
        calls.append(kwargs)
        return SimpleNamespace(disposition='started', task_id='agent-task')

    result = _pyo3_native.run_proactive_turn(
        TASK, '2026-11-30T09:00:00', '[Proactive:x]', dispatch)
    assert result == ('started', 'agent-task')
    assert calls[0]['command_id'] == 'proactive:task:3'
