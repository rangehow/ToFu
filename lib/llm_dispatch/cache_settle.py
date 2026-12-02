"""lib/llm_dispatch/cache_settle.py — cache write-visibility settle gate (Rust-backed)."""

from __future__ import annotations

import os
import threading
import time

from lib.cost import normalize_usage, reported_responses_input_usage, split_input_tokens
from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger
from lib.token_counter.evidence import (
    ADMITTED_INPUT_TOKENS_KEY,
    validated_admitted_input_tokens,
)

logger = get_logger(__name__)

__all__ = [
    'CACHE_PROFILE_CODEX',
    'uses_codex_cache_timing',
    'settle_enabled',
    'settle_window_ms',
    'settle_max_wait_ms',
    'settle_cold_enabled',
    'settle_cold_window_ms',
    'settle_cold_max_wait_ms',
    'settle_threshold_tokens',
    'estimate_prefix_tokens',
    'settle_before_send',
    'async_settle_before_send',
    'record_stream_end',
    'is_cold_write',
    'generic_cache_write_pending',
    'codex_cache_write_pending',
    'observe_codex_cache',
    '_reset_settle_for_tests',
]

CACHE_PROFILE_CODEX = 'codex'
_DEFAULT_SETTLE_THRESHOLD_TOKENS = 30_000
_ENTRY_TTL_S = 3600.0
_MAX_ENTRIES = 4096
_CODEX_AUTO_CACHE_MIN_TOKENS = 1024
_DEFAULT_GENERIC_WARM_WRITE_TOKENS = 4096
_DEFAULT_CODEX_WARM_WRITE_TOKENS = 8192
_COLD_WRITE_MIN_TOKENS = 20_000

_last_end: dict[str, tuple[float, bool]] = {}
_codex_timing: dict[str, dict[str, float | bool]] = {}
_codex_health: dict[str, dict] = {}
_lock = threading.Lock()


def uses_codex_cache_timing(cache_profile: str) -> bool:
    return cache_profile == CACHE_PROFILE_CODEX


def settle_enabled() -> bool:
    val = os.environ.get('TOFU_CACHE_SETTLE', '0')
    return val.strip().lower() not in ('0', 'false', 'no', 'off', '')


def settle_window_ms() -> float:
    try:
        v = float(os.environ.get('TOFU_CACHE_SETTLE_MS', '1500'))
        return v if v > 0 else 1500.0
    except (ValueError, TypeError) as e:
        logger.debug('[CacheSettle] TOFU_CACHE_SETTLE_MS parse failed, default: %s', e)
        return 1500.0


def settle_max_wait_ms() -> float:
    try:
        v = float(os.environ.get('TOFU_CACHE_SETTLE_MAX_MS', '4000'))
        return v if v > 0 else 4000.0
    except (ValueError, TypeError) as e:
        logger.debug('[CacheSettle] TOFU_CACHE_SETTLE_MAX_MS parse failed, default: %s', e)
        return 4000.0


def settle_cold_enabled() -> bool:
    val = os.environ.get('TOFU_CACHE_SETTLE_COLD', '0')
    return val.strip().lower() in ('1', 'true', 'yes', 'on')


def settle_cold_window_ms() -> float:
    try:
        v = float(os.environ.get('TOFU_CACHE_SETTLE_COLD_MS', '18000'))
        return v if v > 0 else 18000.0
    except (ValueError, TypeError) as e:
        logger.debug('[CacheSettle] TOFU_CACHE_SETTLE_COLD_MS parse failed, default: %s', e)
        return 18000.0


def settle_cold_max_wait_ms() -> float:
    try:
        v = float(os.environ.get('TOFU_CACHE_SETTLE_COLD_MAX_MS', '20000'))
        return v if v > 0 else 20000.0
    except (ValueError, TypeError) as e:
        logger.debug('[CacheSettle] TOFU_CACHE_SETTLE_COLD_MAX_MS parse failed, default: %s', e)
        return 20000.0


def settle_threshold_tokens() -> int:
    raw = os.environ.get('TOFU_CACHE_SETTLE_THRESHOLD_TOKENS')
    if raw is not None:
        try:
            v = int(raw)
            if v > 0:
                return v
        except (ValueError, TypeError) as e:
            logger.debug('[CacheSettle] TOFU_CACHE_SETTLE_THRESHOLD_TOKENS parse failed: %s', e)
    return _DEFAULT_SETTLE_THRESHOLD_TOKENS


def _generic_warm_write_tokens() -> int:
    try:
        value = int(os.environ.get(
            'TOFU_CACHE_SETTLE_WARM_WRITE_TOKENS',
            str(_DEFAULT_GENERIC_WARM_WRITE_TOKENS)))
        if value > 0:
            return value
    except (TypeError, ValueError) as exc:
        logger.debug('[CacheSettle] generic warm-write threshold parse failed: %s', exc)
    return _DEFAULT_GENERIC_WARM_WRITE_TOKENS


def _codex_warm_write_tokens() -> int:
    try:
        value = int(os.environ.get(
            'TOFU_CACHE_SETTLE_CODEX_WARM_WRITE_TOKENS',
            str(_DEFAULT_CODEX_WARM_WRITE_TOKENS)))
        if value >= _CODEX_AUTO_CACHE_MIN_TOKENS:
            return value
    except (TypeError, ValueError) as exc:
        logger.debug('[CacheSettle] Codex warm-write threshold parse failed: %s', exc)
    return _DEFAULT_CODEX_WARM_WRITE_TOKENS


def _codex_visibility_window_ms() -> float:
    try:
        value = float(os.environ.get('TOFU_CACHE_SETTLE_CODEX_VISIBILITY_MS', '5000'))
        return value if value > 0 else 5000.0
    except (TypeError, ValueError) as exc:
        logger.debug('[CacheSettle] Codex visibility window parse failed: %s', exc)
        return 5000.0


def _codex_send_interval_ms() -> float:
    try:
        value = float(os.environ.get('TOFU_CACHE_SETTLE_CODEX_SEND_INTERVAL_MS', '4200'))
        return value if value > 0 else 4200.0
    except (TypeError, ValueError) as exc:
        logger.debug('[CacheSettle] Codex send interval parse failed: %s', exc)
        return 4200.0


def _codex_max_wait_ms() -> float:
    try:
        value = float(os.environ.get('TOFU_CACHE_SETTLE_CODEX_MAX_MS', '6000'))
        return value if value > 0 else 6000.0
    except (TypeError, ValueError) as exc:
        logger.debug('[CacheSettle] Codex max wait parse failed: %s', exc)
        return 6000.0


def _codex_threshold_tokens() -> int:
    try:
        value = int(os.environ.get(
            'TOFU_CACHE_SETTLE_CODEX_THRESHOLD_TOKENS',
            str(_CODEX_AUTO_CACHE_MIN_TOKENS)))
        return value if value > 0 else _CODEX_AUTO_CACHE_MIN_TOKENS
    except (TypeError, ValueError) as exc:
        logger.debug('[CacheSettle] Codex threshold parse failed: %s', exc)
        return _CODEX_AUTO_CACHE_MIN_TOKENS


def estimate_prefix_tokens(body_or_messages) -> int:
    if not settle_enabled():
        return 0
    try:
        if isinstance(body_or_messages, dict):
            admitted = validated_admitted_input_tokens(
                body_or_messages.get(ADMITTED_INPUT_TOKENS_KEY))
            if admitted is not None:
                return admitted
        elif not isinstance(body_or_messages, list):
            return 0
        return int(_bridge.call('cache_settle_estimate_prefix_tokens', {
            'body_or_messages': body_or_messages,
        }))
    except Exception as error:
        logger.debug('[CacheSettle] estimate_prefix_tokens failed: %s', error)
        return 0


def _prune_table_locked(table: dict, timestamps: dict[str, float], now: float) -> None:
    for cid in _bridge.call('cache_settle_keys_to_prune', {
        'entries': timestamps,
        'now': float(now),
        'ttl_s': _ENTRY_TTL_S,
        'max_entries': _MAX_ENTRIES,
    }):
        table.pop(cid, None)


def _prune_locked(now: float) -> None:
    _prune_table_locked(_last_end, {k: float(v[0]) for k, v in _last_end.items()}, now)
    for table in (_codex_timing, _codex_health):
        _prune_table_locked(
            table,
            {k: float(v.get('last_end') or v.get('updated') or 0.0) for k, v in table.items()},
            now,
        )


def is_cold_write(usage) -> bool:
    if not isinstance(usage, dict):
        return False
    u = normalize_usage(usage)
    return bool(_bridge.call('cache_settle_is_cold_write', {
        'cache_write': int(u['cache_write']),
        'cache_read': int(u['cache_read']),
    }))


def generic_cache_write_pending(usage) -> bool:
    if not isinstance(usage, dict):
        return True
    normalized = normalize_usage(usage)
    has_raw = 'cache_creation_input_tokens' in usage
    raw_creation = None
    raw_invalid = False
    if has_raw:
        raw_val = usage.get('cache_creation_input_tokens')
        if isinstance(raw_val, bool) or raw_val is None:
            raw_invalid = True
        else:
            try:
                raw_creation = int(raw_val)
            except (TypeError, ValueError):
                raw_invalid = True
    uncached_input, total_input = split_input_tokens(usage)
    return bool(_bridge.call('cache_settle_generic_write_pending', {
        'cache_write': int(normalized['cache_write']),
        'cache_read': int(normalized['cache_read']),
        'has_raw_creation_key': has_raw,
        'raw_creation': raw_creation,
        'raw_creation_invalid': raw_invalid,
        'uncached_input': int(uncached_input),
        'total_input': int(total_input),
        'warm_write_tokens': _generic_warm_write_tokens(),
    }))


def codex_cache_write_pending(usage) -> bool:
    if not isinstance(usage, dict):
        return False
    normalized = normalize_usage(usage)
    try:
        input_tokens = int(usage.get('prompt_tokens') or usage.get('input_tokens') or 0)
    except (TypeError, ValueError) as exc:
        logger.debug('[CacheSettle] invalid input-token count: %s', exc)
        return False
    return bool(_bridge.call('cache_settle_codex_write_pending', {
        'input_tokens': input_tokens,
        'cache_read': int(normalized['cache_read']),
        'codex_warm_write_tokens': _codex_warm_write_tokens(),
    }))


def record_stream_end(conv_id: str, *, now: float | None = None,
                      cold_write: bool = False, cache_profile: str = '',
                      pending_write: bool | None = None) -> None:
    if not conv_id or not settle_enabled():
        return
    ts = now if now is not None else time.time()
    with _lock:
        if pending_write is False:
            _last_end.pop(conv_id, None)
        else:
            _last_end[conv_id] = (ts, bool(cold_write))
        if uses_codex_cache_timing(cache_profile):
            state = _codex_timing.setdefault(conv_id, {})
            state['last_end'] = ts
            state['pending_write'] = bool(pending_write)
        if len(_last_end) > _MAX_ENTRIES:
            _prune_locked(ts)


def _codex_compute_wait_s(conv_id: str, est_tokens: int,
                          now: float) -> tuple[float, str]:
    with _lock:
        state = dict(_codex_timing.get(conv_id) or {})
    if not state:
        return 0.0, ''
    res = _bridge.call('cache_settle_compute_codex_wait', {
        'est_tokens': int(est_tokens),
        'threshold_tokens': _codex_threshold_tokens(),
        'now': float(now),
        'last_send': float(state.get('last_send') or 0.0),
        'last_end': float(state.get('last_end') or 0.0),
        'pending_write': bool(state.get('pending_write')),
        'send_interval_ms': _codex_send_interval_ms(),
        'visibility_window_ms': _codex_visibility_window_ms(),
        'max_wait_ms': _codex_max_wait_ms(),
    })
    return float(res[0]), str(res[1])


def _record_codex_send(conv_id: str, sent_at: float) -> None:
    with _lock:
        state = _codex_timing.setdefault(conv_id, {})
        state['last_send'] = sent_at
        if len(_codex_timing) > _MAX_ENTRIES:
            _prune_locked(sent_at)


def _compute_wait_s(conv_id: str, est_tokens: int, now: float | None) -> tuple[float, float, float]:
    enabled = settle_enabled()
    if not enabled or not conv_id:
        return 0.0, 0.0, 0.0
    ts_now = now if now is not None else time.time()
    with _lock:
        last = _last_end.get(conv_id)
    res = _bridge.call('cache_settle_compute_generic_wait', {
        'enabled': enabled,
        'conv_id': str(conv_id),
        'est_tokens': int(est_tokens),
        'threshold_tokens': settle_threshold_tokens(),
        'now': float(ts_now),
        'last_ts': float(last[0]) if last is not None else None,
        'last_cold': bool(last[1]) if last is not None else False,
        'cold_enabled': settle_cold_enabled(),
        'window_ms': settle_window_ms(),
        'max_wait_ms': settle_max_wait_ms(),
        'cold_window_ms': settle_cold_window_ms(),
        'cold_max_wait_ms': settle_cold_max_wait_ms(),
    })
    return float(res[0]), float(res[1]), float(res[2])


def _log_hold(wait_s: float, est_tokens: int, conv_id: str, elapsed: float,
              window_s: float, log_prefix: str) -> None:
    logger.info('%s [CacheSettle] holding %.2fs before big prefix (~%dk tok) '
                'conv=%s so prior round cache write settles (%.2fs since prior '
                'stream end, window %.2fs)', log_prefix, wait_s,
                est_tokens // 1000, conv_id, elapsed, window_s)


def _sleep_sync(wait_s: float, abort_check) -> None:
    try:
        from lib.llm._transport import abortable_sleep
        abortable_sleep(wait_s, abort_check)
    except ImportError as exc:
        logger.debug('[CacheSettle] abortable_sleep unavailable, plain sleep: %s', exc)
        time.sleep(wait_s)


async def _sleep_async(wait_s: float, abort_check) -> None:
    try:
        from lib.llm._transport import async_abortable_sleep
        await async_abortable_sleep(wait_s, abort_check)
    except ImportError as exc:
        logger.debug('[CacheSettle] async_abortable_sleep unavailable: %s', exc)
        import asyncio
        await asyncio.sleep(wait_s)


def settle_before_send(conv_id: str, est_tokens: int, *,
                       abort_check=None, log_prefix: str = '',
                       now: float | None = None,
                       cache_profile: str = '') -> float:
    started_at = now if now is not None else time.time()
    if (uses_codex_cache_timing(cache_profile) and settle_enabled()
            and conv_id and est_tokens >= _codex_threshold_tokens()):
        wait_s, reason = _codex_compute_wait_s(conv_id, est_tokens, started_at)
        if wait_s > 0:
            logger.info('%s [CacheSettle] holding %.2fs for Codex conv=%s (~%dk tok; %s)',
                        log_prefix, wait_s, conv_id, est_tokens // 1000, reason)
            _sleep_sync(wait_s, abort_check)
        _record_codex_send(conv_id, started_at + wait_s)
        return wait_s
    wait_s, elapsed, window_s = _compute_wait_s(conv_id, est_tokens, started_at)
    if wait_s <= 0:
        return 0.0
    _log_hold(wait_s, est_tokens, conv_id, elapsed, window_s, log_prefix)
    _sleep_sync(wait_s, abort_check)
    return wait_s


async def async_settle_before_send(conv_id: str, est_tokens: int, *,
                                   abort_check=None, log_prefix: str = '',
                                   now: float | None = None,
                                   cache_profile: str = '') -> float:
    started_at = now if now is not None else time.time()
    if (uses_codex_cache_timing(cache_profile) and settle_enabled()
            and conv_id and est_tokens >= _codex_threshold_tokens()):
        wait_s, reason = _codex_compute_wait_s(conv_id, est_tokens, started_at)
        if wait_s > 0:
            logger.info('%s [CacheSettle] holding %.2fs for Codex conv=%s (~%dk tok; %s)',
                        log_prefix, wait_s, conv_id, est_tokens // 1000, reason)
            await _sleep_async(wait_s, abort_check)
        _record_codex_send(conv_id, started_at + wait_s)
        return wait_s
    wait_s, elapsed, window_s = _compute_wait_s(conv_id, est_tokens, started_at)
    if wait_s <= 0:
        return 0.0
    _log_hold(wait_s, est_tokens, conv_id, elapsed, window_s, log_prefix)
    await _sleep_async(wait_s, abort_check)
    return wait_s


def observe_codex_cache(conv_id: str, usage) -> dict:
    if not conv_id or not isinstance(usage, dict):
        return {}
    exact = reported_responses_input_usage(usage) or {}
    cache_read = exact.get('cache_read')
    input_tokens = exact.get('input_tokens')
    now = time.time()
    with _lock:
        previous = dict(_codex_health.get(conv_id) or {})
        out = _bridge.call('cache_settle_observe_codex', {
            'previous': previous or None,
            'input_tokens': input_tokens,
            'cache_read': cache_read,
            'wire_bytes': usage.get('_wire_bytes'),
            'wire_region': usage.get('_wire_region'),
            'wire_routing': usage.get('_wire_routing'),
            'now': float(now),
        })
        result = dict(out['result'])
        _codex_health[conv_id] = dict(out['health'])
        if len(_codex_health) > _MAX_ENTRIES:
            _prune_locked(now)

    usage['_codex_cache'] = result
    status = result.get('status')
    if status in ('implicit_breakpoint_fallback', 'upstream_cache_miss'):
        logger.warning(
            '[CodexCache] conv=%s call=%d status=%s cached=%d->%d '
            'drop=%d input=%d append_only=%s. No change in the captured '
            'client prefix or routing; the provider read drop alone does '
            'not establish its upstream cause.',
            conv_id, result['call'], status, result['previous_cached_tokens'],
            cache_read, result['drop_tokens'], input_tokens, result['wire_append_only'])
    elif status == 'write_visibility_miss':
        logger.info('[CodexCache] conv=%s call=%d consecutive observed '
                    'zero reads; write visibility is unverified (input=%d)',
                    conv_id, result['call'], input_tokens)
    return result


def _reset_settle_for_tests() -> None:
    with _lock:
        _last_end.clear()
        _codex_timing.clear()
        _codex_health.clear()
