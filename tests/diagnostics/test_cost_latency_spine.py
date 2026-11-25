"""The cost/latency spine measures what it claims and never invents a missing value."""
import json

import pytest

from scripts import cost_latency_spine as spine

pytestmark = pytest.mark.unit

H = 3_600_000
T0 = 1_795_000_000_000  # an arbitrary epoch-ms anchor inside the synthetic windows


def _round(round_number, *, prompt=1000, completion=50, cached=None, cost=0.001,
           latency=1200, tools=(), retries=0, attempt=1, ts=None):
    usage = {'prompt_tokens': prompt, 'completion_tokens': completion,
             'stream_elapsed_ms': latency,
             '_dispatch': {'429_retries': retries, 'attempt': attempt}}
    if cached is not None:
        usage['cache_read_tokens'] = cached
    row = {'round': round_number, 'usage': usage,
           'requestTimestampMs': T0 + round_number * 1000 if ts is None else ts}
    if cost is not None:
        row['cost'] = {'costUsd': cost}
    if tools:
        row['toolCalls'] = list(tools)
    return row


def _turn(conversation, rounds, *, kind='reply', status='completed', created=T0):
    return (conversation, kind, status, created,
            json.dumps({'apiRounds': rounds}) if rounds is not None else json.dumps({}))


def _collect(rows, since=T0 - H, until=T0 + H):
    return spine.collect_turns(rows, since_ms=since, until_ms=until)


def test_round_category_follows_what_caused_it():
    rows = [_turn('mwabc', [
        _round(1, tools=('read_files',)),
        _round(2, tools=('run_command',)),
        _round(3, tools=()),
        _round(4),
    ])]
    buckets, _, _, _ = _collect(rows)
    assert buckets['conversation.turn_initial'].samples == 1
    assert buckets['agent.tool_round'].samples == 2  # rounds 2 and 3 follow tool output
    assert buckets['agent.continuation_round'].samples == 1  # round 4 follows a no-tool round


def test_missing_cache_count_is_unavailable_not_a_miss():
    rows = [_turn('mwabc', [_round(1, prompt=1000, cached=None)])]
    buckets, _, _, _ = _collect(rows)
    cell = buckets['conversation.turn_initial'].as_dict()
    assert cell['input_tokens'] == 1000
    assert cell['cached_tokens'] is None
    assert cell['cache_hit_ratio'] is None
    assert 'cached_tokens' in cell['unavailable']
    assert cell['evidence']['cached_tokens'] == '0/1'


def test_missing_price_and_output_stay_missing():
    rows = [_turn('mwabc', [_round(1, cost=None, completion=None)])]
    buckets, _, _, _ = _collect(rows)
    cell = buckets['conversation.turn_initial'].as_dict()
    assert cell['cost_usd'] is None
    assert cell['output_tokens'] is None
    assert {'cost_usd', 'output_tokens'} <= set(cell['unavailable'])


def test_recorded_cost_sums_and_percentiles_use_nearest_rank():
    rows = [_turn('mwabc', [_round(1, cost=0.25, latency=100),
                            _round(2, cost=0.75, latency=300, tools=('x',))])]
    buckets, _, _, _ = _collect(rows)
    cell = buckets['conversation.turn_initial'].as_dict()
    assert cell['cost_usd'] == 0.25
    assert cell['latency_ms'] == {'p50': 100.0, 'p95': 100.0}
    assert spine._pct([1, 2, 3, 4], 0.95) == 4


def test_window_excludes_rounds_outside_it_and_quality_counts_outcomes():
    rows = [
        _turn('mwabc', [_round(1)], created=T0),
        _turn('worker-x', [_round(1)], kind='reply', status='failed', created=T0),
        _turn('coordinator-y', None, kind='reply', status='failed', created=T0),
        _turn('mwold', [_round(1, ts=T0 - 10 * H)], created=T0 - 10 * H),
    ]
    buckets, lanes, models, quality = _collect(rows)
    assert buckets['conversation.turn_initial'].samples == 2
    assert quality['by_lane']['chat']['turns'] == 1
    assert quality['by_lane']['chat']['completed'] == 1
    assert quality['by_lane']['worker']['failed'] == 1
    assert quality['by_lane']['worker']['metered_turns'] == 1
    assert lanes['chat'].samples == 1
    assert models['?'].samples == 2


def test_compare_reports_unavailable_instead_of_zero():
    before = {'window': {'since': 'a', 'until': 'b'},
              'categories': {'translation': {'samples': 2, 'input_tokens': None,
                                             'cached_tokens': None, 'output_tokens': 10,
                                             'cost_usd': None, 'latency_ms': {'p50': 5.0, 'p95': 9.0}}},
              'quality': {'by_lane': {}, 'by_category': {}}}
    after = {'window': {'since': 'c', 'until': 'd'},
             'categories': {'translation': {'samples': 4, 'input_tokens': None,
                                            'cached_tokens': None, 'output_tokens': 15,
                                            'cost_usd': None, 'latency_ms': {'p50': 6.0, 'p95': 12.0}}},
             'quality': {'by_lane': {}, 'by_category': {}}}
    result = spine.compare(before, after)
    translation = result['categories']['translation']
    assert translation['output_tokens'] == {'base': 10, 'current': 15,
                                            'delta': 5, 'pct': 50.0}
    assert translation['input_tokens']['delta'] is None
    assert translation['cost_usd']['delta'] is None
    assert translation['cost_usd']['note'].startswith('unavailable')


def test_compare_includes_success_and_retry_quality_gate():
    before = {'window': {}, 'categories': {},
              'quality': {'by_lane': {'chat': {'completed': 9, 'failed': 1,
                                               'interrupted': 0, 'running': 0}},
                          'by_category': {'agent.tool_round': {
                              'rounds': 100, 'retried_rounds': 5, 'zero_output_rounds': 0}}}}
    after = {'window': {}, 'categories': {},
             'quality': {'by_lane': {'chat': {'completed': 8, 'failed': 2,
                                              'interrupted': 0, 'running': 0}},
                         'by_category': {'agent.tool_round': {
                             'rounds': 100, 'retried_rounds': 2, 'zero_output_rounds': 1}}}}
    result = spine.compare(before, after)
    assert result['quality']['lanes']['chat']['success_ratio']['base'] == 0.9
    assert result['quality']['lanes']['chat']['success_ratio']['current'] == 0.8
    assert result['quality']['lanes']['chat']['success_ratio']['delta_points'] == pytest.approx(-10.0)
    retry = result['quality']['categories']['agent.tool_round']['retry_ratio']
    assert retry['delta_points'] == pytest.approx(-3.0)


def test_log_categories_use_only_recorded_fields():
    lines = [
        "2026-11-24 10:00:00 [INFO] lib.conversations.title_gen [tofu-durable_0]: "
        "[TitleGen] attempt=1/2 model=deepseek-v4.1-flash finish=stop "
        "tokens[prompt=120 comp=8 reason=0] raw_chars=12 raw_lines=1 elapsed=1.5s "
        "raw_preview='x' clean_title='x'",
        "2026-11-24 10:01:00 [INFO] lib.tasks_pkg.compaction._compaction_usage "
        "[tofu-durable_0]: [CompactUsage] conv=mwabc +L2 call: prompt=9000 completion=400",
        "2026-11-24 10:02:00 [INFO] lib.tasks_pkg.compaction._tokens [tofu-durable_0]: "
        "[Compact] Force-compact TRIGGERED  conv=mwabc  tokens=780427 > threshold=777600",
        "2026-11-24 10:03:00 [INFO] lib.daily_report.conversations [tofu-scheduled-system-1]: "
        "[DailyReport] Calling LLM for 2026-11-23 (21 convs, 0 carryover, ~9630 chars)",
        '2026-11-24 10:04:00 [INFO] lib.llm.diagnostic_timing [tofu-translate-1]: '
        '[Translation:timing] {"event":"phase_complete","timing_id":"abc","kind":"engine",'
        '"phase":"dispatch_total","duration_ms":250.5,"outcome":"ok"}',
        '2026-11-24 10:04:01 [INFO] lib.llm.diagnostic_timing [tofu-translate-1]: '
        '[Translation:timing] {"event":"phase_complete","timing_id":"abc","kind":"engine",'
        '"phase":"response_usage","output_tokens":42,"model":"deepseek-v4.1-flash"}',
        "2026-11-24 10:05:00 [INFO] lib.tasks_pkg.orchestrator._completion_observers "
        "[tofu-durable_0]: [Task:x] ■ DONE conv=mwabc model=deepseek-v4.1-flash rounds=3 "
        "finish=stop cache_write=0 cache_read=100 cost=¥0.500 elapsed=12.0s",
    ]
    triggers = {'compaction': 0}
    buckets, done = spine.collect_logs(iter(lines), triggers=triggers)
    title = buckets['title_generation'].as_dict()
    assert title['samples'] == 1 and title['input_tokens'] == 120
    assert title['output_tokens'] == 8 and title['latency_ms']['p50'] == 1500.0
    assert title['cached_tokens'] is None and 'cached_tokens' in title['unavailable']
    assert title['cost_usd'] is not None and 'upper bound' in title['cost_basis']
    compaction = buckets['compaction'].as_dict()
    assert compaction['samples'] == 1 and compaction['input_tokens'] == 9000
    assert triggers['compaction'] == 1
    translation = buckets['translation'].as_dict()
    assert translation['samples'] == 1 and translation['output_tokens'] == 42
    assert translation['latency_ms']['p50'] == 250.5
    assert translation['input_tokens'] is None and translation['cost_usd'] is None
    daily = buckets['daily_report'].as_dict()
    assert daily['samples'] == 1 and daily['input_tokens'] is None
    assert done['lines'] == 1 and done['priced'] == 1 and done['cost_cny'] == 0.5


def test_gaps_name_the_missing_metering():
    buckets = {name: spine.Bucket() for name in spine.CATEGORY_ORDER}
    gaps = spine._gaps(buckets, {'by_category': {}})
    joined = '\n'.join(gaps)
    assert 'compaction/summary' in joined and 'not separable' in joined
    assert 'translation: input tokens and price are not logged' in joined
    assert 'title_generation' in joined and 'cached_tokens' in joined
    assert 'daily_report' in joined and 'not its usage' in joined