"""lib/llm_dispatch/cache_settle.py — Cache write-visibility settle gate (Rust-backed)."""

from __future__ import annotations

from collections.abc import MutableMapping
import os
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
_CODEX_AUTO_CACHE_MIN_TOKENS = 1024
_DEFAULT_GENERIC_WARM_WRITE_TOKENS = 4096
_DEFAULT_CODEX_WARM_WRITE_TOKENS = 8192


class _CodexHealthProxy(MutableMapping):
    """MutableMapping proxy over the Rust daemon's Codex cache health table."""

    def __getitem__(self, key: str) -> dict:
        val = _bridge.call('cache_settle_health_get', {'conv_id': str(key)})
        if val is None:
            raise KeyError(key)
        return val

    def __setitem__(self, key: str, value: dict) -> None:
        _bridge.call('cache_settle_health_set', {'conv_id': str(key), 'value': dict(value)})

    def __delitem__(self, key: str) -> None:
        if not _bridge.call('cache_settle_health_del', {'conv_id': str(key)}):
            raise KeyError(key)

    def __iter__(self):
        return iter(_bridge.call('cache_settle_health_keys', {}))

    def __len__(self) -> int:
        return len(_bridge.call('cache_settle_health_keys', {}))

    def clear(self) -> None:
        _bridge.call('cache_settle_health_clear', {})


_codex_health: MutableMapping[str, dict] = _CodexHealthProxy()


def _env_float(name: str, default: float) -> float:
    try:
        v = float(os.environ.get(name, str(default)))
        return v if v > 0 else default
    except (ValueError, TypeError) as exc:
        logger.debug('[CacheSettle] %s parse failed, default: %s', name, exc)
        return default


def _env_int(name: str, default: int, *, minimum: int = 1) -> int:
    try:
        v = int(os.environ.get(name, str(default)))
        return v if v >= minimum else default
    except (ValueError, TypeError) as exc:
        logger.debug('[CacheSettle] %s parse failed, default: %s', name, exc)
        return default


def uses_codex_cache_timing(cache_profile: str) -> bool:
    return cache_profile == CACHE_PROFILE_CODEX


def settle_enabled() -> bool:
    return os.environ.get('TOFU_CACHE_SETTLE', '0').strip().lower() not in ('0', 'false', 'no', 'off', '')


def settle_window_ms() -> float:
    return _env_float('TOFU_CACHE_SETTLE_MS', 1500.0)


def settle_max_wait_ms() -> float:
    return _env_float('TOFU_CACHE_SETTLE_MAX_MS', 4000.0)


def settle_cold_enabled() -> bool:
    return os.environ.get('TOFU_CACHE_SETTLE_COLD', '0').strip().lower() in ('1', 'true', 'yes', 'on')


def settle_cold_window_ms() -> float:
    return _env_float('TOFU_CACHE_SETTLE_COLD_MS', 18000.0)


def settle_cold_max_wait_ms() -> float:
    return _env_float('TOFU_CACHE_SETTLE_COLD_MAX_MS', 20000.0)


def settle_threshold_tokens() -> int:
    return _env_int('TOFU_CACHE_SETTLE_THRESHOLD_TOKENS', _DEFAULT_SETTLE_THRESHOLD_TOKENS)


def _generic_warm_write_tokens() -> int:
    return _env_int('TOFU_CACHE_SETTLE_WARM_WRITE_TOKENS', _DEFAULT_GENERIC_WARM_WRITE_TOKENS)


def _codex_warm_write_tokens() -> int:
    return _env_int('TOFU_CACHE_SETTLE_CODEX_WARM_WRITE_TOKENS', _DEFAULT_CODEX_WARM_WRITE_TOKENS,
                    minimum=_CODEX_AUTO_CACHE_MIN_TOKENS)


def _codex_visibility_window_ms() -> float:
    return _env_float('TOFU_CACHE_SETTLE_CODEX_VISIBILITY_MS', 5000.0)


def _codex_send_interval_ms() -> float:
    return _env_float('TOFU_CACHE_SETTLE_CODEX_SEND_INTERVAL_MS', 4200.0)


def _codex_max_wait_ms() -> float:
    return _env_float('TOFU_CACHE_SETTLE_CODEX_MAX_MS', 6000.0)


def _codex_threshold_tokens() -> int:
    return _env_int('TOFU_CACHE_SETTLE_CODEX_THRESHOLD_TOKENS', _CODEX_AUTO_CACHE_MIN_TOKENS)


def estimate_prefix_tokens(body_or_messages) -> int:
    if not settle_enabled():
        return 0
    try:
        if isinstance(body_or_messages, dict):
            admitted = validated_admitted_input_tokens(body_or_messages.get(ADMITTED_INPUT_TOKENS_KEY))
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


def is_cold_write(usage) -> bool:
    if not isinstance(usage, dict):
        return False
    u = normalize_usage(usage)
    return bool(_bridge.call('cache_settle_is_cold_write', {
        'cache_write': int(u['cache_write']), 'cache_read': int(u['cache_read']),
    }))


def generic_cache_write_pending(usage) -> bool:
    if not isinstance(usage, dict):
        return True
    normalized = normalize_usage(usage)
    has_raw = 'cache_creation_input_tokens' in usage
    raw_creation, raw_invalid = None, False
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
    _bridge.call('cache_settle_record_end', {
        'conv_id': str(conv_id),
        'now': float(now if now is not None else time.time()),
        'cold_write': bool(cold_write),
        'cache_profile': str(cache_profile or ''),
        'pending_write': pending_write,
        'enabled': True,
    })


def _plan_before_send(conv_id: str, est_tokens: int, started_at: float,
                      log_prefix: str, cache_profile: str) -> dict:
    return _bridge.call('cache_settle_plan_before_send', {
        'enabled': settle_enabled(),
        'conv_id': str(conv_id or ''),
        'est_tokens': int(est_tokens),
        'now': float(started_at),
        'cache_profile': str(cache_profile or ''),
        'log_prefix': str(log_prefix or ''),
        'threshold_tokens': settle_threshold_tokens(),
        'cold_enabled': settle_cold_enabled(),
        'window_ms': settle_window_ms(),
        'max_wait_ms': settle_max_wait_ms(),
        'cold_window_ms': settle_cold_window_ms(),
        'cold_max_wait_ms': settle_cold_max_wait_ms(),
        'codex_threshold_tokens': _codex_threshold_tokens(),
        'codex_send_interval_ms': _codex_send_interval_ms(),
        'codex_visibility_window_ms': _codex_visibility_window_ms(),
        'codex_max_wait_ms': _codex_max_wait_ms(),
    })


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
        logger.debug('[CacheSettle] async_abortable_sleep unavailable, plain sleep: %s', exc)
        import asyncio
        await asyncio.sleep(wait_s)


def settle_before_send(conv_id: str, est_tokens: int, *,
                       abort_check=None, log_prefix: str = '',
                       now: float | None = None,
                       cache_profile: str = '') -> float:
    started_at = now if now is not None else time.time()
    plan = _plan_before_send(conv_id, est_tokens, started_at, log_prefix, cache_profile)
    wait_s = float(plan.get('wait_s') or 0.0)
    if wait_s > 0:
        if plan.get('log_message'):
            logger.info('%s', plan['log_message'])
        _sleep_sync(wait_s, abort_check)
    if plan.get('record_codex_send_after_sleep'):
        _bridge.call('cache_settle_record_end', {
            'kind': 'codex_send', 'conv_id': str(conv_id), 'now': float(started_at + wait_s),
        })
    return wait_s


async def async_settle_before_send(conv_id: str, est_tokens: int, *,
                                   abort_check=None, log_prefix: str = '',
                                   now: float | None = None,
                                   cache_profile: str = '') -> float:
    started_at = now if now is not None else time.time()
    plan = _plan_before_send(conv_id, est_tokens, started_at, log_prefix, cache_profile)
    wait_s = float(plan.get('wait_s') or 0.0)
    if wait_s > 0:
        if plan.get('log_message'):
            logger.info('%s', plan['log_message'])
        await _sleep_async(wait_s, abort_check)
    if plan.get('record_codex_send_after_sleep'):
        _bridge.call('cache_settle_record_end', {
            'kind': 'codex_send', 'conv_id': str(conv_id), 'now': float(started_at + wait_s),
        })
    return wait_s


def observe_codex_cache(conv_id: str, usage) -> dict:
    if not conv_id or not isinstance(usage, dict):
        return {}
    exact = reported_responses_input_usage(usage) or {}
    out = _bridge.call('cache_settle_observe_codex_store', {
        'conv_id': str(conv_id),
        'input_tokens': exact.get('input_tokens'),
        'cache_read': exact.get('cache_read'),
        'wire_bytes': usage.get('_wire_bytes'),
        'wire_region': usage.get('_wire_region'),
        'wire_routing': usage.get('_wire_routing'),
        'now': float(time.time()),
    })
    result = dict(out['result'])
    usage['_codex_cache'] = result
    lvl, msg = out.get('log_level'), out.get('log_message')
    if msg:
        (logger.warning if lvl == 'warning' else logger.info)('%s', msg)
    return result


def _reset_settle_for_tests() -> None:
    _bridge.call('cache_settle_reset', {})
