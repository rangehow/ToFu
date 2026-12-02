"""Same-route prompt-cache read-share split detection (Rust-backed)."""
from __future__ import annotations

from collections.abc import Callable, Iterable
import threading
import time
from typing import Any

from lib.log import get_logger
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

logger = get_logger(__name__)

RECORD_MARKER = '[CacheRoundRecord]'
SPLIT_MIN_ROUNDS = 20
SPLIT_DIVERGENCE_RATIO = 0.5
UNRECORDED_GROUP = '(unrecorded)'
MONITOR_WINDOW_S = 3600

SPLIT_ADVICE = (
    'Per-round "upstream" verdicts on the cold side do not establish an '
    'upstream fault: diff what the two groups send (Request Inspector raw '
    'archives) and A/B the difference with scripts/cache_ab_probe.py; see '
    'lib/tasks_pkg/cache_tracking/AGENTS.md.')


def _dim_group(dimension: str, rec: dict) -> str:
    return str(_rust_call('cache.dimension_group', {'dimension': dimension, 'rec': rec}))


SPLIT_DIMENSIONS: dict[str, Callable[[dict], str]] = {
    'lane': lambda rec: _dim_group('lane', rec),
    'tool_surface': lambda rec: _dim_group('tool_surface', rec),
    'tool_name_bytes': lambda rec: _dim_group('tool_name_bytes', rec),
}


def parse_round_record(line: str) -> tuple[str, dict] | None:
    res = _rust_call('cache.parse_round_record', {'line': line})
    if res is None:
        return None
    return str(res[0]), dict(res[1])


def describe_divergence(dimension: str, divergence: dict) -> str:
    return str(_rust_call('cache.describe_divergence', {
        'dimension': dimension,
        'divergence': divergence,
    }))


class ReadShareTally:
    """Streaming totals per (dimension, model, group) over rounds with a predecessor."""

    def __init__(self, dimensions: Iterable[str] | None = None):
        names = SPLIT_DIMENSIONS if dimensions is None else dimensions
        self._dimensions = {name: SPLIT_DIMENSIONS[name] for name in names}
        self._totals: dict[tuple[str, str, str], list[int]] = {}

    def add(self, rec: dict) -> None:
        read = rec.get('cache_read')
        write = rec.get('cache_write')
        if (not isinstance(read, int) or isinstance(read, bool)
                or not isinstance(write, int) or isinstance(write, bool)
                or int(rec.get('call') or 0) <= 1):
            return
        model = str(rec.get('model') or UNRECORDED_GROUP)
        for dimension, group_of in self._dimensions.items():
            total = self._totals.setdefault(
                (dimension, model, group_of(rec)), [0, 0, 0])
            total[0] += 1
            total[1] += read
            total[2] += write

    def split(self, dimension: str, *, min_rounds: int = SPLIT_MIN_ROUNDS,
              divergence_ratio: float = SPLIT_DIVERGENCE_RATIO) -> dict:
        entries = [
            [model, group, rounds, read, write]
            for (name, model, group), (rounds, read, write)
            in sorted(self._totals.items())
            if name == dimension
        ]
        return dict(_rust_call('cache.tally_split', {
            'dimension': dimension,
            'entries': entries,
            'min_rounds': int(min_rounds),
            'divergence_ratio': float(divergence_ratio),
        }))


def read_share_split(records: Iterable[dict], dimension: str, *,
                     min_rounds: int = SPLIT_MIN_ROUNDS,
                     divergence_ratio: float = SPLIT_DIVERGENCE_RATIO) -> dict:
    return dict(_rust_call('cache.read_share_split', {
        'records': list(records),
        'dimension': dimension,
        'min_rounds': int(min_rounds),
        'divergence_ratio': float(divergence_ratio),
    }))


class ReadShareMonitor:
    """Rolling same-route split detector for the running service."""

    def __init__(self, *, window_s: int = MONITOR_WINDOW_S,
                 min_rounds: int = SPLIT_MIN_ROUNDS,
                 divergence_ratio: float = SPLIT_DIVERGENCE_RATIO,
                 clock: Callable[[], float] = time.monotonic):
        self._window_s = window_s
        self._window_minutes = max(1, int(window_s // 60))
        self._min_rounds = min_rounds
        self._divergence_ratio = divergence_ratio
        self._clock = clock
        self._lock = threading.Lock()
        self._state: dict[str, Any] = {}

    @property
    def _cells(self) -> dict[tuple[str, str], dict[str, list]]:
        raw = self._state.get('cells') or {}
        return {tuple(k.split('\0', 1)): v for k, v in raw.items()}

    def observe(self, rec: dict) -> None:
        now = float(self._clock())
        with self._lock:
            res = _rust_call('cache.monitor_observe', {
                'rec': rec,
                'state': self._state,
                'now': now,
                'window_s': int(self._window_s),
                'min_rounds': int(self._min_rounds),
                'divergence_ratio': float(self._divergence_ratio),
            })
            self._state = res['state']
        if res.get('warn_message'):
            logger.warning('%s', res['warn_message'])
        if res.get('cleared_message'):
            logger.info('%s', res['cleared_message'])

    def cold_group(self, rec: dict) -> str:
        now = float(self._clock())
        with self._lock:
            state = self._state
        return str(_rust_call('cache.monitor_cold_group', {
            'rec': rec,
            'state': state,
            'now': now,
            'window_s': int(self._window_s),
        }))


read_share_monitor = ReadShareMonitor()
