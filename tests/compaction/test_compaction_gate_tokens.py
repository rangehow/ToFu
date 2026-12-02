"""Regression tests for the compaction token gate (_count_tokens_authoritative).

Two properties, both born from the conv=mq7y3irly1r4hu fatal-loop:

  1. The gate accounts for the live tool schema stashed on
     ``task['_tool_schema']`` — the schema ships in every request and the
     gateway tokenizes it, so omitting it under-counts on tool-heavy configs.

  2. The gate counts in the serving model's units, never Tofu's local units:
     tiktoken's cl100k vocabulary under-counts Claude's tokenizer (high-entropy
     base64 included), and trusting the lower number lets an oversized prompt
     slip past the trigger into the fatal reactive path. The entropy heuristic
     is only the fallback when the local tokenizer fails; it never inflates a
     tokenizer count.
"""
from __future__ import annotations

import pytest

from tests.compaction.test_compaction_history_wire import compact as compact

from lib.tasks_pkg.compaction._tokens import (
    _compaction_trigger_threshold,
    _count_tokens_authoritative,
)

pytestmark = pytest.mark.unit


@pytest.mark.usefixtures('compact')
@pytest.mark.parametrize('mode', ['manual', 'window', 'economic'])
def test_only_economic_compaction_requires_the_foldable_region_estimate(monkeypatch, mode):
    from copy import deepcopy
    from lib.tasks_pkg.compaction._layer2 import _compact as owner

    cold = 'economic-estimate-only-cold-evidence'
    messages = [
        {'role': 'system', 'content': 'Preserve scoped policy.'},
        {'role': 'user', 'content': 'Complete the scoped work.'},
        {'role': 'assistant', 'content': (cold + ' ') * 1000},
        {'role': 'user', 'content': 'Continue the remaining work.'},
    ]
    original = deepcopy(messages)
    estimate = owner._estimate_total_tokens

    class EconomicEstimateRequested(RuntimeError):
        pass

    def count(rows):
        if (any(cold in str(row.get('content')) for row in rows)
                and not any(row.get('role') == 'system' for row in rows)):
            raise EconomicEstimateRequested('foldable-only economic estimate')
        return estimate(rows)

    monkeypatch.setattr(owner, '_estimate_total_tokens', count)
    meta = {}
    options = dict(
        preserve_budget_tokens=1, _result_meta=meta,
        _proactive_economic=mode != 'manual',
        _message_tokens_before=2_000_000 if mode == 'window' else 50_000,
        _compaction_trigger='window' if mode == 'window' else 'manual',
        _dispatch_prompt_measure=lambda candidate: 1,
        _dispatch_prompt_target=1_000_000,
    )
    task = {'id': 'economic-estimate-guard', '_userId': 41, 'config': {}}
    if mode == 'economic':
        with pytest.raises(EconomicEstimateRequested):
            owner.execute_compact_tool(messages, task, **options)
        assert messages == original and meta['compacted'] is False
    else:
        owner.execute_compact_tool(messages, task, **options)
        assert meta['compacted'] is True
        assert meta['projected_summary_usage_tokens'] == 0
        assert meta['economics'] is None


@pytest.mark.unit
def test_high_entropy_claude_request_is_counted_in_claude_units():
    # A transcript full of high-entropy base64: Tofu's tiktoken count is
    # far below what Claude's tokenizer reports for it.
    import base64
    import math
    import os

    from lib.model_info.token_units import token_unit_fact
    from lib.token_counter import count_tokens

    blob = base64.b64encode(os.urandom(60_000)).decode()
    msgs = [
        {'role': 'system', 'content': 'sys'},
        {'role': 'user', 'content': 'analyze this file'},
        {'role': 'tool', 'name': 'read_files', 'tool_call_id': 't1',
         'content': f'File: data.b64\n\n{blob}'},
    ]
    model = 'aws.claude-opus-4.8'
    task = {'config': {'model': model}, 'convId': 'gate_floor'}

    gate, method = _count_tokens_authoritative(msgs, task)

    local = count_tokens(msgs, model=model, mode='tiktoken')['tokens']
    assert method == 'tiktoken+measured_bound'
    assert gate == math.ceil(token_unit_fact(model).maximum * local) > local


@pytest.mark.unit
def test_entropy_heuristic_never_inflates_a_tokenizer_count(monkeypatch):
    """A local tokenizer count is not raised by the message heuristic.

    Regression for conv=msn5s9y58cwopu: R11 measured 111,552 tokens, while the
    message heuristic estimated 164,562 and falsely crossed the 128K economic
    trigger. The heuristic is only the fallback when the tokenizer fails.
    """
    import lib.token_counter as token_counter
    import lib.tasks_pkg.compaction._tokens as token_mod

    messages = [{'role': 'user', 'content': 'x' * 500_000}]
    monkeypatch.setattr(
        token_counter, 'count_tokens',
        lambda *a, **k: {'tokens': 111_552, 'method': 'tiktoken'})
    monkeypatch.setattr(
        token_mod, '_estimate_total_tokens',
        lambda _m: pytest.fail('the gate scanned the message heuristic'))

    measurement = {}
    count, method = _count_tokens_authoritative(
        messages,
        # gpt-5.6-sol counts in o200k, which no measured fact describes.
        {'config': {'model': 'gpt-5.6-sol'}, 'convId': 'measured-wins'},
        measurement_out=measurement,
    )

    assert (count, method) == (111_552, 'tiktoken+local_unbounded')
    assert measurement['gate_tokens'] == measurement['local_tokens'] == 111_552
    assert measurement['message_tokens'] == 111_552
    assert measurement['token_units'] == {
        'model': 'gpt-5.6-sol', 'source': 'local_unbounded',
        'localTokens': 111_552, 'coldBoundTokens': 111_552,
        'family': 'gpt', 'bounded': False}


@pytest.mark.unit
def test_counter_failure_reuses_single_message_estimate(monkeypatch):
    """The fallback result and conservative gate floor share one scan."""
    import lib.token_counter as token_counter
    import lib.tasks_pkg.compaction._tokens as token_mod

    estimate_calls = []

    def estimate(messages):
        estimate_calls.append(messages)
        return 321

    monkeypatch.setattr(
        token_counter, 'count_tokens',
        lambda *a, **k: (_ for _ in ()).throw(RuntimeError('offline')))
    monkeypatch.setattr(token_mod, '_estimate_total_tokens', estimate)

    measurement = {}
    count, method = _count_tokens_authoritative(
        [{'role': 'user', 'content': 'hello'}],
        {'config': {'model': 'gpt-4o'}, 'convId': 'fallback-once'},
        measurement_out=measurement,
    )

    # A heuristic estimate is no tiktoken count: no measured fact applies.
    assert (count, method) == (321, 'heuristic_fallback+local_unbounded')
    assert len(estimate_calls) == 1
    assert measurement['message_tokens'] == 321


def test_general_gate_measurement_does_not_collect_identity_hints(monkeypatch):
    import lib.token_counter as token_counter

    observed_measurement_sinks = []

    def count(*args, **kwargs):
        observed_measurement_sinks.append(kwargs.get('measurement_out'))
        return {'tokens': 123, 'method': 'tiktoken'}

    monkeypatch.setattr(token_counter, 'count_tokens', count)
    measurement = {}

    _count_tokens_authoritative(
        [{'role': 'user', 'content': 'hello'}],
        {'config': {'model': 'gpt-5.6-sol'}},
        measurement_out=measurement,
    )

    assert observed_measurement_sinks == [None]
    assert measurement['gate_tokens'] >= 123


@pytest.mark.unit
def test_counter_failure_still_counts_the_selected_tool_surface(monkeypatch):
    """The declared full-request contract also holds on local degradation."""
    import lib.context_telemetry as context_telemetry
    import lib.token_counter as token_counter
    import lib.tasks_pkg.compaction._tokens as token_mod

    estimate_calls = []
    monkeypatch.setattr(
        token_counter, 'count_tokens',
        lambda *a, **k: (_ for _ in ()).throw(RuntimeError('offline')))
    monkeypatch.setattr(
        token_mod,
        '_estimate_total_tokens',
        lambda messages: estimate_calls.append(messages) or 321,
    )
    monkeypatch.setattr(
        context_telemetry, 'tool_schema_tokens',
        lambda tools, *, model='': 79,
    )

    count, method = _count_tokens_authoritative(
        [{'role': 'user', 'content': 'hello'}],
        {'config': {'model': 'gpt-4o'}, 'convId': 'fallback-tools'},
        tool_schema=[{'type': 'function'}],
    )

    assert (count, method) == (400, 'heuristic_fallback+local_unbounded')
    assert len(estimate_calls) == 1


@pytest.mark.unit
def test_gate_includes_tool_schema():
    # Identical messages; only difference is a fat tool schema stashed on
    # the task. The gate must count more tokens WITH the schema.
    msgs = [
        {'role': 'system', 'content': 'sys'},
        {'role': 'user', 'content': 'hello'},
    ]
    fat_tools = [{
        'type': 'function',
        'function': {
            'name': f'tool_{i}',
            'description': 'A very thoroughly documented tool. ' * 40,
            'parameters': {
                'type': 'object',
                'properties': {f'p{j}': {'type': 'string',
                                         'description': 'param ' * 20}
                               for j in range(8)},
            },
        },
    } for i in range(30)]

    base = {'config': {'model': 'gpt-4o'}, 'convId': 'gate_tools_off'}
    with_tools = {'config': {'model': 'gpt-4o'}, 'convId': 'gate_tools_on',
                  '_tool_schema': fat_tools}

    n_off, _ = _count_tokens_authoritative(msgs, base)
    n_on, _ = _count_tokens_authoritative(msgs, with_tools)

    assert n_on > n_off, (n_on, n_off)


@pytest.mark.unit
def test_gate_no_tool_schema_key_is_safe():
    # Missing/empty _tool_schema must not raise and must still return a count.
    msgs = [{'role': 'user', 'content': 'hi there ' * 50}]
    task = {'config': {'model': 'gpt-4o'}, 'convId': 'gate_no_tools'}
    n, method = _count_tokens_authoritative(msgs, task)
    assert n > 0 and isinstance(method, str)


@pytest.mark.unit
@pytest.mark.parametrize('model', ['kimi-k3', 'deepseek-v4.1-flash-1017'])
@pytest.mark.parametrize('legacy_target', [None, 0, 128_000, 300_000, 2_000_000])
def test_window_policy_does_not_accept_a_second_economic_target(
        monkeypatch, model, legacy_target):
    # Old presets/environment must not silently reactivate early summaries on
    # flat-priced routes.
    monkeypatch.setenv('TOFU_WORKING_CONTEXT_TOKENS', '96000')
    effective, safety, economic = _compaction_trigger_threshold(
        {'config': {'model': model,
                    'compaction': {'workingSetTokens': legacy_target}}},
        context_limit=1_000_000)
    assert effective == safety
    assert safety > 300_000
    assert economic == 0


@pytest.mark.unit
@pytest.mark.parametrize(('role_marker', 'expected_effective'), [
    ({'_coordinatorDispatchScope': {'project_path': '/project'}}, 180_000),
    ({'_projectDispatchRole': {'mode': 'coordinator',
                               'coordinatorScope': {'project_path': '/project'}}}, 180_000),
    ({'config': {'_coordinatorProvision': 'provision'}}, 180_000),
    ({'_projectDispatchRole': {'mode': 'project', 'coordinatorScope': None},
      'config': {'model': 'deepseek-v4.1-flash-1017'}}, 327_600),
    ({'config': {'model': 'deepseek-v4.1-flash-1017'}}, 327_600),
])
def test_only_a_dispatch_only_coordinator_gets_a_smaller_working_set(
        role_marker, expected_effective):
    task = {'config': {'model': 'deepseek-v4.1-flash-1017'}, **role_marker}
    actual, safety, economic = _compaction_trigger_threshold(
        task, context_limit=500_000)
    assert safety == 327_600
    assert actual == expected_effective
    assert economic == (180_000 if expected_effective == 180_000 else 0)


@pytest.mark.unit
@pytest.mark.parametrize(('model', 'context_limit', 'expected_effective'), [
    ('gpt-6.1-terra', 500_000, 272_000),
    ('gpt-6.2-sol', 1_050_000, 272_000),
    ('gpt-5.6-sol', 1_050_000, 272_000),
    ('muse-ember-1.0', 1_048_576, 200_000),
    # Legacy 32K tier is at or below MICRO_HOT_TAIL_TOKENS (48K), so it must
    # not force compaction below the live tool hot tail.
    ('qwen3-coder-plus', 1_000_000, 777_600),
])
def test_provider_pricing_tier_cliff_bounds_automatic_compaction(
        model, context_limit, expected_effective):
    effective, safety, working_set = _compaction_trigger_threshold(
        {'config': {'model': model}}, context_limit=context_limit)
    assert effective == expected_effective
    if expected_effective < safety:
        assert working_set == expected_effective
    else:
        assert working_set == 0


@pytest.mark.unit
def test_flat_provider_override_removes_pricing_tier_compaction_cliff():
    from lib.pricing import clear_provider_pricing, set_provider_pricing

    set_provider_pricing('flat-gateway', 'gpt-6.1-terra', {
        'input': 1.0, 'output': 5.0, 'cacheReadMul': 0.05, 'cacheWriteMul': 1.25})
    try:
        effective, safety, working_set = _compaction_trigger_threshold(
            {'provider_id': 'flat-gateway', 'config': {'model': 'gpt-6.1-terra'}},
            context_limit=500_000)
    finally:
        clear_provider_pricing('flat-gateway')
    assert (effective, safety, working_set) == (327_600, 327_600, 0)


@pytest.mark.unit
def test_coordinator_working_set_wins_over_higher_pricing_tier_cliff():
    # Coordinator 180K still beats GPT-6.1-Terra's 272K pricing tier, including
    # on a bound Coordinator continuation Turn.
    task = {
        '_projectDispatchRole': {'mode': 'coordinator',
                                 'coordinatorScope': {'project_path': '/project'}},
        'config': {'model': 'gpt-6.1-terra'},
    }
    effective, safety, working_set = _compaction_trigger_threshold(
        task, context_limit=500_000)
    assert (effective, safety, working_set) == (180_000, 327_600, 180_000)


@pytest.mark.unit
@pytest.mark.parametrize(('task_fixture', 'expected_threshold'), [
    ({'id': 'tier-run', 'convId': 'worker-tier', '_userId': 1,
      'config': {'model': 'gpt-6.1-terra'}}, 272_000),
    ({'id': 'coord-cont', 'convId': 'coord-conv', '_userId': 1,
      '_projectDispatchRole': {'mode': 'coordinator',
                               'coordinatorScope': {'project_path': '/project'}},
      'config': {'model': 'deepseek-v4.1-flash-1017'}}, 180_000),
])
def test_coordinator_and_tier_triggers_are_not_vetoed_by_one_round_roi(
        monkeypatch, task_fixture, expected_threshold):
    from lib.tasks_pkg.compaction._layer2 import _compact as l2

    captured = {}

    def _fake_execute(messages, task=None, **kwargs):
        captured['proactive_economic'] = kwargs['_proactive_economic']
        captured['trigger'] = kwargs['_compaction_trigger']
        captured['preserve'] = kwargs['preserve_budget_tokens']
        kwargs['_result_meta'].update({'compacted': True,
                                       'tokens_before': expected_threshold + 3_000,
                                       'msgs_before': len(messages), 'archive_id': None})
        return 'ok'

    monkeypatch.setattr(l2, '_should_force_compact', lambda *_a, **_k: True)
    monkeypatch.setattr(l2, 'execute_compact_tool', _fake_execute)
    assert l2.force_compact_if_needed(
        [{'role': 'user', 'content': 'go'}], task=dict(task_fixture)) is True
    assert captured['proactive_economic'] is False
    assert captured['trigger'] == 'working_set'
    assert captured['preserve'] == int(expected_threshold * 0.30)


def test_coordinator_working_set_bounds_a_larger_fallback_window():
    # A 1M fallback route must not expand the same Coordinator transcript to
    # its 777,600 safety ceiling; the role working set still compacts at 180K.
    task = {'_coordinatorDispatchScope': {'project_path': '/project'},
            'config': {'model': 'deepseek-v4.1-flash-1017'}}
    effective, safety, economic = _compaction_trigger_threshold(
        task, context_limit=1_000_000)
    assert (effective, safety, economic) == (180_000, 777_600, 180_000)


@pytest.mark.unit
@pytest.mark.parametrize(('prompt_tokens', 'expected'), [
    (150_000, False), (300_000, False), (900_000, True),
])
def test_waiting_uses_window_pressure_even_with_a_legacy_economic_override(
        monkeypatch, prompt_tokens, expected):
    from lib.tasks_pkg.compaction import _tokens as owner

    monkeypatch.setenv('TOFU_WORKING_CONTEXT_TOKENS', '128000')
    monkeypatch.setattr(owner, '_get_context_limit', lambda task: 1_000_000)
    monkeypatch.setattr(owner, '_count_tokens_authoritative',
                        lambda *a, **k: (prompt_tokens, 'provider_exact'))
    assert owner._should_force_compact(
        [{'role': 'user', 'content': 'Continue the authorized task.'}],
        {'id': 'timing-test', 'convId': 'timing-test',
         'config': {'compaction': {'workingSetTokens': 128_000}}}) is expected
