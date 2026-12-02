"""lib/usage_tracker.py — Per-API-key usage analytics (pure-Rust backed)."""

from __future__ import annotations

import datetime
import threading
import time

from lib._core_lib_rust_bridge import call as _rust_call
from lib.config_dir import config_path
from lib.json_store import read_json, update_json_atomic
from lib.log import get_logger

logger = get_logger(__name__)

_STORE_PATH = config_path('usage.json')
_RETENTION_DAYS = 90
_MAX_KEYS_PER_DAY = 1024
_MAX_MODELS_PER_KEY = 128
_MAX_KEY_ID_CHARS = 128
_MAX_MODEL_ID_CHARS = 256
_OVERFLOW_KEY = '_overflow'
_OVERFLOW_MODEL = '_other'
_MAX_COUNTER = (1 << 63) - 1
_FLUSH_INTERVAL_S = 30

_lock = threading.RLock()
_state: dict[str, dict] = {}
_loaded = False
_dirty = False
_last_flush = 0.0


def _utcnow() -> datetime.datetime:
    return datetime.datetime.now(datetime.timezone.utc).replace(tzinfo=None)


def _today() -> str:
    return _utcnow().strftime('%Y-%m-%d')


def _bounded_label(value: object, *, max_chars: int, empty: str) -> str:
    return str(
        _rust_call(
            'usage.bounded_label',
            {'value': value, 'max_chars': int(max_chars), 'empty': str(empty)},
            sanitize=True,
            strict=False,
        )
    )


def _retained_day(day: object) -> str:
    if not isinstance(day, str):
        return ''
    return str(
        _rust_call(
            'usage.retained_day',
            {'day': day, 'today_iso': _today()},
            sanitize=True,
            strict=False,
        )
    )


def _sanitize_days(raw_days: object) -> dict[str, dict]:
    if not isinstance(raw_days, dict):
        return {}
    return dict(
        _rust_call(
            'usage.sanitize_days',
            {
                'raw_days': raw_days,
                'today_iso': _today(),
                'max_keys_per_day': int(_MAX_KEYS_PER_DAY),
                'max_models_per_key': int(_MAX_MODELS_PER_KEY),
                'max_key_id_chars': int(_MAX_KEY_ID_CHARS),
                'max_model_id_chars': int(_MAX_MODEL_ID_CHARS),
            },
            sanitize=True,
            strict=False,
        )
    )


def _ensure_loaded() -> None:
    global _loaded, _dirty
    if _loaded:
        return
    with _lock:
        if _loaded:
            return
        data = read_json(_STORE_PATH, default={'version': 1, 'days': {}})
        raw_days = data.get('days') if isinstance(data, dict) else {}
        sanitized = _sanitize_days(raw_days)
        _state.update(sanitized)
        _loaded = True
        if raw_days != sanitized:
            _dirty = True
            _maybe_flush_locked()
        logger.debug('[Usage] loaded %d day-buckets from %s', len(_state), _STORE_PATH)


def _prune() -> None:
    drop = [day for day in list(_state) if not _retained_day(day)]
    for d in drop:
        _state.pop(d, None)
    if drop:
        logger.info('[Usage] pruned %d day(s) outside %d-day retention', len(drop), _RETENTION_DAYS)


def _flush_locked() -> None:
    global _dirty, _last_flush
    if not _dirty:
        return
    _prune()
    snapshot = {'version': 1, 'days': dict(_state)}
    try:
        update_json_atomic(_STORE_PATH, lambda _: snapshot, default=snapshot)
        _dirty = False
        _last_flush = time.time()
    except Exception as e:
        logger.warning('[Usage] flush failed: %s', e)


def _maybe_flush_locked() -> None:
    if not _dirty:
        return
    if time.time() - _last_flush >= _FLUSH_INTERVAL_S:
        _flush_locked()


def record(key_id: str, *, n_tokens: int = 0,
           model: str = '', request_count: int = 1) -> None:
    """Record one API call. Cheap (in-memory) — disk flush is amortised."""
    _ensure_loaded()
    day = _today()
    with _lock:
        global _dirty
        cur_bucket = _state.get(day) or {}
        try:
            tok_i = min(_MAX_COUNTER, max(0, int(n_tokens or 0)))
        except (TypeError, ValueError, OverflowError):
            tok_i = 0
        try:
            req_i = min(_MAX_COUNTER, max(0, int(request_count or 0)))
        except (TypeError, ValueError, OverflowError):
            req_i = 0
        _state[day] = dict(
            _rust_call(
                'usage.record_day_bucket',
                {
                    'bucket': cur_bucket,
                    'key_id': key_id,
                    'n_tokens': tok_i,
                    'model': str(model or ''),
                    'request_count': req_i,
                    'max_keys_per_day': int(_MAX_KEYS_PER_DAY),
                    'max_models_per_key': int(_MAX_MODELS_PER_KEY),
                    'max_key_id_chars': int(_MAX_KEY_ID_CHARS),
                    'max_model_id_chars': int(_MAX_MODEL_ID_CHARS),
                },
                sanitize=True,
                strict=False,
            )
        )
        _dirty = True
        _maybe_flush_locked()


def flush() -> None:
    """Force-flush to disk. Production shutdown calls this after dispatch stops."""
    _ensure_loaded()
    with _lock:
        _flush_locked()


def usage_for_key(key_id: str, *, days: int = 30) -> dict:
    """Return per-day counters for ``key_id`` for the last ``days`` days."""
    _ensure_loaded()
    today_iso = _today()
    with _lock:
        return dict(
            _rust_call(
                'usage.query_for_key',
                {
                    'state': _state,
                    'key_id': key_id,
                    'days': int(days),
                    'today_iso': today_iso,
                    'max_key_id_chars': int(_MAX_KEY_ID_CHARS),
                },
                sanitize=True,
                strict=False,
            )
        )


def usage_summary(*, days: int = 7) -> dict:
    """Return totals across ALL keys for the last ``days`` days."""
    _ensure_loaded()
    today_iso = _today()
    with _lock:
        return dict(
            _rust_call(
                'usage.query_summary',
                {'state': _state, 'days': int(days), 'today_iso': today_iso},
                sanitize=True,
                strict=False,
            )
        )


def all_keys_with_activity() -> list[str]:
    """Return every key_id that has any recorded activity (for /metrics)."""
    _ensure_loaded()
    out: set[str] = set()
    with _lock:
        for bucket in _state.values():
            out.update(bucket.keys())
    return sorted(out)


__all__ = ['record', 'flush', 'usage_for_key', 'usage_summary', 'all_keys_with_activity']
