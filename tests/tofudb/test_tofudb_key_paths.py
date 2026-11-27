"""The key-path benchmark's receipts are analyzable without running an engine.

The script itself is a measurement tool (no wall-clock assertions). These
specifications pin the parts a reader relies on: every case's payload is a real
semantic operation with the contract's identity fields, one sample per repeat
after an untimed warmup, and summaries that keep the raw distribution shape.
"""
import pytest

from benchmarks import tofudb_key_paths as key_paths

pytestmark = pytest.mark.unit


def test_turn_case_payloads_carry_one_identity_per_repeat():
    payload = key_paths.turn_append('conv', 7, 5_000)
    assert payload['turn_id'] == 'conv_turn_000007'
    assert payload['command_id'] == 'conv_cmd_000007'
    assert payload['conversation_id'] == 'conv'
    assert payload['projection']['content'].startswith('round 7 ')
    assert payload['now'] == payload['created_at'] == 5_000
    # Replays of one index name the same Turn; distinct indexes never collide.
    assert key_paths.turn_append('conv', 7, 5_000) == payload
    assert key_paths.turn_append('conv', 8, 5_001)['turn_id'] != payload['turn_id']


def test_conversation_and_swarm_and_fact_fixtures_are_deterministic_and_scoped():
    assert key_paths.conversation_create('c') == key_paths.conversation_create('c')
    assert key_paths.conversation_create('c')['user_id'] == key_paths.OWNER_ID
    session = key_paths.swarm_session('k', 'c', 3, 10)
    assert [spec['agent_id'] for spec in session['specs']] == ['a0', 'a1', 'a2']
    checkpoint = key_paths.swarm_checkpoint('k', 2, 11)
    assert checkpoint['checkpoint_id'] == 'c2'
    assert key_paths.fact_value(3) == key_paths.fact_value(3)
    assert key_paths.fact_value(3) != key_paths.fact_value(4)


def test_summary_keeps_percentiles_and_exact_response_size_range():
    samples = [1.0, 2.0, 3.0, 4.0, 100.0]
    summary = key_paths.summarize(samples, [10, 20, 30, 40, 50])
    assert summary['p50_ms'] == 3.0
    assert summary['max_ms'] == 100.0
    assert summary['mean_ms'] == pytest.approx(22.0)
    assert summary['ops_per_sec'] > 0
    assert summary['response_json_bytes'] == {'min': 10, 'max': 50, 'median': 30}
    with pytest.raises(ValueError):
        key_paths.summarize([], [])
    with pytest.raises(ValueError, match='one response size per sample'):
        key_paths.summarize([1.0, 2.0], [10])


def test_measure_case_takes_one_untimed_warmup_and_repeats_samples():
    calls = []

    class Engine:
        def execute(self, operation, payload, command):
            calls.append((operation, payload['index'], command))
            return {'index': payload['index'], 'bytes': 'x' * 8}

    summary = key_paths.measure_case(
        Engine(), 'record.put', lambda index: {'index': index}, command=True, repeats=3)
    assert [call[1] for call in calls] == [0, 1, 2, 3]
    assert all(call[2] is True for call in calls)
    assert summary['response_json_bytes']['min'] == summary['response_json_bytes']['max']


def test_render_reports_every_case_and_authority_growth():
    receipt = {
        'engine': 'tofudb', 'durability': 'normal', 'scale': 'small',
        'engine_source_sha256': 'a' * 64,
        'cases': {'turn.list': {'p50_ms': 1.0, 'p95_ms': 2.0, 'p99_ms': 3.0,
                                'ops_per_sec': 100.0}},
        'authority_bytes': {'after_start': 1024},
    }
    rendered = key_paths.render(receipt)
    assert 'engine=tofudb durability=normal scale=small source=aaaaaaaaaaaa' in rendered
    assert 'turn.list' in rendered and 'ops/s' in rendered
    assert 'authority bytes after_start' in rendered


def test_scales_declare_growing_corpora_and_repeats():
    assert key_paths.SCALES['small']['history_turns'] < key_paths.SCALES['medium']['history_turns']
    for scale in key_paths.SCALES.values():
        assert scale['repeats'] >= 1 and scale['rounds'] >= 1
        assert scale['swarm_agents'] >= 1 and scale['facts'] >= 1
