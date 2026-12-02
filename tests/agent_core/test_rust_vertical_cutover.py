"""Vertical cutover verification for standalone pure-Rust `packages/tofu-agent-core`."""

from __future__ import annotations

import ast
import json
from pathlib import Path
import subprocess
import sys

import pytest

from lib.agent_core import _rust_bridge
from lib.agent_core.admission import AdmissionController
from lib.agent_core.events import EventType, assert_registered_event_types, build_event, validate_event
from lib.agent_core.execution_budget import ExecutionBudget
from lib.agent_core.execution_clock import ExecutionClock
from lib.agent_core.execution_limits import count_tool_calls, validate_execution_limits, with_run_deadline
from lib.agent_core.execution_session import ExecutionPhase, ExecutionSession, execution_outcome_for_task
from lib.agent_core.fair_work_lane import OwnerFairWorkLane
from lib.agent_core.native_image import NativeArchiveImage
from lib.agent_core.native_process import (
    Budget,
    NativeToolOrder,
    ProgressLimits,
    checkpoint_state_digest,
    reconciled_tool_observations,
    valid_ack_budget,
    validate_model_content,
    validate_usage_summary,
)
from lib.agent_core.native_content_contract import NATIVE_WORKER_CONTRACT
from lib.agent_core.native_worker_pool import _wire as wire_worker_frame
from lib.agent_core.personal_scope import (
    PERSONAL_CAPABILITIES,
    apply_headless_personal_defaults,
    resolve_preferences_enabled,
)
from lib.agent_core.principal import principal_key
from lib.agent_core.profiles import apply_profile, resolve_profile_name
from lib.agent_core.progress_evidence import tool_calls_signature, tool_result_evidence
from lib.agent_core.progress_ledger import ProgressLedgerV2
from lib.agent_core.push import PushHub
from lib.agent_core.push_front_door import BRIDGE_HEADER, _is_loopback, bridge_request_authorized, bridge_token
from lib.agent_core.push_policy import resolve_push_budget
from lib.agent_core.run_contract import apply_storage_free_runtime_policy, build_agent_config, resolve_tool_selection
from lib.agent_core.task_runtime import TaskRuntime
from lib.agent_core.task_runtime_policy import resolve_task_runtime_retention_budget
from lib.agent_core.terminal_delivery import TerminalDelivery

pytestmark = pytest.mark.unit


def test_cli_binary_has_zero_libpython_and_version():
    cli = _rust_bridge.resolve_cli_bin()
    assert Path(cli).is_file()
    ver = subprocess.run([cli, '--version'], capture_output=True, text=True, check=True)
    assert ver.stdout.strip().startswith('tofu-agent-core-cli ')
    if sys.platform.startswith('linux'):
        ldd = subprocess.run(['ldd', cli], capture_output=True, text=True, check=True)
        assert 'python' not in ldd.stdout.lower(), f'Unexpected libpython linkage: {ldd.stdout}'


def test_cli_subcommands_execute_pure_rust():
    cli = _rust_bridge.resolve_cli_bin()

    def _run(op: str, payload: dict | None = None):
        cmd = [cli, op]
        if payload is not None:
            cmd.extend(['--json', json.dumps(payload)])
        proc = subprocess.run(cmd, capture_output=True, text=True, check=True)
        return json.loads(proc.stdout)

    info = _run('version')
    assert info['crate'] == 'tofu-agent-core'

    caps = _run('events_to_capabilities')
    assert caps['contract_version'] == 1
    assert 'done' in caps['terminal_types']

    assert _run('events_validate', {'event': {'type': 'delta', 'content': 'hello'}}) == []

    sel = _run('run_resolve_tool_selection', {'tools': 'none'})
    assert sel['searchMode'] == 'off'

    sig = _run('progress_tool_calls_signature', {'tool_calls': [{'name': 'read', 'arguments': {'path': 'a'}}]})
    assert isinstance(sig, str) and len(sig) == 64

    assert _run('limits_validate', {'limits': {'max_tokens': 1000, 'max_tool_calls': 5, 'deadline': None}}) is True

    tok = _run('push_bridge_token', {'secret_key': 'demo-secret'})
    assert isinstance(tok, str) and len(tok) == 64


def test_persistent_jsonl_daemon_reused_across_modules():
    _rust_bridge.call('version', {})
    gen_before = _rust_bridge.daemon_generation()
    assert gen_before >= 1

    # Exercise all major migrated agent_core modules through the same daemon.
    assert validate_event({'type': EventType.DELTA, 'content': 'hi'}) == ()
    assert build_event(EventType.DELTA, content='hi')['type'] == 'delta'
    assert_registered_event_types(['delta', 'done'], consumer='test')

    headless_cfg = apply_headless_personal_defaults({})
    assert headless_cfg['preferencesEnabled'] is False
    assert 'preferencesEnabled' in PERSONAL_CAPABILITIES
    assert resolve_preferences_enabled(headless_cfg) is False
    assert resolve_profile_name({'profile': 'research'}) == 'research'
    assert isinstance(apply_profile({'profile': 'research'}), dict)

    assert resolve_tool_selection('none')['searchMode'] == 'off'
    cfg = build_agent_config('m1', {})
    assert cfg['model'] == 'm1'
    assert apply_storage_free_runtime_policy({'profile': 'auto'})['memoryEnabled'] is False

    ledger = ProgressLedgerV2()
    assert len(tool_calls_signature([{'name': 'x', 'arguments': {}}])) == 64
    ev = tool_result_evidence({'name': 'read', 'arguments': {}}, 'ok')
    assert isinstance(ev, str) and len(ev) == 64
    verdict = ledger.observe([{'name': 'read', 'arguments': {}}], world_version='w1')
    assert verdict['progress'] is True and verdict['noProgressStreak'] == 0

    lim = {'max_tokens': 500, 'max_tool_calls': 3, 'deadline': None}
    validate_execution_limits(lim)
    assert with_run_deadline(lim, 60.0)['deadline'] is not None
    assert count_tool_calls({'toolRounds': [{'tool_calls': [{'name': 'read'}]}]}) == 1

    root = {'id': 'root-cutover', '_userId': 7, 'status': 'running', 'config': {'executionLimits': lim}}
    budget = ExecutionBudget(root)
    budget.narrow_limits({'max_tokens': 250, 'max_tool_calls': 3, 'deadline': None})
    assert budget.limits['max_tokens'] == 250
    root['_executionBudget'] = budget
    assert budget.consumption() == (0, 0)
    assert budget.reserve_tool(root) is None
    assert budget.consumption() == (0, 1)
    snap = budget.capture_replay_snapshot(root, owner=7)
    assert snap['tool_calls'] == 1

    sess = ExecutionSession(execution_id='cutover-sess-1', kind='chat', owner_user_id=7)
    assert sess.mark_routed() is True
    receipt = sess.settle(ExecutionPhase.COMPLETED)
    assert receipt.outcome is ExecutionPhase.COMPLETED
    assert execution_outcome_for_task({'status': 'done'}) is ExecutionPhase.COMPLETED

    clk = ExecutionClock.start(origin_at_ms=1000)
    assert clk.now_ms() >= 1000
    td = TerminalDelivery('td-1', 7, lambda p: p, persistence_preparer=lambda t, c, e: {'text': c, 'epoch': e})
    assert td.prepare_persistence({'id': 'td-1', '_userId': 7, 'status': 'done'}, 'ok', 1) == {'text': 'ok', 'epoch': 1}
    from types import SimpleNamespace
    assert principal_key(SimpleNamespace(owner_user_id=7)) == 'owner:7'

    rt = TaskRuntime('cutover-test', ttl=60)
    t = rt.create(user_id=7, task_id='t-cutover-1')
    rt.append_event(t['id'], {'type': 'text', 'text': 'hello'}, deliver_push=False)
    polled = rt.poll(t['id'], cursor=0)
    assert polled['ok'] is True and len(polled['events']) == 1
    assert rt.retention_stats()['tasks'] == 1
    assert rt.finish(t['id'], result={'ok': True}) is True
    assert rt.cleanup_stale(max_age=0) == 1
    assert resolve_task_runtime_retention_budget().task_capacity >= 1

    hub = PushHub()
    delivered = []
    hub.add_listener(lambda ch, tid, p: delivered.append((ch, tid, p)))
    hub.push_event('chat', 't-1', {'type': 'text'}, user_id=7)
    assert len(delivered) == 1
    assert resolve_push_budget().spool_segment_bytes >= 1
    assert _is_loopback(('127.0.0.1', 9999)) is True
    tok = bridge_token('sec')
    assert bridge_request_authorized({BRIDGE_HEADER: tok}, ('127.0.0.1', 9999), 'sec') is True

    lane = OwnerFairWorkLane(max_workers=1, idle_seconds=5.0, metric_pool='cutover', thread_name_prefix='cutover-lane')
    try:
        assert lane.snapshot()['queued'] == 0
    finally:
        lane.shutdown(wait=True)

    adm = AdmissionController()
    lease = adm.acquire()
    assert adm.in_flight == 1
    assert adm.release(lease) is True
    assert adm.in_flight == 0

    assert valid_ack_budget({'ack_ms': 1000}) is True
    assert Budget(1, 1024, 1024, 1024, 1.0).frame_bytes == 1024
    assert ProgressLimits(2, 2).no_progress_rounds == 2
    order = NativeToolOrder()
    order.bind({'c1': [], 'c2': ['c1']})
    assert order.plan == {'c1': [], 'c2': ['c1']}
    assert validate_usage_summary({'profile': 'tofu.additive-usage/u64-f64-v1', 'counts': {'input_tokens': 1}})['input_tokens'] == 1
    assert validate_model_content([{'type': 'text', 'text': 'ok'}])[0]['type'] == 'text'
    assert len(checkpoint_state_digest({'a': 1})) == 64
    assert reconciled_tool_observations({'messages': [{'tool_calls': [{'id': 'c1'}]}]}, [{'call_id': 'c1', 'content': 'r'}]) == [
        {'call_id': 'c1', 'content': 'r'}
    ]
    img = NativeArchiveImage(
        archive=Path('/tmp/fake.tar.gz'),
        sha256='0' * 64,
        application_version='1.0.0',
        budget=Budget(1, 1024, 1024, 1024, 1.0),
    )
    assert img.application_version == '1.0.0'
    framed = wire_worker_frame('worker_ready', 7, 1)
    assert _rust_bridge.call(
        'worker_validate_envelope',
        {
            'value': json.loads(framed),
            'worker_contract': NATIVE_WORKER_CONTRACT,
            'expected_kind': 'worker_ready',
            'expected_owner': 7,
            'expected_sequence': 1,
            'extra_keys': [],
        },
    ) is True

    assert _rust_bridge.daemon_generation() == gen_before


def test_fail_closed_when_rust_binary_missing():
    prev_bin = _rust_bridge.resolve_cli_bin()
    valid_limits = {'max_tokens': 100, 'max_tool_calls': None, 'deadline': None}
    try:
        _rust_bridge.set_cli_bin('/nonexistent/path/to/tofu-agent-core-cli')
        with pytest.raises(RuntimeError, match='tofu-agent-core-cli'):
            validate_execution_limits(valid_limits)
        with pytest.raises(RuntimeError, match='tofu-agent-core-cli'):
            resolve_tool_selection('none')
    finally:
        _rust_bridge.set_cli_bin(prev_bin)
    # Recovers cleanly once binary path is restored.
    validate_execution_limits(valid_limits)
    assert resolve_tool_selection('none')['searchMode'] == 'off'


def test_rust_bridge_introduces_zero_env_knobs():
    src = Path(_rust_bridge.__file__).read_text(encoding='utf-8')
    tree = ast.parse(src)
    for node in ast.walk(tree):
        if isinstance(node, ast.Attribute) and node.attr in {'environ', 'getenv'}:
            raise AssertionError(f'_rust_bridge.py must not read environment variables (found .{node.attr})')
