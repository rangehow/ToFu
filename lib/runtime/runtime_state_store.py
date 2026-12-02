"""Shared lease / counter / heartbeat store backed by pure-Rust `tofu-server-platform`."""
from __future__ import annotations

import os
import threading
import time
from typing import Iterable, List, cast

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)


class InProcRuntimeStateStore:
    """In-process lease store with wall-clock TTL expiry (state held in Rust)."""

    _CLEANUP_INTERVAL = 300

    def __init__(self) -> None:
        self._id: int = int(_rust_call('runtime.state_store.inproc_create')['id'])

    def _op(self, name: str, **kw):
        return _rust_call(f'runtime.state_store.{name}', {'id': self._id, **kw})

    def close(self) -> None:
        if self._id:
            store_id, self._id = self._id, 0
            _rust_call('runtime.state_store.inproc_drop', {'id': store_id})

    def acquire_lease(self, kind: str, key: str, ttl: float) -> bool:
        return bool(self._op('acquire_lease', kind=kind, key=key, ttl=float(ttl)))

    def acquire_slot(self, kind: str, slot_key: str, limit: int, ttl: float, count_prefix: str) -> bool:
        return bool(self._op('acquire_slot', kind=kind, slot_key=slot_key,
                             limit=int(limit), ttl=float(ttl), count_prefix=count_prefix))

    def release_slot(self, kind: str, slot_key: str, count_prefix: str) -> None:
        self._op('release_slot', kind=kind, slot_key=slot_key, count_prefix=count_prefix)

    def refresh_slots(self, kind: str, slot_keys: Iterable[str], ttl: float, count_prefix: str) -> None:
        self._op('refresh_slots', kind=kind, slot_keys=list(slot_keys),
                 ttl=float(ttl), count_prefix=count_prefix)

    def count_slots(self, kind: str, count_prefix: str) -> int:
        return int(self._op('count_slots', kind=kind, count_prefix=count_prefix))

    def live_slot_members(self, kind: str, count_prefix: str) -> List[str]:
        return list(self._op('live_slot_members', kind=kind, count_prefix=count_prefix))

    def refresh_lease(self, kind: str, key: str, ttl: float) -> bool:
        return bool(self._op('refresh_lease', kind=kind, key=key, ttl=float(ttl)))

    def release_lease(self, kind: str, key: str) -> None:
        self._op('release_lease', kind=kind, key=key)

    def count(self, kind: str, key_prefix: str = '') -> int:
        return int(self._op('count', kind=kind, key_prefix=key_prefix))

    def heartbeat(self, kind: str, keys: Iterable[str], ttl: float) -> None:
        self._op('heartbeat', kind=kind, keys=list(keys), ttl=float(ttl))

    def set_value(self, kind: str, key: str, value: str, ttl: float) -> None:
        self._op('set_value', kind=kind, key=key, value=value, ttl=float(ttl))

    def get_value(self, kind: str, key: str):
        return self._op('get_value', kind=kind, key=key)

    def set_value_nx(self, kind: str, key: str, value: str, ttl: float) -> bool:
        return bool(self._op('set_value_nx', kind=kind, key=key, value=value, ttl=float(ttl)))

    def delete_value(self, kind: str, key: str) -> None:
        self._op('delete_value', kind=kind, key=key)

    def live_keys(self, kind: str, key_prefix: str = '') -> List[str]:
        return list(self._op('live_keys', kind=kind, key_prefix=key_prefix))


class RedisRuntimeStateStore:
    """Redis-backed lease store using native EX leases and ZSET cap sets."""

    _KEY_NS = 'tofu:rts'
    _RETRY_MIN = 0.5
    _RETRY_MAX = 30.0
    _WARN_INTERVAL = 30.0

    def __init__(self, *, fail_open: bool = True, redis_url: str = '') -> None:
        self._available = False
        self._client = None
        self._lock = threading.Lock()
        self._next_retry_at = 0.0
        self._retry_delay = self._RETRY_MIN
        self._last_warn_at = 0.0
        self._last_error = ''
        self._fail_open = bool(fail_open)
        self._redis_url = str(redis_url or '').strip()

    def _new_client(self):
        import redis
        url = self._redis_url or os.environ.get('TOFU_REDIS_URL') or 'redis://127.0.0.1:6379/0'
        return redis.Redis.from_url(url, socket_connect_timeout=1.0, socket_timeout=1.0,
                                    health_check_interval=15, decode_responses=True)

    def _close_client(self, client) -> None:
        if client is None:
            return
        try:
            close = getattr(client, 'close', None)
            if callable(close):
                close()
            elif getattr(client, 'connection_pool', None) is not None:
                client.connection_pool.disconnect()
        except Exception as e:
            logger.debug('[RuntimeStateStore] redis client close failed: %s', e)

    def _schedule_retry_locked(self, error, operation: str) -> None:
        step = _rust_call('runtime.state_store.redis_backoff_step', {
            'now': time.monotonic(), 'retry_delay': self._retry_delay,
            'retry_min': self._RETRY_MIN, 'retry_max': self._RETRY_MAX,
            'last_warn_at': self._last_warn_at, 'warn_interval': self._WARN_INTERVAL,
            'operation': operation, 'error': str(error),
        })
        self._next_retry_at, self._retry_delay = step['next_retry_at'], step['retry_delay']
        self._available, self._last_error, self._last_warn_at = False, step['last_error'], step['last_warn_at']
        if step['should_warn']:
            logger.warning('[RuntimeStateStore] redis %s failed (%s) — failing open; '
                           'automatic reconnect in %.1fs', operation, error, step['reconnect_in'])

    def _command_failed(self, error, operation: str) -> None:
        with self._lock:
            old, self._client = self._client, None
            self._schedule_retry_locked(error, operation)
        self._close_client(old)

    def _redis(self):
        if self._client is not None:
            return self._client
        if time.monotonic() < self._next_retry_at:
            return None
        with self._lock:
            if self._client is not None or time.monotonic() < self._next_retry_at:
                return self._client
            client = None
            try:
                client = self._new_client()
                client.ping()
                recovered = bool(self._last_error)
                self._client, self._available = client, True
                self._next_retry_at, self._retry_delay, self._last_error = 0.0, self._RETRY_MIN, ''
                logger.info('[RuntimeStateStore] redis backend %s', 'reconnected' if recovered else 'connected')
                return self._client
            except Exception as e:
                self._schedule_retry_locked(e, 'connect')
                self._close_client(client)
                return None

    def _run(self, operation: str, default, fn):
        r = self._redis()
        if r is None:
            return default
        try:
            return fn(r)
        except Exception as e:
            self._command_failed(e, operation)
            return default

    def health(self) -> dict:
        with self._lock:
            payload = {
                'has_client': self._client is not None, 'available': self._available,
                'next_retry_at': self._next_retry_at, 'now': time.monotonic(),
                'retry_delay': self._retry_delay, 'last_error': self._last_error,
                'fail_open': self._fail_open,
            }
        return _rust_call('runtime.state_store.redis_health', payload)

    def _k(self, kind: str, key: str) -> str:
        return _rust_call('runtime.state_store.redis_format_key', {'ns': self._KEY_NS, 'kind': kind, 'key': key})

    def _zcap_k(self, kind: str, count_prefix: str) -> str:
        return _rust_call('runtime.state_store.redis_format_zcap_key', {
            'ns': self._KEY_NS, 'kind': kind, 'count_prefix': count_prefix,
        })

    def acquire_lease(self, kind: str, key: str, ttl: float) -> bool:
        return self._run('acquire', self._fail_open,
                         lambda r: (r.set(self._k(kind, key), '1', ex=max(1, int(ttl))), True)[1])

    def acquire_slot(self, kind: str, slot_key: str, limit: int, ttl: float, count_prefix: str) -> bool:
        if limit <= 0:
            return self.acquire_lease(kind, slot_key, ttl)
        zk, ttl_i = self._zcap_k(kind, count_prefix), max(1, int(ttl))

        def _exec(r) -> bool:
            from redis.exceptions import WatchError
            for attempt in range(64):
                now = time.time()
                try:
                    with r.pipeline() as p:
                        p.watch(zk)
                        p.zremrangebyscore(zk, 0, now)
                        if p.zscore(zk, slot_key) is None and p.zcount(zk, now, '+inf') >= limit:
                            p.unwatch()
                            return False
                        p.multi()
                        p.zadd(zk, {slot_key: now + ttl_i})
                        p.expire(zk, ttl_i * 2)
                        p.execute()
                        return True
                except WatchError:
                    logger.debug('[RuntimeStateStore] acquire_slot WATCH retry for %s (attempt %d)',
                                 slot_key, attempt)
            logger.warning('[RuntimeStateStore] acquire_slot watch retries exhausted for %s', slot_key)
            return self._fail_open

        return self._run('acquire_slot', self._fail_open, _exec)

    def release_slot(self, kind: str, slot_key: str, count_prefix: str) -> None:
        self._run('release_slot', None, lambda r: r.zrem(self._zcap_k(kind, count_prefix), slot_key))

    def refresh_slots(self, kind: str, slot_keys: Iterable[str], ttl: float, count_prefix: str) -> None:
        keys = list(slot_keys)
        if not keys:
            return
        zk, ttl_i, now = self._zcap_k(kind, count_prefix), max(1, int(ttl)), time.time()

        def _exec(r):
            pipe = r.pipeline()
            pipe.zadd(zk, {key: now + ttl_i for key in keys})
            pipe.expire(zk, ttl_i * 2)
            pipe.execute()

        self._run('refresh_slots', None, _exec)

    def count_slots(self, kind: str, count_prefix: str) -> int:
        def _exec(r):
            zk, now = self._zcap_k(kind, count_prefix), time.time()
            r.zremrangebyscore(zk, 0, now)
            return int(r.zcount(zk, now, '+inf'))
        return self._run('count_slots', 0, _exec)

    def live_slot_members(self, kind: str, count_prefix: str) -> List[str]:
        def _exec(r):
            zk, now = self._zcap_k(kind, count_prefix), time.time()
            r.zremrangebyscore(zk, 0, now)
            return cast(list[str], r.zrangebyscore(zk, now, '+inf'))
        return self._run('live_slot_members', [], _exec)

    def refresh_lease(self, kind: str, key: str, ttl: float) -> bool:
        return self._run('refresh', True, lambda r: (r.set(self._k(kind, key), '1', ex=max(1, int(ttl))), True)[1])

    def release_lease(self, kind: str, key: str) -> None:
        self._run('release', None, lambda r: r.delete(self._k(kind, key)))

    def _scan(self, kind: str, key_prefix: str):
        return self._run('scan', None, lambda r: list(r.scan_iter(match=f'{self._k(kind, key_prefix)}*', count=500)))

    def count(self, kind: str, key_prefix: str = '') -> int:
        keys = self._scan(kind, key_prefix)
        if keys is None:
            return 0
        return int(_rust_call('runtime.state_store.redis_filter_scan_keys',
                              {'ns': self._KEY_NS, 'kind': kind, 'keys': keys})['count'])

    def heartbeat(self, kind: str, keys: Iterable[str], ttl: float) -> None:
        def _exec(r):
            pipe = r.pipeline()
            for key in keys:
                pipe.expire(self._k(kind, key), max(1, int(ttl)))
            pipe.execute()
        self._run('heartbeat', None, _exec)

    def set_value(self, kind: str, key: str, value: str, ttl: float) -> None:
        self._run('set_value', None, lambda r: r.set(self._k(kind, key), value, ex=max(1, int(ttl))))

    def get_value(self, kind: str, key: str):
        return self._run('get_value', None, lambda r: r.get(self._k(kind, key)))

    def set_value_nx(self, kind: str, key: str, value: str, ttl: float) -> bool:
        return self._run('set_value_nx', False,
                         lambda r: bool(r.set(self._k(kind, key), value, ex=max(1, int(ttl)), nx=True)))

    def delete_value(self, kind: str, key: str) -> None:
        self._run('delete_value', None, lambda r: r.delete(self._k(kind, key)))

    def close(self) -> None:
        with self._lock:
            old, self._client, self._available = self._client, None, False
        self._close_client(old)

    def live_keys(self, kind: str, key_prefix: str = '') -> List[str]:
        keys = self._scan(kind, key_prefix)
        if keys is None:
            return []
        return list(_rust_call('runtime.state_store.redis_filter_scan_keys',
                               {'ns': self._KEY_NS, 'kind': kind, 'keys': keys})['live_keys'])


_store_lock = threading.Lock()
_store: InProcRuntimeStateStore | RedisRuntimeStateStore | None = None
_store_backend: str = ''


def get_store() -> InProcRuntimeStateStore | RedisRuntimeStateStore:
    """Return the active runtime-state store, building it lazily."""
    global _store, _store_backend
    from runtime_guards import load_deployment_configuration
    deployment = load_deployment_configuration(
        allow_test_backend_override=(os.environ.get('TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE') == '1'))
    plan = _rust_call('runtime.state_store.select_backend', {
        'deployment_mode': deployment.mode,
        'deployment_redis_url': getattr(deployment, 'redis_url', '') or '',
        'env_backend': os.environ.get('TOFU_RUNTIME_STATE_BACKEND') or '',
    })
    if plan['unknown_backend'] is not None:
        logger.warning('[RuntimeStateStore] unknown backend %r — defaulting to inproc', plan['unknown_backend'])
    desired, cache_key = plan['desired'], plan['cache_key']
    with _store_lock:
        if _store is not None and _store_backend == cache_key:
            return _store
        _store = (RedisRuntimeStateStore(fail_open=plan['fail_open'], redis_url=plan['redis_url'])
                  if desired == 'redis' else InProcRuntimeStateStore())
        _store_backend = cache_key
        logger.info('[RuntimeStateStore] backend=%s admission_failure_policy=%s active', desired, plan['policy'])
    return _store


def reset_for_test() -> None:
    """Force the next ``get_store()`` to rebuild — test-only."""
    global _store, _store_backend
    with _store_lock:
        old, _store, _store_backend = _store, None, ''
    close = getattr(old, 'close', None)
    if callable(close):
        close()


__all__ = ['InProcRuntimeStateStore', 'RedisRuntimeStateStore', 'get_store', 'reset_for_test']
