#!/usr/bin/env python3
"""Per-request-category cost and latency spine: read-only before/after evidence.

Responsibility: one reusable measurement over metering Tofu already records, so
every optimization can answer "what changed, by how much" with numbers instead
of a claim. It adds no product behaviour, writes nothing, calls no provider and
has no setting of its own.

Sources (both existing, neither invented here):

* **Turn projections** (``storage_conversation_turns.projection_json``, the same
  rows the cost panel and ``docs/METRICS.md`` M6 read). Each settled assistant
  Turn carries per-API-round ``usage`` (``prompt_tokens``,
  ``completion_tokens``, ``cache_read_tokens``, ``stream_elapsed_ms``) and the
  product's own per-round price snapshot (``cost.costUsd``, priced by
  ``lib/pricing`` / ``lib/cost.py``). Rounds are classified by what caused
  them: the first round of a Turn, a round that follows tool output, or a
  continuation round with no preceding tool call.
* **Application log** (``logs/app.log*``, rotations included) for model work
  that is not a conversation Turn: translation (``[Translation:timing]``
  dispatches on translation threads), title generation (``[TitleGen]``),
  compaction (``[CompactUsage]``, ``[Compact] Force-compact TRIGGERED``,
  ``[ManualCompact]``) and the daily report (``[DailyReport] Calling LLM``).

Every field a source does not record is reported as ``null`` and named in
``unavailable`` / the printed gaps. Nothing is back-filled with an estimate:
a missing ``cache_read_tokens`` is excluded from the cache-hit ratio instead of
counted as a miss, and a missing price stays missing. The one place a price is
computed is title generation, where the log records prompt/completion tokens
but no cache evidence; that cost is labelled
``catalog_price_from_recorded_tokens`` and prices every prompt token at the
uncached rate, so it is an upper bound, not a meter.

Entry:
    PYTHONPATH=$PWD .venv/bin/python3 scripts/cost_latency_spine.py \\
        --since '2026-11-24 00:00:00' --until '2026-11-26 00:00:00' \\
        [--logs] [--db PATH] [--logs-dir PATH] [--json] [--save PATH] \\
        [--base-since TS --base-until TS | --compare-to PATH]

Comparison: ``--base-since/--base-until`` measures a second window in the same
run; ``--compare-to`` replays a report saved earlier (e.g. before a change,
possibly on the previous commit). Both print base → current, absolute delta and
percent change per category and metric.

Exit: 0 report printed (gaps are part of it); 2 invalid usage or unreadable
source.

Read-only contract: the SQLite handle is opened ``mode=ro``; log files are
opened for reading. ``--save`` is the only write and happens only when asked.
"""
from __future__ import annotations

import argparse
import datetime as dt
import json
import math
import re
import sqlite3
import sys
from dataclasses import dataclass, field
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_DB = REPO_ROOT / 'data' / 'tofu.db'
DEFAULT_LOGS = REPO_ROOT / 'logs'
STAMP = '%Y-%m-%d %H:%M:%S'

TURN_CATEGORIES = (
    'conversation.turn_initial',
    'agent.tool_round',
    'agent.continuation_round',
)
LOG_CATEGORIES = (
    'translation',
    'title_generation',
    'compaction',
    'daily_report',
)
CATEGORY_ORDER = TURN_CATEGORIES + LOG_CATEGORIES
METRICS = ('samples', 'input_tokens', 'cached_tokens', 'output_tokens',
           'cost_usd', 'p50_ms', 'p95_ms', 'cache_hit_ratio')

_TRANSLATION_MARK = '[Translation:timing] '  # emitted only inside an admitted translation scope
_TITLE = re.compile(
    r'\[TitleGen\] attempt=(\d+)/(\d+) model=(\S+) finish=(\S+) '
    r'tokens\[prompt=(\d+) comp=(\d+) reason=(\d+)\] .*?elapsed=([0-9.]+)s')
_COMPACT_USAGE = re.compile(
    r'\[CompactUsage\] conv=(\S+) \+(\S+) call: prompt=(\S+) completion=(\S+)')
_COMPACT_TRIGGER = '[Compact] Force-compact TRIGGERED'
_MANUAL_SUMMARY = re.compile(
    r'\[ManualCompact\] conv=(\S+) summary LLM call: ([0-9.]+) ms')
_DAILY = re.compile(r'\[DailyReport\] Calling LLM for (\S+)')
_DONE = re.compile(
    r'\[Task:[^\]]+\] ■ DONE conv=(\S+) model=(\S+) rounds=(\d+) '
    r'finish=(\S+) cache_write=(\d+) cache_read=(\d+) cost=(\S+) elapsed=([0-9.]+)s')


def _int(value):
    return value if type(value) is int else None


def _num(value):
    return value if isinstance(value, (int, float)) and not isinstance(value, bool) else None


def _pct(values, quantile):
    """Nearest-rank percentile (same convention as docs/METRICS.md M3)."""
    if not values:
        return None
    ordered = sorted(values)
    rank = max(0, math.ceil(quantile * len(ordered)) - 1)
    return ordered[min(rank, len(ordered) - 1)]


def _stamp_to_ms(value):
    try:
        return int(dt.datetime.strptime(value, STAMP).timestamp() * 1000)
    except ValueError as error:
        raise argparse.ArgumentTypeError(
            'use YYYY-MM-DD HH:MM:SS (local time, as logs stamp it)') from error


@dataclass
class Bucket:
    """Exact sums plus per-field evidence counts. Never fills a missing value."""

    samples: int = 0
    input_tokens: int = 0
    cached_tokens: int = 0
    output_tokens: int = 0
    cost_usd: float = 0.0
    latencies: list = field(default_factory=list)
    input_n: int = 0
    cached_n: int = 0
    output_n: int = 0
    cost_n: int = 0
    cache_pairs: list = field(default_factory=list)
    cost_basis: str | None = None

    def add(self, *, input_tokens=None, cached_tokens=None, output_tokens=None,
            cost_usd=None, latency_ms=None, cost_basis=None):
        self.samples += 1
        if input_tokens is not None:
            self.input_tokens += input_tokens
            self.input_n += 1
        if cached_tokens is not None:
            self.cached_tokens += cached_tokens
            self.cached_n += 1
        if input_tokens is not None and cached_tokens is not None:
            self.cache_pairs.append((cached_tokens, input_tokens))
        if output_tokens is not None:
            self.output_tokens += output_tokens
            self.output_n += 1
        if cost_usd is not None:
            self.cost_usd += cost_usd
            self.cost_n += 1
        if latency_ms is not None:
            self.latencies.append(latency_ms)
        if cost_basis:
            self.cost_basis = cost_basis

    def as_dict(self):
        evidence = {name: f'{count}/{self.samples}' for name, count in (
            ('input_tokens', self.input_n), ('cached_tokens', self.cached_n),
            ('output_tokens', self.output_n), ('cost_usd', self.cost_n),
            ('latency_ms', len(self.latencies)))}
        unavailable = []
        if not self.samples:
            unavailable = ['all fields: no samples in this window']
        else:
            for name in ('input_tokens', 'cached_tokens', 'output_tokens',
                         'cost_usd', 'latency_ms'):
                if evidence[name].startswith('0/'):
                    unavailable.append(name)
        hit = (sum(c for c, _ in self.cache_pairs) / sum(i for _, i in self.cache_pairs)
               if self.cache_pairs and sum(i for _, i in self.cache_pairs) else None)
        return {
            'samples': self.samples,
            'input_tokens': self.input_tokens if self.input_n else None,
            'cached_tokens': self.cached_tokens if self.cached_n else None,
            'output_tokens': self.output_tokens if self.output_n else None,
            'cost_usd': round(self.cost_usd, 6) if self.cost_n else None,
            'latency_ms': ({'p50': round(_pct(self.latencies, 0.50), 1),
                            'p95': round(_pct(self.latencies, 0.95), 1)}
                           if self.latencies else None),
            'cache_hit_ratio': round(hit, 4) if hit is not None else None,
            'evidence': evidence,
            'cost_basis': self.cost_basis,
            'unavailable': unavailable,
        }


def _lane(conversation_id):
    if conversation_id.startswith('worker-'):
        return 'worker'
    if conversation_id.startswith('coordinator-'):
        return 'coordinator'
    if conversation_id.startswith('mw'):
        return 'chat'
    return 'other'


def _round_category(round_, previous):
    if _int(round_.get('round')) == 1:
        return 'conversation.turn_initial'
    if previous and previous.get('toolCalls'):
        return 'agent.tool_round'
    return 'agent.continuation_round'


def _round_tokens(round_):
    usage = round_.get('usage') or {}
    prompt = _int(usage.get('prompt_tokens'))
    completion = _int(usage.get('completion_tokens'))
    cached = _int(usage.get('cache_read_tokens'))
    if cached is None:
        cached = _int((usage.get('prompt_tokens_details') or {}).get('cached_tokens'))
    return prompt, cached, completion, usage


def collect_turns(rows, *, since_ms, until_ms):
    """Fold Turn projections into per-category buckets plus a quality block."""
    buckets = {name: Bucket() for name in TURN_CATEGORIES}
    lanes = {}
    models = {}
    quality = {'by_lane': {}, 'by_category': {}, 'notes': []}
    metered_turns = 0
    assistant_kinds = {'reply', 'scheduled_reply', 'channel_reply', 'swarm_autocontinue_reply'}
    for row in rows:
        conversation_id, kind, status, created_at, projection_json = row
        lane = _lane(conversation_id)
        turn_in_window = since_ms <= (created_at or 0) < until_ms
        if turn_in_window and kind in assistant_kinds:
            slot = quality['by_lane'].setdefault(lane, {
                'turns': 0, 'completed': 0, 'failed': 0, 'interrupted': 0,
                'running': 0, 'metered_turns': 0})
            slot['turns'] += 1
            if status in ('completed', 'failed', 'interrupted', 'running'):
                slot[status] += 1
        try:
            projection = json.loads(projection_json) if projection_json else {}
        except (TypeError, ValueError):
            projection = {}
        rounds = projection.get('apiRounds') or []
        if not rounds:
            continue
        metered_turns += 1
        if turn_in_window and lane in quality['by_lane']:
            quality['by_lane'][lane]['metered_turns'] += 1
        previous = None
        for round_ in rounds:
            stamp = _int(round_.get('requestTimestampMs')) or created_at or 0
            if not since_ms <= stamp < until_ms:
                previous = round_
                continue
            category = _round_category(round_, previous)
            prompt, cached, completion, usage = _round_tokens(round_)
            cost = _num((round_.get('cost') or {}).get('costUsd'))
            latency = _num(usage.get('stream_elapsed_ms'))
            buckets[category].add(
                input_tokens=prompt, cached_tokens=cached,
                output_tokens=completion, cost_usd=cost, latency_ms=latency,
                cost_basis='recorded per-round projection cost (lib/pricing via lib/billing, USD)')
            basis = buckets[category].cost_basis
            lanes.setdefault(lane, Bucket()).add(
                input_tokens=prompt, cached_tokens=cached, output_tokens=completion,
                cost_usd=cost, latency_ms=latency, cost_basis=basis)
            model = str(round_.get('model') or '?')
            models.setdefault(model, Bucket()).add(
                input_tokens=prompt, cached_tokens=cached, output_tokens=completion,
                cost_usd=cost, latency_ms=latency, cost_basis=basis)
            cat_quality = quality['by_category'].setdefault(
                category, {'rounds': 0, 'retried_rounds': 0, 'zero_output_rounds': 0})
            cat_quality['rounds'] += 1
            dispatch = usage.get('_dispatch') or {}
            retries = _int(dispatch.get('429_retries')) or 0
            attempt = _int(dispatch.get('attempt')) or 1
            if retries > 0 or attempt > 1:
                cat_quality['retried_rounds'] += 1
            if completion == 0:
                cat_quality['zero_output_rounds'] += 1
            previous = round_
    quality['notes'].append(
        f'{metered_turns} Turn(s) in the database carry per-round metering; '
        'Turns created or settled outside the window are excluded by round timestamp.')
    return buckets, lanes, models, quality


def collect_logs(lines, *, triggers):
    """Fold the four non-Turn log categories. Missing evidence stays missing."""
    buckets = {name: Bucket() for name in LOG_CATEGORIES}
    translations = {}
    done = {'lines': 0, 'priced': 0, 'cost_cny': 0.0, 'aborted': 0,
            'elapsed_s': 0.0}
    for line in lines:
        match = _DONE.search(line)
        if match:
            _conv, _model, _rounds, finish, _cw, _cr, cost, elapsed = match.groups()
            done['lines'] += 1
            done['aborted'] += finish == 'aborted'
            done['elapsed_s'] += float(elapsed)
            if cost != '?':
                done['priced'] += 1
                done['cost_cny'] += float(cost.lstrip('¥'))
            continue
        if _TRANSLATION_MARK in line:
            payload = line.split(_TRANSLATION_MARK, 1)[1]
            try:
                record = json.loads(payload)
            except ValueError:
                continue
            timing_id = record.get('timing_id')
            if not isinstance(timing_id, str):
                continue
            slot = translations.setdefault(timing_id, {'latency': None, 'output': None})
            if record.get('event') == 'phase_complete' and record.get('phase') == 'dispatch_total':
                slot['latency'] = _num(record.get('duration_ms'))
            if record.get('phase') == 'response_usage':
                value = _int(record.get('output_tokens'))
                if value is not None and (slot['output'] is None
                                          or record.get('event') == 'phase_complete'):
                    slot['output'] = value
            continue
        match = _TITLE.search(line)
        if match:
            attempt, total, model, finish, prompt, completion, reason, elapsed = match.groups()
            cost, basis = _price_tokens(model, int(prompt), int(completion))
            buckets['title_generation'].add(
                input_tokens=int(prompt), output_tokens=int(completion),
                latency_ms=float(elapsed) * 1000.0, cost_usd=cost, cost_basis=basis)
            continue
        match = _COMPACT_USAGE.search(line)
        if match:
            _conv, kind, prompt, completion = match.groups()
            buckets['compaction'].add(
                input_tokens=_int(int(prompt)) if prompt.isdigit() else None,
                output_tokens=_int(int(completion)) if completion.isdigit() else None,
                cost_basis='recorded by [CompactUsage]; no cache or price field')
            continue
        if _COMPACT_TRIGGER in line:
            triggers['compaction'] += 1
            continue
        match = _MANUAL_SUMMARY.search(line)
        if match:
            buckets['compaction'].add(latency_ms=float(match.group(2)),
                                      cost_basis='[ManualCompact] summary call timing only')
            continue
        if _DAILY.search(line):
            buckets['daily_report'].add()
    for slot in translations.values():
        if slot['latency'] is None and slot['output'] is None:
            continue
        buckets['translation'].add(
            output_tokens=slot['output'], latency_ms=slot['latency'],
            cost_basis='none: translation logs carry no input tokens or price')
    return buckets, done


def _price_tokens(model, prompt, completion):
    """Upper-bound catalog price for a log line that has tokens but no cache data."""
    if not model or model == '?' or (not prompt and not completion):
        return None, 'unavailable: model unknown in log line'
    from lib.cost import compute_cost
    quote = compute_cost({'prompt_tokens': prompt, 'completion_tokens': completion}, model)
    if not quote:
        return None, f'unavailable: no catalog price for model {model}'
    return (quote['costUsd'],
            f'catalog_price_from_recorded_tokens: lib/pricing MODEL_PRICING '
            f'(USD per 1M tokens) for {model}; cache share unknown → all prompt '
            'tokens priced at the uncached rate (upper bound)')


def _log_paths(logs_dir):
    return sorted(Path(logs_dir).glob('app.log*'))


def _iter_window_lines(paths, start, end):
    for path in paths:
        with open(path, encoding='utf-8', errors='replace') as stream:
            for line in stream:
                if len(line) < 19:
                    continue
                stamp = line[:19]
                if start <= stamp < end:
                    yield line


def load_turns(db_path, *, since_ms, until_ms):
    connection = sqlite3.connect(f'file:{Path(db_path)}?mode=ro', uri=True, timeout=5)
    try:
        return connection.execute(
            'select conversation_id, kind, status, created_at, projection_json '
            'from storage_conversation_turns where projection_json is not null'
        ).fetchall()
    finally:
        connection.close()


def measure(*, since, until, db_path, logs_dir, with_logs):
    since_ms, until_ms = _stamp_to_ms(since), _stamp_to_ms(until)
    rows = load_turns(db_path, since_ms=since_ms, until_ms=until_ms)
    buckets, lanes, models, quality = collect_turns(rows, since_ms=since_ms, until_ms=until_ms)
    if with_logs:
        paths = _log_paths(logs_dir)
        triggers = {'compaction': 0}
        log_buckets, done = collect_logs(_iter_window_lines(paths, since, until),
                                       triggers=triggers)
        buckets.update(log_buckets)
        if triggers['compaction']:
            quality['notes'].append(
                f"[Compact] Force-compact TRIGGERED fired {triggers['compaction']} time(s); "
                'the trigger line carries no token counts.')
    else:
        for name in LOG_CATEGORIES:
            buckets.setdefault(name, Bucket())
    gaps = _gaps(buckets, quality)
    if with_logs and triggers['compaction']:
        gaps.insert(0, (
            f"compaction: {triggers['compaction']} [Compact] Force-compact TRIGGERED "
            'event(s) in the window prove compaction model work happened, but no '
            '[CompactUsage] row was emitted and the usage is merged into the owning '
            'Turn — its token cost cannot be separated. This is a metering gap, not '
            'zero compaction cost.'))
    turn_cost = sum(buckets[name].cost_usd for name in TURN_CATEGORIES)
    reconciliation = None
    if with_logs:
        from lib.pricing import DEFAULT_USD_CNY_RATE
        reconciliation = {
            'task_done_lines': done['lines'],
            'tasks_with_recorded_cost': done['priced'],
            'tasks_aborted': done['aborted'],
            'task_cost_cny': round(done['cost_cny'], 3),
            'task_cost_usd_at_table_rate': round(done['cost_cny'] / DEFAULT_USD_CNY_RATE, 3),
            'usd_cny_rate': DEFAULT_USD_CNY_RATE,
            'rate_source': 'lib/pricing DEFAULT_USD_CNY_RATE',
            'turn_projection_cost_usd': round(turn_cost, 6),
            'note': ('Task DONE lines are task-scoped and include translation, compaction, '
                     'title and daily-report dispatch; the Turn projection covers settled '
                     'assistant Turns only. The two totals answer different questions and are '
                     'not expected to match.'),
        }
    return {
        'window': {'since': since, 'until': until},
        'sources': {
            'turns': {'db': str(db_path), 'rows_scanned': len(rows),
                      'metered_turns': sum(slot['metered_turns']
                                           for slot in quality['by_lane'].values())},
            'logs': {'directory': str(logs_dir), 'enabled': with_logs},
        },
        'categories': {name: buckets[name].as_dict() for name in CATEGORY_ORDER},
        'lanes': {name: bucket.as_dict() for name, bucket in sorted(lanes.items())},
        'models': {name: bucket.as_dict() for name, bucket in sorted(models.items())},
        'quality': quality,
        'reconciliation': reconciliation,
        'gaps': gaps,
    }


def _gaps(buckets, quality):
    gaps = []
    for name in CATEGORY_ORDER:
        bucket = buckets[name]
        if not bucket.samples:
            gaps.append(f'{name}: 0 metered requests in window '
                        '(no log marker and no Turn round); nothing is inferred.')
            continue
        if bucket.output_n < bucket.samples:
            gaps.append(
                f'{name}: output_tokens present on {bucket.output_n}/{bucket.samples} requests.')
        if bucket.cached_n < bucket.samples:
            gaps.append(
                f'{name}: cached_tokens present on {bucket.cached_n}/{bucket.samples} requests; '
                'the rest are excluded from the cache-hit ratio, not counted as misses.')
        if bucket.cost_n < bucket.samples:
            gaps.append(
                f'{name}: price recorded on {bucket.cost_n}/{bucket.samples} requests; '
                'the total is recorded-price-only, never estimated.')
    gaps.append(
        'compaction/summary: per-call usage is not separable today — '
        'lib/tasks_pkg/compaction/_compaction_usage.py:113 emits [CompactUsage] but '
        'the retained logs hold no rows, and merge_compaction_usage_into_total folds '
        'compaction usage into the owning Turn total. To meter it: persist the '
        'compaction usage ledger on the Turn projection instead of merging only.')
    gaps.append(
        'translation: input tokens and price are not logged — '
        'lib/llm/diagnostic_timing.py keeps output_tokens but no prompt-token field, '
        'and dispatch_total records latency only. To meter it: add prompt_tokens to '
        'the response_usage phase (or a per-call price) at the translation dispatch.')
    gaps.append(
        'title_generation: the [TitleGen] line has prompt/completion tokens and '
        'elapsed but no cached_tokens; cost is a labeled upper bound. To meter it: '
        'log usage["cache_read_tokens"] beside the existing token fields in '
        'lib/conversations/title_gen.py.')
    gaps.append(
        'daily_report: [DailyReport] logs the request, not its usage. To meter it: '
        'log the completion usage in lib/daily_report/conversations.py.')
    for name, slot in sorted(quality['by_category'].items()):
        if slot['retried_rounds']:
            gaps.append(f"{name}: {slot['retried_rounds']}/{slot['rounds']} rounds needed a "
                        'provider retry (429 or attempt>1) — part of the quality gate.')
    return gaps


def _metric_value(category, metric):
    if metric == 'p50_ms':
        return (category.get('latency_ms') or {}).get('p50')
    if metric == 'p95_ms':
        return (category.get('latency_ms') or {}).get('p95')
    return category.get(metric)


def _quality_ratios(report):
    lanes = {}
    for name, slot in (report.get('quality') or {}).get('by_lane', {}).items():
        settled = slot['completed'] + slot['failed'] + slot['interrupted']
        lanes[name] = {
            'settled_turns': settled,
            'success_ratio': (slot['completed'] / settled) if settled else None,
        }
    categories = {}
    for name, slot in (report.get('quality') or {}).get('by_category', {}).items():
        rounds = slot['rounds']
        categories[name] = {
            'rounds': rounds,
            'retry_ratio': (slot['retried_rounds'] / rounds) if rounds else None,
            'zero_output_ratio': (slot['zero_output_rounds'] / rounds) if rounds else None,
        }
    return {'lanes': lanes, 'categories': categories}


def _ratio_delta(before, after):
    if before is None or after is None:
        return {'base': before, 'current': after, 'delta': None, 'pct': None,
                'note': 'unavailable: no settled evidence on at least one side'}
    delta = after - before
    return {'base': before, 'current': after, 'delta': delta,
            'pct': (delta / before * 100.0) if before else None,
            'delta_points': delta * 100.0}


def _compare_group(before_group, after_group, names):
    group = {}
    for name in names:
        before = before_group.get(name) or {}
        after = after_group.get(name) or {}
        row = {}
        for metric in METRICS:
            left, right = _metric_value(before, metric), _metric_value(after, metric)
            if left is None or right is None:
                row[metric] = {'base': left, 'current': right,
                               'delta': None, 'pct': None,
                               'note': 'unavailable: no evidence on '
                                       + ('both sides' if left is None and right is None
                                          else 'base' if left is None else 'current')}
                continue
            delta = right - left
            row[metric] = {'base': left, 'current': right, 'delta': delta,
                           'pct': (delta / left * 100.0) if left else None}
        group[name] = row
    return group


def compare(base, current):
    """Per-category base → current deltas; unavailable on either side stays null."""
    result = {'base_window': base['window'], 'current_window': current['window'],
              'categories': _compare_group(base['categories'], current['categories'],
                                          CATEGORY_ORDER),
              'models': _compare_group(base.get('models') or {}, current.get('models') or {},
                                       sorted(set(base.get('models') or {})
                                              | set(current.get('models') or {}))),
              'quality': {'lanes': {}, 'categories': {}}}
    base_quality, current_quality = _quality_ratios(base), _quality_ratios(current)
    for name in set(base_quality['lanes']) | set(current_quality['lanes']):
        before = (base_quality['lanes'].get(name) or {}).get('success_ratio')
        after = (current_quality['lanes'].get(name) or {}).get('success_ratio')
        result['quality']['lanes'][name] = {'success_ratio': _ratio_delta(before, after)}
    for name in set(base_quality['categories']) | set(current_quality['categories']):
        row = {}
        for metric in ('retry_ratio', 'zero_output_ratio'):
            before = (base_quality['categories'].get(name) or {}).get(metric)
            after = (current_quality['categories'].get(name) or {}).get(metric)
            row[metric] = _ratio_delta(before, after)
        result['quality']['categories'][name] = row
    return result


def _fmt(value, digits=0):
    if value is None:
        return 'n/a'
    if isinstance(value, str):
        return value
    if digits:
        return f'{value:,.{digits}f}'
    return f'{value:,.0f}'


def _print_report(report, stream):
    window = report['window']
    stream.write(f"Cost/latency spine — {window['since']} → {window['until']} (local log time)\n")
    sources = report['sources']
    stream.write(f"turns: {sources['turns']['db']}  "
                 f"({sources['turns']['metered_turns']} metered Turns in window)\n")
    stream.write(f"logs:  {sources['logs']['directory']}  (enabled={sources['logs']['enabled']})\n\n")
    header = (f"{'category':<30}{'n':>7}{'input':>16}{'cached':>16}"
              f"{'output':>13}{'cost_usd':>11}{'p50_ms':>11}{'p95_ms':>11}{'hit%':>7}")
    stream.write(header + '\n')
    stream.write('-' * len(header) + '\n')
    for name in CATEGORY_ORDER:
        row = report['categories'][name]
        hit = row['cache_hit_ratio']
        hit_label = '-' if hit is None else f'{hit * 100:.1f}'
        stream.write(
            f"{name:<30}{_fmt(row['samples']):>7}{_fmt(row['input_tokens']):>16}"
            f"{_fmt(row['cached_tokens']):>16}{_fmt(row['output_tokens']):>13}"
            f"{_fmt(row['cost_usd'], 4):>11}"
            f"{_fmt(_metric_value(row, 'p50_ms'), 1):>11}"
            f"{_fmt(_metric_value(row, 'p95_ms'), 1):>11}"
            f"{hit_label:>7}\n")
    if report['lanes']:
        stream.write('\nby lane (Turn rounds):\n')
        for name, row in report['lanes'].items():
            stream.write(
                f"  {name:<12}{_fmt(row['samples']):>6} rounds  "
                f"input={_fmt(row['input_tokens'])}  cached={_fmt(row['cached_tokens'])}  "
                f"output={_fmt(row['output_tokens'])}  cost=${_fmt(row['cost_usd'], 4)}  "
                f"p50={_fmt(_metric_value(row, 'p50_ms'), 1)}ms  "
                f"p95={_fmt(_metric_value(row, 'p95_ms'), 1)}ms\n")
    if report.get('models'):
        stream.write('\nby model (Turn rounds):\n')
        for name, row in report['models'].items():
            stream.write(
                f"  {name:<28}{_fmt(row['samples']):>6} rounds  "
                f"input={_fmt(row['input_tokens'])}  cached={_fmt(row['cached_tokens'])}  "
                f"output={_fmt(row['output_tokens'])}  cost=${_fmt(row['cost_usd'], 4)}  "
                f"p50={_fmt(_metric_value(row, 'p50_ms'), 1)}ms\n")
    quality = report['quality']
    if quality['by_lane']:
        stream.write('\nquality gate (Turn outcomes, window by creation time):\n')
        for name, slot in sorted(quality['by_lane'].items()):
            stream.write(
                f"  {name:<12} turns={slot['turns']} completed={slot['completed']} "
                f"failed={slot['failed']} interrupted={slot['interrupted']} "
                f"running={slot['running']} metered={slot['metered_turns']}\n")
    if quality['by_category']:
        stream.write('  rounds: ' + '  '.join(
            f"{name}=retried {slot['retried_rounds']}/{slot['rounds']}, "
            f"zero-output {slot['zero_output_rounds']}"
            for name, slot in sorted(quality['by_category'].items())) + '\n')
    if report.get('reconciliation'):
        rec = report['reconciliation']
        stream.write(
            f"\nlog-side task total (all task kinds): {rec['task_done_lines']} DONE lines, "
            f"{rec['tasks_with_recorded_cost']} priced, ¥{rec['task_cost_cny']:,.3f} = "
            f"${rec['task_cost_usd_at_table_rate']:,.3f} at {rec['usd_cny_rate']} "
            f"({rec['rate_source']}); Turn-projection total ${rec['turn_projection_cost_usd']:,.4f}\n")
    stream.write('\ngaps (unavailable evidence, and what would fill it):\n')
    for gap in report['gaps']:
        stream.write(f'  - {gap}\n')


def _fmt_metric(metric, value):
    if value is None:
        return 'n/a'
    if metric in ('samples', 'input_tokens', 'cached_tokens', 'output_tokens'):
        return _fmt(value)
    if metric in ('p50_ms', 'p95_ms'):
        return _fmt(value, 1)
    if metric == 'cache_hit_ratio':
        return f'{value * 100:.2f}%'
    return _fmt(value, 4)


def _print_compare_group(group, names, stream):
    for name in names:
        rows = group[name]
        stream.write(f'{name}\n')
        for metric in METRICS:
            cell = rows[metric]
            if cell['delta'] is None:
                stream.write(f"  {metric:<16} unavailable ({cell['note']})\n")
                continue
            pct = 'n/a' if cell['pct'] is None else f"{cell['pct']:+.1f}%"
            if metric == 'cache_hit_ratio':
                delta = f"{cell['delta'] * 100:+.2f} pp"
            else:
                delta = _fmt_metric(metric, cell['delta'])
                if isinstance(cell['delta'], (int, float)) and cell['delta'] > 0:
                    delta = '+' + delta
            stream.write(f"  {metric:<16} {_fmt_metric(metric, cell['base']):>14} → "
                         f"{_fmt_metric(metric, cell['current']):>14}   Δ {delta:>14}   {pct}\n")
        stream.write('\n')


def _print_comparison(result, stream):
    stream.write(f"before: {result['base_window']['since']} → {result['base_window']['until']}\n")
    stream.write(f"after:  {result['current_window']['since']} → {result['current_window']['until']}\n\n")
    _print_compare_group(result['categories'], CATEGORY_ORDER, stream)
    if result.get('models'):
        stream.write('by model (Turn rounds)\n')
        _print_compare_group(result['models'], sorted(result['models']), stream)
    quality = result['quality']
    if quality['lanes'] or quality['categories']:
        stream.write('quality gate (change in success and retry rates)\n')
        for lane, row in sorted(quality['lanes'].items()):
            cell = row['success_ratio']
            if cell['delta'] is None:
                stream.write(f"  {lane:<12} success unavailable\n")
                continue
            stream.write(f"  {lane:<12} success {cell['base'] * 100:5.1f}% → "
                         f"{cell['current'] * 100:5.1f}%   "
                         f"Δ {cell['delta_points']:+.1f} pp\n")
        for name, row in sorted(quality['categories'].items()):
            parts = []
            for metric in ('retry_ratio', 'zero_output_ratio'):
                cell = row[metric]
                if cell['delta'] is None:
                    parts.append(f'{metric}=n/a')
                else:
                    parts.append(f"{metric} {cell['base'] * 100:.2f}% → "
                                 f"{cell['current'] * 100:.2f}% "
                                 f"({cell['delta_points']:+.2f} pp)")
            stream.write(f"  {name:<30} " + '; '.join(parts) + '\n')
        stream.write('\n')


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    parser.add_argument('--since', required=True, help='window start, local log time')
    parser.add_argument('--until', required=True, help='window end (exclusive)')
    parser.add_argument('--db', type=Path, default=DEFAULT_DB,
                        help=f'read-only SQLite authority (default {DEFAULT_DB})')
    parser.add_argument('--logs', action='store_true',
                        help='also parse non-Turn log categories (translation, title, compaction, daily report)')
    parser.add_argument('--logs-dir', type=Path, default=DEFAULT_LOGS)
    parser.add_argument('--json', action='store_true', help='print JSON instead of the table')
    parser.add_argument('--save', type=Path, help='write the report JSON here for a later --compare-to')
    group = parser.add_mutually_exclusive_group()
    group.add_argument('--compare-to', type=Path, help='saved report to compare against')
    group.add_argument('--base-since', help='measure a second window and compare')
    parser.add_argument('--base-until')
    args = parser.parse_args(argv)
    if args.base_since and not args.base_until:
        parser.error('--base-since requires --base-until')
    if args.base_until and not args.base_since:
        parser.error('--base-until requires --base-since')
    for value in (args.since, args.until, args.base_since, args.base_until):
        if value is not None:
            _stamp_to_ms(value)
    if args.since >= args.until:
        parser.error('--since must precede --until')
    if not args.db.exists():
        parser.error(f'no SQLite authority at {args.db}; pass --db explicitly')

    report = measure(since=args.since, until=args.until, db_path=args.db,
                     logs_dir=args.logs_dir, with_logs=args.logs)
    if args.base_since:
        base = measure(since=args.base_since, until=args.base_until, db_path=args.db,
                       logs_dir=args.logs_dir, with_logs=args.logs)
        comparison = compare(base, report)
        if args.json:
            print(json.dumps({'report': report, 'comparison': comparison}, indent=2, sort_keys=False))
        else:
            _print_comparison(comparison, sys.stdout)
        if args.save:
            args.save.write_text(json.dumps(report, indent=2), encoding='utf-8')
        return 0
    if args.compare_to:
        base = json.loads(args.compare_to.read_text(encoding='utf-8'))
        comparison = compare(base, report)
        if args.json:
            print(json.dumps(comparison, indent=2, sort_keys=False))
        else:
            _print_report(report, sys.stdout)
            sys.stdout.write('\n')
            _print_comparison(comparison, sys.stdout)
        if args.save:
            args.save.write_text(json.dumps(report, indent=2), encoding='utf-8')
        return 0
    if args.save:
        args.save.write_text(json.dumps(report, indent=2), encoding='utf-8')
    if args.json:
        print(json.dumps(report, indent=2, sort_keys=False))
    else:
        _print_report(report, sys.stdout)
    return 0


if __name__ == '__main__':
    raise SystemExit(main())