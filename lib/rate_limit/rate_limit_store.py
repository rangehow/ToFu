"""Pluggable rate-limit counter and token-bucket stores (pure-Rust backed)."""

from __future__ import annotations

import os
import threading
import time
import uuid
import weakref
from collections.abc import Callable
from typing import Tuple

from lib.log import get_logger
from lib.rate_limit.rate_limit_policy import rate_limit_memory_bucket_capacity, rate_limit_memory_event_capacity
from lib.server_boot._tail_bridge import call as _tail_call, daemon_generation as _tail_gen, queue_drop as _tail_queue_drop

logger = get_logger(__name__)

_MAX_ENDPOINT_KEY_CHARS = 256
_MAX_CLIENT_KEY_CHARS = 512
_TOKEN_BUCKET_KEY_TTL = 7 * 86400


def _bounded_identity_part(value: object, *, maximum_chars: int) -> str:
    return str(_tail_call('rate_limit.bounded_identity', {'value': str(value), 'maximum_chars': int(maximum_chars)}, sanitize=True, strict=False))


class MemoryRateLimitStore:
    """Finite process-local exact sliding-window counters (Rust-owned LRU)."""

    _CLEANUP_INTERVAL = 300

    def __init__(self, *, bucket_capacity: int | None = None, event_capacity: int | None = None, clock: Callable[[], float] | None = None):
        resolved_buckets = rate_limit_memory_bucket_capacity() if bucket_capacity is None else int(bucket_capacity)
        resolved_events = rate_limit_memory_event_capacity(resolved_buckets) if event_capacity is None else int(event_capacity)
        res = _tail_call('rate_limit.memory_store_create', {'bucket_capacity': resolved_buckets, 'event_capacity': resolved_events})
        self._handle_id = int(res['handle_id'])
        self._bucket_capacity, self._event_capacity = resolved_buckets, resolved_events
        self._clock = clock or time.monotonic
        weakref.finalize(self, _tail_queue_drop, 'rate_limit.memory_store_drop', {'handle_id': self._handle_id}, _tail_gen())

    @staticmethod
    def _key(endpoint: str, client_key: str) -> tuple[str, str]:
        return (_bounded_identity_part(endpoint, maximum_chars=_MAX_ENDPOINT_KEY_CHARS),
                _bounded_identity_part(client_key, maximum_chars=_MAX_CLIENT_KEY_CHARS))

    def record_and_check(self, endpoint: str, ip: str, limit: int, per_seconds: int) -> Tuple[bool, int]:
        res = _tail_call('rate_limit.memory_store_record_and_check', {
            'handle_id': self._handle_id, 'endpoint': str(endpoint), 'ip': str(ip),
            'limit': int(limit), 'per_seconds': int(per_seconds), 'now': float(self._clock()),
        })
        return bool(res['allowed']), int(res['count'])

    def stats(self) -> dict[str, int | str]:
        return dict(_tail_call('rate_limit.memory_store_stats', {'handle_id': self._handle_id}))


class DatabaseRateLimitStore:
    """Sidecar-backed counter via one atomic semantic command."""

    def __init__(self, client_provider=None):
        if client_provider is None:
            from lib.storage import get_storage_client
            client_provider = lambda: get_storage_client(write=True)
        self._client_provider = client_provider
        self._db_available = True

    def record_and_check(self, endpoint: str, ip: str, limit: int, per_seconds: int) -> Tuple[bool, int]:
        if not self._db_available:
            return True, 0
        try:
            cid = uuid.uuid4().hex
            res = self._client_provider().command(
                'rate_limit.record_and_check',
                {'endpoint': endpoint, 'client_key': ip, 'event_id': cid, 'limit': limit, 'per_seconds': per_seconds},
                cid, deadline=2.0)
            return bool(res['allowed']), int(res['count'])
        except Exception as exc:
            from lib.storage.errors import StorageError
            if isinstance(exc, StorageError) and exc.code in {'database_integrity', 'database_protocol_error'}:
                self._db_available = False
                logger.warning('[RateLimitStore] storage contract unavailable code=%s; failing open', exc.code)
            else:
                logger.warning('[RateLimitStore] storage request failed type=%s; failing open', type(exc).__name__)
            return True, 0


class RedisTokenBucketStore:
    """Redis-backed token bucket for per-principal API quotas."""

    _KEY_NS = 'tofu:rlb'
    _WATCH_RETRIES = 64
    _RETRY_MIN = 0.5
    _RETRY_MAX = 30.0
    _WARN_INTERVAL = 30.0
    _SKIP = object()

    def __init__(self, *, fail_open: bool = True, redis_url: str = ''):
        self._client = None
        self._available = False
        self._lock = threading.Lock()
        self._next_retry_at = 0.0
        self._retry_delay = self._RETRY_MIN
        self._last_warn_at = 0.0
        self._fail_open = bool(fail_open)
        self._redis_url = str(redis_url or '').strip()

    @property
    def fail_open(self) -> bool:
        return self._fail_open

    def _new_client(self):
        import redis
        url = self._redis_url or os.environ.get('TOFU_REDIS_URL') or 'redis://127.0.0.1:6379/0'
        return redis.Redis.from_url(url, socket_connect_timeout=1.0, socket_timeout=1.0, decode_responses=True)

    def _redis(self):
        with self._lock:
            if self._client is not None and self._available:
                return self._client
            if time.time() < self._next_retry_at:
                return None
            try:
                self._client = self._new_client()
                self._available = True
                self._retry_delay = self._RETRY_MIN
                return self._client
            except Exception as e:
                self._schedule_retry_locked(e, 'connect')
                return None

    def _schedule_retry_locked(self, error, operation: str) -> None:
        bo = _tail_call('rate_limit.retry_backoff', {
            'now': time.time(), 'retry_delay': self._retry_delay, 'retry_max': self._RETRY_MAX,
            'last_warn_at': self._last_warn_at, 'warn_interval': self._WARN_INTERVAL,
        })
        self._available = False
        self._next_retry_at, self._retry_delay, self._last_warn_at = (
            float(bo['next_retry_at']), float(bo['next_delay']), float(bo['next_warn_at']))
        if bo['should_warn']:
            logger.warning('[RateLimitStore] redis token-bucket %s failed (%s) — policy=%s; reconnect in %.1fs',
                           operation, error, 'open' if self._fail_open else 'closed', float(bo['reconnect_in']))

    def _command_failed(self, error, operation: str) -> None:
        with self._lock:
            old, self._client = self._client, None
            self._schedule_retry_locked(error, operation)
        if old is not None:
            try:
                pool = getattr(old, 'connection_pool', None)
                if pool is not None:
                    pool.disconnect()
            except Exception as e:
                logger.debug('[RateLimitStore] redis client close failed: %s', e)

    def _k(self, name: str) -> str:
        return f"{self._KEY_NS}:{_bounded_identity_part(name, maximum_chars=_MAX_CLIENT_KEY_CHARS)}"

    def _bucket_op(self, name: str, op: str, capacity, refill_rate, n: float, now: float):
        from redis import WatchError
        r = self._redis()
        if r is None:
            return None
        key = self._k(name)
        try:
            for attempt in range(self._WATCH_RETRIES):
                with r.pipeline() as pipe:
                    try:
                        pipe.watch(key)
                        tx = _tail_call('rate_limit.redis_bucket_transition', {
                            'op': op, 'data': pipe.hgetall(key) or {},
                            'capacity': None if capacity is None else float(capacity),
                            'refill_rate': None if refill_rate is None else float(refill_rate),
                            'n': float(n), 'now': float(now),
                        })
                        if tx['skip']:
                            pipe.unwatch()
                            return self._SKIP
                        pipe.multi()
                        pipe.hset(key, mapping=tx['mapping'])
                        pipe.expire(key, _TOKEN_BUCKET_KEY_TTL)
                        pipe.execute()
                        return tx['result'], float(tx['tokens'])
                    except WatchError:
                        if attempt >= 2:
                            time.sleep(0.0002 * min(attempt, 10))
                        continue
            logger.warning('[RateLimitStore] token-bucket watch retries exhausted for %s', name)
            return None
        except Exception as e:
            self._command_failed(e, 'bucket_op')
            return None

    def bucket_try_consume(self, name: str, capacity: float, refill_rate: float, n: float, now: float):
        return self._bucket_op(name, 'try_consume', capacity, refill_rate, n, now)

    def bucket_refund(self, name: str, capacity: float, refill_rate: float, n: float, now: float):
        out = self._bucket_op(name, 'refund', capacity, refill_rate, n, now)
        return None if out in (None, self._SKIP) else out[1]

    def bucket_consume_force(self, name: str, n: float, now: float, *, capacity=None, refill_rate=None):
        out = self._bucket_op(name, 'consume_force', capacity, refill_rate, n, now)
        return None if out in (None, self._SKIP) else out[1]


_store_lock, _store, _store_backend = threading.Lock(), None, ''
_token_bucket_lock, _token_bucket_store, _token_bucket_cache_key = threading.Lock(), None, None


def _deployment_config():
    try:
        from runtime_guards import load_deployment_configuration
        return load_deployment_configuration(allow_test_backend_override=(os.environ.get('TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE') == '1'))
    except Exception as e:
        logger.debug('[RateLimitStore] deployment config unavailable: %s', e)
        return None


def _deployment_mode() -> str:
    dep = _deployment_config()
    return dep.mode if dep is not None else 'personal'


def get_store():
    global _store, _store_backend
    sel = _tail_call('rate_limit.select_backend', {'kind': 'event', 'deployment_mode': _deployment_mode(), 'explicit': os.environ.get('TOFU_RATE_LIMIT_BACKEND') or ''})
    if sel.get('unknown') is not None:
        logger.warning('[RateLimitStore] Unknown backend %r — defaulting to memory', sel['unknown'])
    desired = str(sel['desired'])
    with _store_lock:
        if _store is not None and _store_backend == desired:
            return _store
        _store = DatabaseRateLimitStore() if desired == 'db' else MemoryRateLimitStore()
        _store_backend = desired
        logger.info('[RateLimitStore] backend=%s active%s', desired, ' (deployment-mode default)' if sel['defaulted'] else '')
    return _store


def rate_limit_store_stats() -> dict[str, int | str | bool]:
    with _store_lock:
        active_store, active_backend = _store, _store_backend
    if isinstance(active_store, MemoryRateLimitStore):
        return active_store.stats()
    if isinstance(active_store, DatabaseRateLimitStore):
        return {'backend': 'db', 'available': active_store._db_available}
    return {'backend': active_backend or 'uninitialized'}


def get_token_bucket_store():
    global _token_bucket_store, _token_bucket_cache_key
    dep = _deployment_config()
    sel = _tail_call('rate_limit.select_backend', {
        'kind': 'token_bucket', 'deployment_mode': dep.mode if dep is not None else 'personal',
        'explicit': os.environ.get('TOFU_API_BUCKET_BACKEND') or '',
        'redis_url': getattr(dep, 'redis_url', '') if dep is not None else '',
    })
    if sel.get('unknown') is not None:
        logger.warning('[RateLimitStore] unknown token-bucket backend %r — defaulting to memory', sel['unknown'])
    desired, fail_open, cache_key = str(sel['desired']), bool(sel['fail_open']), str(sel['cache_key'])
    with _token_bucket_lock:
        if _token_bucket_cache_key == cache_key:
            return _token_bucket_store
        _token_bucket_store = RedisTokenBucketStore(fail_open=fail_open, redis_url=str(sel['redis_url'])) if desired == 'redis' else None
        _token_bucket_cache_key = cache_key
        logger.info('[RateLimitStore] token_bucket backend=%s admission_failure_policy=%s active', desired, 'open' if fail_open else 'closed')
    return _token_bucket_store


def reset_for_test():
    global _store, _store_backend, _token_bucket_store, _token_bucket_cache_key
    with _store_lock:
        _store, _store_backend = None, ''
    with _token_bucket_lock:
        _token_bucket_store, _token_bucket_cache_key = None, None
