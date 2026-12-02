"""lib/logging_pkg/log_signals.py — differential log signals and per-logger budget filter.

Digest classification and baseline refresh planning run in the pure-Rust
``tofu-server-platform`` engine.
"""

from __future__ import annotations

import logging
import os
import threading
import time

from lib.json_store import read_json, write_json_atomic
from lib.log import LOG_DIR, get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)
_BASELINE_CAP = 5000
_SAMPLE_EXCERPT = 240


def budget_enabled() -> bool:
    return os.environ.get('TOFU_LOG_BUDGET', '1').strip().lower() not in ('0', 'false', 'no', 'off')


def _budget_per_minute() -> int:
    try:
        value = int(os.environ.get('TOFU_LOG_BUDGET_PER_MIN', '') or '300')
    except (TypeError, ValueError) as e:
        logger.debug('[LogBudget] bad TOFU_LOG_BUDGET_PER_MIN, default 300: %s', e)
        value = 300
    return max(10, min(100_000, value))


class LogBudgetFilter(logging.Filter):
    """Per-logger INFO/DEBUG line budget (fixed window); WARNING+ always pass."""

    _BUCKET_CAP = 10000

    def __init__(self, per_minute: int = None, window_s: float = 60.0):
        super().__init__()
        self._per_minute = per_minute
        self._window_s = max(0.001, float(window_s))
        self._lock = threading.Lock()
        self._buckets = {}

    def _limit(self) -> int:
        return self._per_minute if self._per_minute is not None else _budget_per_minute()

    def filter(self, record: logging.LogRecord) -> bool:
        if not budget_enabled() or record.levelno >= logging.WARNING or getattr(record, 'tofu_log_budget_exempt', False) is True:
            return True
        now, name, over = time.monotonic(), record.name, False
        with self._lock:
            bucket = self._buckets.get(name)
            if bucket is None or now - bucket[0] >= self._window_s:
                if bucket is None and len(self._buckets) >= self._BUCKET_CAP:
                    self._buckets.clear()
                self._buckets[name] = [now, 1, False]
                return True
            bucket[1] += 1
            if bucket[1] <= self._limit():
                return True
            if not bucket[2]:
                bucket[2] = True
                over = True
        if over:
            limit = self._limit()
            logging.getLogger('server.logging').warning(
                '[LogBudget] %s exceeded %d INFO/DEBUG lines per %ds — '
                'dropping routine lines from this module until the window '
                'resets (flood insurance; TOFU_LOG_BUDGET=0 disables)',
                name, limit, int(self._window_s),
                extra={'tofu_event_name': 'logging.module_budget_exceeded',
                       'tofu_event_fields': {'logger': name, 'limit': limit, 'window_seconds': self._window_s}})
        return False


def _baseline_path() -> str:
    return os.path.join(os.path.dirname(LOG_DIR), 'data', 'config', 'log_digest_baseline.json')


def _snapshot_interval_sec() -> float:
    try:
        return max(60.0, float(os.environ.get('TOFU_LOG_DIGEST_SNAPSHOT_SEC', '3600')))
    except ValueError as e:
        logger.debug('[LogDigest] bad TOFU_LOG_DIGEST_SNAPSHOT_SEC, default 3600: %s', e)
        return 3600.0


def load_baseline(path: str = None) -> dict:
    doc = read_json(path or _baseline_path(), default={})
    return doc if isinstance(doc, dict) else {}


def maybe_refresh_baseline(items: list, *, min_interval_s: float = None,
                           now_ms: int = None, path: str = None) -> bool:
    now_ms = now_ms if now_ms is not None else int(time.time() * 1000)
    interval = min_interval_s if min_interval_s is not None else _snapshot_interval_sec()
    path = path or _baseline_path()
    plan = _rust_call('logging_pkg.signals_plan_baseline_refresh', {
        'items': items, 'doc': load_baseline(path), 'now_ms': now_ms,
        'interval_s': float(interval), 'cap': _BASELINE_CAP,
    }, sanitize=True)
    if not plan.get('refresh'):
        return False
    try:
        write_json_atomic(path, plan['doc'], indent=None, sort_keys=True)
    except OSError as e:
        logger.warning('[LogDigest] baseline snapshot write failed (differential view degraded, text logs unaffected): %s', e)
        return False
    logger.info('[LogDigest] baseline refreshed: %d fingerprints', int(plan['count']))
    return True


def build_digest(items: list, *, now_ms: int, window_hours: float = 24, max_items: int = 20,
                 escalate_factor: float = 3.0, escalate_floor_per_hour: float = 6.0,
                 resolve_hours: float = 24, baseline: dict = None, baseline_ts_ms: int = 0) -> dict:
    return _rust_call('logging_pkg.signals_build_digest', {
        'items': items, 'now_ms': now_ms, 'window_hours': window_hours, 'max_items': max_items,
        'escalate_factor': escalate_factor, 'escalate_floor_per_hour': escalate_floor_per_hour,
        'resolve_hours': resolve_hours, 'baseline': baseline or {},
        'baseline_ts_ms': baseline_ts_ms, 'sample_excerpt': _SAMPLE_EXCERPT,
    }, sanitize=True)


def compute_digest(*, window_hours: float = 24, max_items: int = 20, escalate_factor: float = 3.0,
                   escalate_floor_per_hour: float = 6.0, now_ms: int = None) -> dict:
    from lib.logging_pkg.log_aggregates import query_aggregates

    now_ms = now_ms if now_ms is not None else int(time.time() * 1000)
    result = query_aggregates(sort='count', limit=500)
    items = result.get('items') or []
    doc = load_baseline()
    meta = doc.get('_meta') if isinstance(doc.get('_meta'), dict) else {}
    baseline = {k: v for k, v in doc.items() if not k.startswith('_') and isinstance(v, dict)}
    digest = build_digest(
        items, now_ms=now_ms, window_hours=window_hours, max_items=max_items,
        escalate_factor=escalate_factor, escalate_floor_per_hour=escalate_floor_per_hour,
        baseline=baseline, baseline_ts_ms=int(meta.get('ts') or 0))
    digest['total_rows'] = int(result.get('total_rows') or 0)
    digest['total_events'] = int(result.get('total_events') or 0)
    digest['baseline_refreshed'] = maybe_refresh_baseline(items, now_ms=now_ms)
    return digest


__all__ = ['LogBudgetFilter', 'budget_enabled', 'build_digest', 'compute_digest',
           'load_baseline', 'maybe_refresh_baseline']
