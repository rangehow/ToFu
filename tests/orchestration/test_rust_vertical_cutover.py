"""Single-path pure-Rust vertical cutover tests for `packages/tofu-orchestration`."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import subprocess

import pytest

from lib.orchestration import _rust_bridge as bridge
from lib.orchestration._builtin_definitions import (
    build_adversarial_definition,
    build_autopilot_definition,
)
from lib.orchestration._layout import has_definition_layout, layout_definition
from lib.orchestration._subflow_contract import validate_subflow_node
from lib.orchestration._validate import validate_definition
from lib.orchestration.adoption import (
    ORCHESTRATION_POLICY_V2,
    public_orchestration_decisions,
    record_orchestration_execution,
    record_orchestration_projection,
    validate_public_orchestration_decision,
)
from lib.orchestration.authoring_contract import authoring_contract
from lib.orchestration.branch_runtime import OrchestrationBranchRuntime
from lib.orchestration.browser_endpoint_policy import (
    ORCHESTRATION_CLIENT_METHODS,
    ORCHESTRATION_RESPONSE_OPTIONS,
)
from lib.orchestration.chat_flow_adapter import FlowEventAdapter
from lib.orchestration.chat_flow_projection import project_flow_modified_files
from lib.orchestration.dataflow import OrchestrationDataflow, build_change_manifest
from lib.orchestration.definition_inspection import inspect_definition
from lib.orchestration.events import runtime_event_contract
from lib.orchestration.execution_journal import (
    JOURNAL_VERSION,
    RecoveryRefused,
    fingerprint,
    inspect_journal,
)
from lib.orchestration.fanout_runtime import expansion_specs
from lib.orchestration.graph import FlowExecutionError, GraphNavigator
from lib.orchestration.http_endpoint_registry import ORCHESTRATION_HTTP_ENDPOINTS
from lib.orchestration.invocation_recovery import FORMAT as COMPLETION_FORMAT, completion_binding
from lib.orchestration.outcome_domain import classify_terminal_outcome
from lib.orchestration.plan import compile_plan
from lib.orchestration.runtime_header_projection import RuntimeHeaderProjectionState
from lib.orchestration.usage_accounting import FlowUsageLedger, project_child_accounting

ROOT = Path(__file__).resolve().parents[2]


@pytest.mark.unit
def test_persistent_jsonl_daemon_reuses_process_and_respawns_on_reset():
    p1 = bridge.call('ping', {})
    assert p1['ok'] is True
    assert p1['engine'] == 'tofu-orchestration'
    gen1 = bridge.daemon_generation()
    assert gen1 >= 1

    # Multiple consecutive RPC operations stay on the same persistent Rust process.
    p2 = bridge.call('ping', {})
    assert p2['ok'] is True
    assert bridge.daemon_generation() == gen1

    defn = build_autopilot_definition()
    assert validate_definition(defn)['ok'] is True
    assert bridge.daemon_generation() == gen1

    # Explicit reset forces a clean respawn on the next call.
    bridge.reset_daemon()
    p3 = bridge.call('ping', {})
    assert p3['ok'] is True
    assert bridge.daemon_generation() == gen1 + 1


@pytest.mark.unit
def test_cli_single_shot_subcommands_run_without_python():
    cli_bin = bridge.resolve_cli_bin()

    ver = subprocess.run(
        [cli_bin, '--version'], capture_output=True, text=True, check=True,
    )
    assert 'tofu-orchestration-cli' in ver.stdout

    help_res = subprocess.run(
        [cli_bin, '--help'], capture_output=True, text=True, check=True,
    )
    assert 'jsonl' in help_res.stdout

    ping = subprocess.run(
        [cli_bin, 'ping'], capture_output=True, text=True, check=True,
    )
    ping_data = json.loads(ping.stdout)
    assert ping_data['ok'] is True
    assert ping_data['engine'] == 'tofu-orchestration'

    defn = build_adversarial_definition()
    payload = json.dumps({'definition': defn})

    for subcmd, key in (
        ('validate', 'ok'),
        ('inspect', 'contract'),
        ('plan', 'steps'),
        ('layout', 'nodes'),
    ):
        proc = subprocess.run(
            [cli_bin, subcmd, '--json', payload],
            capture_output=True, text=True, check=True,
        )
        out = json.loads(proc.stdout)
        assert key in out


@pytest.mark.unit
def test_fail_closed_when_rust_binary_missing_zero_python_fallback():
    original_bin = bridge.resolve_cli_bin()
    try:
        bridge.set_cli_bin('/nonexistent/path/to/tofu-orchestration-cli')
        defn = {'schema': 'tofu.orchestration/v1', 'name': 'X', 'nodes': [], 'edges': []}

        with pytest.raises(RuntimeError, match='not executable'):
            validate_definition(defn)
        with pytest.raises(RuntimeError, match='not executable'):
            compile_plan(defn)
        with pytest.raises(RuntimeError, match='not executable'):
            fingerprint({'a': 1})
        with pytest.raises(RuntimeError, match='not executable'):
            bridge.call('ping', {})
    finally:
        bridge.set_cli_bin(original_bin)
        assert bridge.call('ping', {})['ok'] is True


@pytest.mark.unit
def test_end_to_end_rust_domain_coverage_and_fingerprint_parity():
    # Definition authoring, inspection, layout, planning, graph navigation
    defn = build_adversarial_definition()
    assert has_definition_layout(defn) is True
    inspected = inspect_definition(defn, include_plan=True)
    assert inspected['ok'] is True
    assert inspected['contract']['projection'] == 'critic'
    assert inspected['plan']['ok'] is True

    laid = layout_definition({**defn, 'nodes': [
        {k: v for k, v in n.items() if k != 'pos'} for n in defn['nodes']
    ]})
    assert has_definition_layout(laid) is True

    nav = GraphNavigator.from_edges(
        {n['id']: n for n in defn['nodes']}, defn['edges'],
    )
    assert nav.find_start() == 'start'

    # Typed IO plane
    manifest = build_change_manifest(['edit_file', 'edit_file'], 2)
    assert '2 state-changing action(s), 2 exploratory' in manifest
    df = OrchestrationDataflow()
    df.set_initial_context('seed')
    df.publish_outputs(
        {'id': 'w1', 'params': {'io': {'outputs': [{'name': 'out', 'type': 'text'}]}}},
        'hello', [], 0,
    )
    composed = df.compose_inputs(
        {'id': 'c1', 'params': {'io': {'inputs': [{'name': 'x', 'from': 'w1.out'}]}}},
    )
    assert composed is not None and 'hello' in composed

    # Contracts, endpoint registries, events, header state, outcomes
    assert 'eventContract' in authoring_contract()
    assert len(ORCHESTRATION_HTTP_ENDPOINTS) == 23
    assert len(ORCHESTRATION_CLIENT_METHODS) == 23
    assert 'run-start' in ORCHESTRATION_RESPONSE_OPTIONS
    assert runtime_event_contract()['types']

    header_state = RuntimeHeaderProjectionState()
    assert header_state.consume('flow_start', {}) == 'running'
    assert header_state.consume('human_request', {'request_id': 'g1'}) == 'paused'
    assert header_state.consume('human_resolved', {'request_id': 'g1'}) == 'running'

    outcome = classify_terminal_outcome('completed', reported_stop_reason='stalled', reported_ok=False)
    assert outcome.category == 'incomplete'

    # Adoption evidence
    task = {
        '_toolOrchestrationDecisions': [{
            'policyVersion': ORCHESTRATION_POLICY_V2,
            'shape': 'ptc_bounded_reduction',
            'round': 1,
            'programmaticReason': 'reduce',
            'multiAgentReason': 'single',
            'expectedSavings': {'basis': 'reduction'},
        }],
    }
    record_orchestration_projection(
        task['_toolOrchestrationDecisions'][0],
        lane='programmatic',
        backend='local_toolscript',
    )
    record_orchestration_execution(
        task,
        lane='programmatic',
        kind='program_run',
        backend='local_toolscript',
        call_id='call-1',
        status='completed',
    )
    pub = public_orchestration_decisions(task)
    assert pub[0]['adoptionStatus'] == 'adopted'
    validate_public_orchestration_decision(pub[0])

    # Chat adapter, modified files, usage accounting
    assert project_flow_modified_files([{'edited_path': 'a.py'}]) == [
        {'action': 'edited', 'path': 'a.py'},
    ]
    streamed: list[dict] = []
    adapter = FlowEventAdapter(on_stream=streamed.append)
    adapter.on_event({'type': 'step_start', 'role': 'worker'})
    adapter.on_event({
        'type': 'step_complete',
        'role': 'worker',
        'output': 'done work',
        'status': 'completed',
    })
    assert len(adapter.messages) == 1
    assert adapter.messages[0]['content'] == 'done work'
    assert streamed[0]['type'] == 'flow_iteration'

    child = project_child_accounting({
        'usage': {'input_tokens': 10, 'output_tokens': 5},
        'apiRounds': [{'round': 1, 'usage': {'input_tokens': 10, 'output_tokens': 5}}],
    }, invocation_id='inv-1')
    ledger = FlowUsageLedger()
    ledger.record(child)
    assert ledger.summary()['recordedTokenTotals']['outputTokens'] == 5

    # Branch classifier, subflow contract, fanout expansion
    assert OrchestrationBranchRuntime._classifier_choice(
        'pick Security Review', {'a': 'Review', 'b': 'Security Review'},
    ) == 'b'

    errs: list = []
    validate_subflow_node(
        {}, 'sub', {'ref': 'self'}, errs, [], 0, frozenset({'self'}),
        lambda *_a: {'ok': True, 'errors': [], 'warnings': []},
    )
    assert any('recursive' in str(e) for e in errs)

    specs = expansion_specs(json.dumps([
        {'id': 'a', 'role': 'general', 'objective': 'Step A'},
        {'id': 'b', 'role': 'general', 'objective': 'Step B', 'depends_on': ['a']},
    ]))
    assert [s.id for s in specs] == ['a', 'b']
    with pytest.raises(FlowExecutionError, match='Cycle detected'):
        expansion_specs(json.dumps([
            {'id': 'a', 'role': 'general', 'objective': 'Step A', 'depends_on': ['b']},
            {'id': 'b', 'role': 'general', 'objective': 'Step B', 'depends_on': ['a']},
        ]))

    # Journal fingerprint parity, completion binding, segment inspection
    sample = {'z': [3, 2, {'b': True, 'a': None}], 'a': 'héllo', 'n': 42}
    expected_fp = hashlib.sha256(
        json.dumps(sample, sort_keys=True, ensure_ascii=False, separators=(',', ':')).encode('utf-8'),
    ).hexdigest()
    assert fingerprint(sample) == expected_fp

    nonce = 'a' * 32
    binding = completion_binding({
        'kind': 'agent',
        'invocation_id': 'c1',
        'invocation_completion': {
            'format': COMPLETION_FORMAT,
            'nonce': nonce,
            'identity': {
                'user_id': 1,
                'conversation_id': 'conv',
                'parent_task_id': 'p1',
                'child_task_id': 'c1',
                'archive_scope': 'invocation:1:c1',
            },
        },
    })
    assert binding is not None and binding['nonce'] == nonce

    mini_defn = {'schema': 'tofu.orchestration/v1', 'name': 'M', 'nodes': [], 'edges': []}
    ev_log = [
        {
            'type': 'execution_journal_start',
            'version': JOURNAL_VERSION,
            'definition_hash': fingerprint(mini_defn),
            'input_hash': fingerprint('hi'),
            'parent_run_id': '',
            'continuation': False,
        },
        {
            'type': 'execution_journal_ready',
            'seed_hash': fingerprint({}),
            'seed_count': 0,
        },
    ]
    rec = inspect_journal(ev_log, definition=mini_defn, initial_context='hi')
    assert rec.settled() == ({}, '')

    with pytest.raises(RecoveryRefused):
        inspect_journal([], definition=mini_defn, initial_context='hi')


@pytest.mark.unit
def test_rust_bridge_introduces_zero_new_env_knobs():
    source = (ROOT / 'lib' / 'orchestration' / '_rust_bridge.py').read_text(encoding='utf-8')
    assert 'TOFU_' not in source
    assert 'os.getenv' not in source
    assert 'os.environ.get' not in source


@pytest.mark.unit
def test_gc_finalization_cannot_deadlock_rust_bridge():
    import gc

    # Create and drop many RuntimeHeaderProjectionState instances in cycles so
    # cyclic GC triggers while decoding large Rust RPC payloads.
    for _ in range(32):
        st = RuntimeHeaderProjectionState()
        assert st.consume('flow_start', {}) == 'running'
        cycle = [st]
        cycle.append(cycle)
        del st, cycle
    gc.collect()
    contract = authoring_contract()
    assert contract['schema'] == 'tofu.orchestration/v1'

