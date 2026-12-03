"""Native parity for the Wave 24 manager/event/delivery planners.

These specifications exercise the Rust state machines through the shared
`tofu-tasks-handlers` bridge and prove the Python owners call them. No storage
authority is involved: each case is a pure decision or a fake transport.
"""

from __future__ import annotations

import threading

import pytest

pytestmark = pytest.mark.unit


def bridge():
    from lib.tasks_pkg.segments import _rust_bridge

    return _rust_bridge


def test_plan_readopt_adopts_and_reconciles_the_replay_window():
    plan = bridge().call(
        'manager.plan_readopt',
        {
            'task_id_present': True,
            'status': 'running',
            'seeded': 9,
            'has_retained': True,
            'retained_last_seq': 7,
        },
        sanitize=True,
    )
    assert plan == {
        'action': 'adopt',
        'next_seq': 9,
        'clear_retained': True,
        'retained_next': 8,
        'set_base_seq': True,
    }
    assert bridge().call(
        'manager.plan_readopt',
        {'task_id_present': True, 'status': 'done', 'seeded': 9},
        sanitize=True,
    )['action'] == 'refuse_terminal'
    assert bridge().call(
        'manager.plan_readopt',
        {'task_id_present': True, 'status': 'running'},
        sanitize=True,
    )['action'] == 'refuse_unseeded'


def test_try_readopt_task_uses_the_native_plan(monkeypatch):
    from lib.tasks_pkg.manager import _events
    from lib.tasks_pkg.manager.runtime import chat_task_runtime

    task = {
        'id': 'native-readopt',
        'status': 'running',
        'events': [{'type': 'delta', 'seq': 3}],
        'events_lock': threading.Lock(),
        '_eventBaseSeq': 0,
        '_eventNextSeq': 0,
    }
    monkeypatch.setattr(_events, '_probe_durable_next_seq', lambda _task_id: 9)
    monkeypatch.setattr(chat_task_runtime, 'adopt', lambda _task: True)
    assert _events._try_readopt_task(task) is True
    assert task['events'] == []
    assert task['_eventBaseSeq'] == 9
    assert task['_eventNextSeq'] == 9

    retired = {
        'id': 'native-readopt-retired',
        'status': 'done',
        'events': [{'seq': 1}],
        'events_lock': threading.Lock(),
    }
    assert _events._try_readopt_task(retired) is False


def test_plan_withheld_event_retires_terminal_carriers():
    assert bridge().call(
        'manager.plan_withheld_event',
        {'status': 'running', 'prior_count': 1},
        sanitize=True,
    ) == {'action': 'withheld', 'count': 2, 'should_log': True}
    assert bridge().call(
        'manager.plan_withheld_event',
        {'status': 'done', 'prior_count': 0},
        sanitize=True,
    )['action'] == 'ignore_retired'


def test_plan_terminal_event_outcome_preserves_settlement_and_effect_gates():
    rejected = bridge().call(
        'manager.plan_terminal_event_outcome',
        {
            'outcome': False,
            'is_terminal_event': True,
            'terminal_pending': True,
            'is_tool_effect': False,
        },
        sanitize=True,
    )
    assert rejected['reset_projection'] is True
    assert rejected['terminal_pending_raise'] is True
    assert rejected['refuse'] is True

    carried = bridge().call(
        'manager.plan_terminal_event_outcome',
        {'outcome': 'carried', 'is_terminal_event': False, 'is_tool_effect': True},
        sanitize=True,
    )
    assert carried['append_after_turn'] is False
    assert carried['effect_durable'] is True


def test_release_heavy_state_uses_the_native_planner(monkeypatch):
    import lib.tasks_pkg.manager._persist as persist

    real_dispatch = persist._rust_bridge._dispatch
    seen: list[str] = []

    def _spy(op, payload=None, *, sanitize=False, strict=False):
        seen.append(op)
        return real_dispatch(op, payload, sanitize=sanitize, strict=strict)

    monkeypatch.setattr(persist._rust_bridge, '_dispatch', _spy)
    task = {
        'id': 'native-release',
        'status': 'done',
        '_turnId': 'turn-1',
        '_attemptId': 'attempt-1',
        'messages': [{'role': 'user'}],
        'toolRounds': [{'toolName': 'read_files'}],
        '_modelImageReuse': {'x': 'y'},
    }
    released = persist._release_heavy_task_state(task)
    assert 'manager.plan_heavy_task_release' in seen
    assert released == 3
    assert task['messages'] is None
    assert task['toolRounds'] is None
    assert task['_modelImageReuse'] is None


def test_delivery_run_and_submit_plans_match_queue_bounds():
    submit = bridge().call(
        'manager.plan_delivery_submit',
        {
            'has_progress': True,
            'has_tail': True,
            'tail_has_progress': True,
            'same_identity': True,
            'contiguous': True,
            'tail_event_count': 1,
            'progress_batch_limit': 4,
            'tail_progress_payload_bytes': 10,
            'progress_payload_bytes': 10,
            'progress_batch_byte_limit': 100,
            'tail_progress_wire_bytes': 7,
            'retained_bytes': 3,
            'tail_retained_bytes': 5,
        },
        sanitize=True,
    )
    assert submit['merge'] is True
    assert submit['merged_bytes'] == 10
    assert submit['extra_bytes'] == 5

    run = bridge().call(
        'manager.plan_delivery_run',
        {
            'head_has_batch': True,
            'head_event_count': 1,
            'structural_batch_limit': 3,
            'items': [
                {'has_batch': True, 'same_scope': True, 'event_count': 2},
                {'has_batch': True, 'same_scope': True, 'event_count': 1},
            ],
        },
        sanitize=True,
    )
    assert run == {'run_length': 2, 'mark_started_count': 2}


class _FakeStop:
    def is_set(self):
        return False

    def wait(self, _seconds):
        return False


class _FakePruneClient:
    def __init__(self, pages):
        self.pages = list(pages)
        self.calls = []

    def command(self, operation, payload, _command_id, **_kwargs):
        self.calls.append((operation, payload))
        return self.pages.pop(0)


def test_prune_page_plan_drives_the_retention_sweep():
    from lib.tasks_pkg import event_log

    client = _FakePruneClient([
        {'deleted': 2, 'has_more': True},
        {'deleted': 1, 'has_more': False},
    ])
    result = event_log._prune_sidecar_event_backlog(
        client, 1000, retention_class='streaming', stop=_FakeStop(), batch_rows=2)
    assert result == {'deleted': 3, 'batches': 2, 'remaining': False}
    assert len(client.calls) == 2

    deferred = event_log._prune_sidecar_event_backlog(
        _FakePruneClient([{'deferred': True, 'reason': 'unavailable'}]),
        1000, retention_class='streaming', stop=_FakeStop(), batch_rows=2)
    assert deferred['deferred'] is True
    assert deferred['reason'] == 'unavailable'
    assert deferred['remaining'] is False


def test_retention_structural_tier_waits_for_streaming():
    assert bridge().call(
        'event_log.plan_retention_next',
        {'stream_deferred': True},
        sanitize=True,
    ) == {'run_structural': False}
    assert bridge().call(
        'event_log.plan_retention_next',
        {'stream_remaining': True},
        sanitize=True,
    ) == {'run_structural': False}
    assert bridge().call(
        'event_log.plan_retention_next', {}, sanitize=True,
    ) == {'run_structural': True}
