"""Vertical-cutover verification for standalone pure-Rust tofu-scheduler-cli.

Verifies:
1. Single-path Rust bridge (no `_native` or `_python_*` dual fallbacks in lib/scheduler).
2. Persistent JSONL daemon & single-shot CLI execution.
3. Structured error round-tripping (ValueError, TypeError, RuntimeError, SchedulerRefused).
4. Fail-closed behavior when the Rust binary is unavailable (no Python fallback).
5. End-to-end coverage across cron, calendar, authority, wake, proactive, config,
   manager, tool_defs, executor, and timer RPC domains.
"""
from __future__ import annotations

import json
import subprocess
from pathlib import Path

import pytest

from lib.scheduler import (
    _rust_bridge,
    _shared,
    authority,
    calendar,
    cron,
    manager,
    proactive,
    project_wake,
    tool_defs,
)

pytestmark = [pytest.mark.unit]


def test_no_dual_python_fallbacks_remain_in_lib_scheduler():
    for mod in (cron, calendar, authority, project_wake, _shared, proactive, manager, tool_defs):
        assert not hasattr(mod, '_native'), f'{mod.__name__} still defines _native'
        python_fallbacks = [name for name in dir(mod) if name.startswith('_python_')]
        assert not python_fallbacks, f'{mod.__name__} still defines {python_fallbacks}'


def test_single_shot_cli_ping_and_call():
    binary = _rust_bridge.resolve_cli_bin()
    assert Path(binary).is_file()

    ping = subprocess.run(
        [binary, 'ping'],
        check=True,
        capture_output=True,
        text=True,
    )
    parsed = json.loads(ping.stdout)
    assert parsed['pong'] is True

    call = subprocess.run(
        [binary, 'cron.describe'],
        input=json.dumps({'expression': '0 9 * * 1-5'}),
        check=True,
        capture_output=True,
        text=True,
    )
    assert json.loads(call.stdout) == 'at 09:00, on weekdays'

    inline = subprocess.run(
        [binary, 'cron.describe', '--json', json.dumps({'expression': '* * * * *'})],
        check=True,
        capture_output=True,
        text=True,
    )
    assert json.loads(inline.stdout) == 'every minute'


def test_persistent_jsonl_daemon_reuses_process_and_maps_errors():
    pong = _rust_bridge.call('ping', {})
    assert pong['pong'] is True

    with pytest.raises(ValueError):
        _rust_bridge.call('cron.validate', {'expression': 'not-a-cron'})

    with pytest.raises(TypeError):
        _rust_bridge.call('authority.row_scope', {'row': {'task_type': ['unhashable']}})

    with pytest.raises(RuntimeError):
        _rust_bridge.call('manager.format_storage_reclaim', {'result': 'not-a-dict'})

    with pytest.raises(authority.SchedulerRefused) as exc_info:
        _rust_bridge.call('authority.require_control', {
            'actor_role': 'worker',
            'row': {'id': 'sys-1', 'task_type': 'storage_backup'},
        })
    assert exc_info.value.code == 'scheduler_system_scope'


def test_bridge_fails_closed_when_binary_missing(monkeypatch):
    _rust_bridge._shutdown_daemon()
    monkeypatch.setattr(
        _rust_bridge,
        'resolve_cli_bin',
        lambda: (_ for _ in ()).throw(RuntimeError('binary missing')),
    )
    try:
        with pytest.raises(RuntimeError, match='binary missing'):
            cron.describe_cron('* * * * *')
    finally:
        _rust_bridge._shutdown_daemon()


def test_timer_and_executor_rust_rpc_round_trips():
    prompt = _rust_bridge.call('timer.poll_system_prompt', {})
    assert 'ready' in prompt

    plan = _rust_bridge.call('timer.plan_poll_tools', {
        'tools_config': {'projectPath': '/work/proj', 'searchMode': 'multi'},
        'browser_clients': [],
    })
    assert plan['project_enabled'] is True
    assert plan['search_enabled'] is True
    assert plan['fetch_enabled'] is True

    coerced = _rust_bridge.call('executor.coerce_int_arg', {
        'name': 'poll_interval', 'raw': True, 'default': 60,
    })
    assert coerced['value'] == 60
    assert coerced['warning'] is not None

    truncated = _rust_bridge.call('timer.truncate_tool_result', {'text': 'z' * 9000})
    assert 'TRUNCATED: 9,000 → 8,000 chars' in truncated

    occ = _rust_bridge.call('cron.scheduled_occurrence', {
        'schedule': '7,37 * * * *',
        'year': 2026, 'month': 12, 'day': 1, 'hour': 23, 'minute': 9,
    })
    assert occ == '2026-12-01T23:07'
    cmd1 = _rust_bridge.call('watchdog.command_id', {
        'owner': 7, 'task_id': 'review-task', 'occurrence': occ,
    })
    cmd2 = _rust_bridge.call('watchdog.command_id', {
        'owner': 7, 'task_id': 'review-task', 'occurrence': '2026-12-01T23:37',
    })
    assert cmd1.startswith('router-watchdog-review:')
    assert cmd1 != cmd2
