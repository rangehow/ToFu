#!/usr/bin/env python3
"""Per-request-category cost and latency spine: read-only before/after evidence."""
from __future__ import annotations

import argparse
import datetime as dt
import json
import sqlite3
import sys
from dataclasses import asdict, dataclass, field
from pathlib import Path
from typing import Any

REPO_ROOT = Path(__file__).resolve().parents[1]
DEFAULT_DB = REPO_ROOT / 'data' / 'tofu.db'
DEFAULT_LOGS = REPO_ROOT / 'logs'
STAMP = '%Y-%m-%d %H:%M:%S'

TURN_CATEGORIES = ('conversation.turn_initial', 'agent.tool_round', 'agent.continuation_round')
LOG_CATEGORIES = ('translation', 'title_generation', 'compaction', 'daily_report')
CATEGORY_ORDER = TURN_CATEGORIES + LOG_CATEGORIES
METRICS = ('samples', 'input_tokens', 'cached_tokens', 'output_tokens',
           'cost_usd', 'p50_ms', 'p95_ms', 'cache_hit_ratio')


def _rust(op: str, payload: dict[str, Any]) -> Any:
    root = str(REPO_ROOT)
    if root not in sys.path:
        sys.path.insert(0, root)
    from tofu_db import _ops_rust_bridge
    return _ops_rust_bridge.call(f'scripts.cost_latency_spine.{op}', payload)


def _pct(values, quantile):
    return _rust('pct', {'values': list(values), 'quantile': quantile})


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

    def as_dict(self):
        return _rust('bucket_as_dict', {'bucket': asdict(self)})


def _buckets_from_raw(mapping: dict[str, dict[str, Any]]) -> dict[str, Bucket]:
    return {name: Bucket(**raw) for name, raw in mapping.items()}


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


def _apply_title_pricing(bucket: Bucket, events: list[dict[str, Any]]) -> None:
    for event in events:
        cost, basis = _price_tokens(event['model'], event['prompt'], event['completion'])
        if cost is not None:
            bucket.cost_usd += cost
            bucket.cost_n += 1
        if basis:
            bucket.cost_basis = basis


def collect_turns(rows, *, since_ms, until_ms):
    res = _rust('collect_turns', {
        'rows': [list(row) for row in rows], 'since_ms': since_ms, 'until_ms': until_ms})
    return (_buckets_from_raw(res['buckets']), _buckets_from_raw(res['lanes']),
            _buckets_from_raw(res['models']), res['quality'])


def collect_logs(lines, *, triggers):
    res = _rust('collect_logs', {'lines': list(lines), 'triggers': dict(triggers)})
    triggers['compaction'] = res['triggers']['compaction']
    buckets = _buckets_from_raw(res['buckets'])
    _apply_title_pricing(buckets['title_generation'], res['title_events'])
    return buckets, res['done']


def load_turns(db_path, *, since_ms, until_ms):
    connection = sqlite3.connect(f'file:{Path(db_path)}?mode=ro', uri=True, timeout=5)
    try:
        return connection.execute(
            'select conversation_id, kind, status, created_at, projection_json '
            'from storage_conversation_turns where projection_json is not null'
        ).fetchall()
    finally:
        connection.close()


def _gaps(buckets, quality):
    return _rust('gaps', {'buckets': {k: asdict(b) for k, b in buckets.items()}, 'quality': quality})


def measure(*, since, until, db_path, logs_dir, with_logs):
    since_ms, until_ms = _stamp_to_ms(since), _stamp_to_ms(until)
    rows = load_turns(db_path, since_ms=since_ms, until_ms=until_ms)
    buckets, lanes, models, quality = collect_turns(rows, since_ms=since_ms, until_ms=until_ms)
    done, rate, compaction_triggers = None, None, 0
    if with_logs:
        res = _rust('scan_logs_dir', {
            'logs_dir': str(logs_dir), 'since': since, 'until': until, 'triggers': {'compaction': 0}})
        compaction_triggers, done = res['triggers']['compaction'], res['done']
        log_buckets = _buckets_from_raw(res['buckets'])
        _apply_title_pricing(log_buckets['title_generation'], res['title_events'])
        buckets.update(log_buckets)
        from lib.pricing import DEFAULT_USD_CNY_RATE
        rate = DEFAULT_USD_CNY_RATE
    return _rust('build_report', {
        'since': since, 'until': until, 'db_path': str(db_path), 'logs_dir': str(logs_dir),
        'rows_scanned': len(rows), 'with_logs': with_logs,
        'buckets': {k: asdict(b) for k, b in buckets.items()},
        'lanes': {k: asdict(b) for k, b in lanes.items()},
        'models': {k: asdict(b) for k, b in models.items()},
        'quality': quality, 'done': done, 'usd_cny_rate': rate, 'compaction_triggers': compaction_triggers,
    })


def compare(base, current): return _rust('compare', {'base': base, 'current': current})
def _print_report(report, stream): stream.write(_rust('format_report', {'report': report}))
def _print_comparison(result, stream): stream.write(_rust('format_comparison', {'comparison': result}))


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    parser.add_argument('--since', required=True, help='window start, local log time')
    parser.add_argument('--until', required=True, help='window end (exclusive)')
    parser.add_argument('--db', type=Path, default=DEFAULT_DB)
    parser.add_argument('--logs', action='store_true')
    parser.add_argument('--logs-dir', type=Path, default=DEFAULT_LOGS)
    parser.add_argument('--json', action='store_true')
    parser.add_argument('--save', type=Path)
    group = parser.add_mutually_exclusive_group()
    group.add_argument('--compare-to', type=Path)
    group.add_argument('--base-since')
    parser.add_argument('--base-until')
    args = parser.parse_args(argv)
    if args.base_since and not args.base_until: parser.error('--base-since requires --base-until')
    if args.base_until and not args.base_since: parser.error('--base-until requires --base-since')
    for value in (args.since, args.until, args.base_since, args.base_until):
        if value is not None: _stamp_to_ms(value)
    if args.since >= args.until: parser.error('--since must precede --until')
    if not args.db.exists(): parser.error(f'no SQLite authority at {args.db}; pass --db explicitly')

    report = measure(since=args.since, until=args.until, db_path=args.db,
                     logs_dir=args.logs_dir, with_logs=args.logs)
    if args.base_since:
        base = measure(since=args.base_since, until=args.base_until, db_path=args.db,
                       logs_dir=args.logs_dir, with_logs=args.logs)
        comparison = compare(base, report)
        if args.json: print(json.dumps({'report': report, 'comparison': comparison}, indent=2))
        else: _print_comparison(comparison, sys.stdout)
    elif args.compare_to:
        comparison = compare(json.loads(args.compare_to.read_text(encoding='utf-8')), report)
        if args.json: print(json.dumps(comparison, indent=2))
        else:
            _print_report(report, sys.stdout)
            sys.stdout.write('\n')
            _print_comparison(comparison, sys.stdout)
    elif args.json:
        print(json.dumps(report, indent=2))
    else:
        _print_report(report, sys.stdout)
    if args.save:
        args.save.write_text(json.dumps(report, indent=2), encoding='utf-8')
    return 0


if __name__ == '__main__':
    raise SystemExit(main())
