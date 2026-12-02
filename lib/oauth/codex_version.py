"""Effective Codex CLI client version resolution.

Pure semver parsing, floor comparison, cache TTL evaluation, version regex
validation, and User-Agent rewriting execute in pure Rust via
``packages/tofu-oauth``. This module owns npm HTTP fetches, disk caching,
and the demand-driven refresh worker thread.
"""

from __future__ import annotations

import atexit
import threading
import time
from threading import Thread

from lib.config_dir import config_path
from lib.json_store import read_json, write_json_atomic
from lib.log import get_logger
from lib.oauth._rust_bridge import call as call_rust

logger = get_logger(__name__)

_NPM_LATEST_URL = 'https://registry.npmjs.org/@openai%2Fcodex/latest'
_FETCH_TIMEOUT_S = 2.5
_CACHE_TTL_S = 24 * 3600
_RETRY_INTERVAL_S = 60

_lock = threading.Lock()
_refresh_lock = threading.Lock()
_publish_lock = threading.Lock()
_lifecycle_lock = threading.Lock()
_draining = threading.Event()
_memo: dict = {}
_worker: Thread | None = None
_generation = 0
_closed = False


def _floor() -> str:
    from lib.oauth.outbound import CODEX_CLIENT_VERSION
    return CODEX_CLIENT_VERSION


def _cache_path() -> str:
    return config_path('oauth', 'codex_client_version.json')


def _parse(version: str) -> tuple:
    return tuple(call_rust('parse_semver_tuple', {'version': str(version)}))


def _fetch_latest_version(*, user_id: str = '') -> str:
    from lib.desktop import egress as _eg

    route = _eg.route_request(_NPM_LATEST_URL, user_id=user_id)
    if route == 'direct':
        from lib.oauth.http import http_get
        response = http_get(_NPM_LATEST_URL, timeout=_FETCH_TIMEOUT_S)
    else:
        response = _eg.egress_http(
            _NPM_LATEST_URL, method='GET', timeout=_FETCH_TIMEOUT_S,
            user_id=user_id, agent_id=route)
    if response.status_code != 200:
        raise RuntimeError(
            'npm latest-version request failed with HTTP '
            f'{response.status_code}')
    version = str((response.json() or {}).get('version') or '').strip()
    if not call_rust('validate_codex_version_string', {'version': version}):
        raise RuntimeError(f'npm latest-version payload invalid: {version!r}')
    return version


def _load_cache(floor: str) -> None:
    """Initialize once under _lock; only local, size-bounded cache I/O."""
    path = _cache_path()
    cached = read_json(path, default={}, max_bytes=4096)
    cached = cached if isinstance(cached, dict) else {}
    evaluated = call_rust('evaluate_codex_version_cache', {
        'cached': cached,
        'floor': floor,
        'now': time.time(),
    }, sanitize=True)
    _memo.update(
        version=evaluated['version'],
        refresh_at=time.monotonic() + float(evaluated['remaining']),
        path=path,
    )


def _refresh_version(generation: int, path: str) -> None:
    try:
        with _lock:
            if (generation != _generation or _closed or _draining.is_set()
                    or _worker is not threading.current_thread()):
                return
        fetched = _fetch_latest_version()
        fetched_at = time.time()
        with _publish_lock:
            with _lock:
                if generation != _generation or _closed or _draining.is_set():
                    return
            try:
                write_json_atomic(path, {
                    'version': fetched,
                    'fetched_at_unix': fetched_at,
                }, mode=0o600)
            except Exception as exc:
                logger.debug('[CodexVersion] cache write failed (%s)',
                             type(exc).__name__)
            with _lock:
                _memo.update(
                    version=call_rust('max_codex_version', {'a': _floor(), 'b': fetched}),
                    refresh_at=time.monotonic() + _CACHE_TTL_S,
                    path=path,
                )
    except Exception as exc:
        with _lock:
            if generation == _generation and not _closed:
                _memo['refresh_at'] = time.monotonic() + _RETRY_INTERVAL_S
        logger.debug('[CodexVersion] latest-version refresh failed (%s)',
                     type(exc).__name__)
    finally:
        with _lock:
            if _worker is threading.current_thread():
                _refresh_lock.release()


def _schedule_refresh(generation: int) -> None:
    global _worker
    if not _refresh_lock.acquire(blocking=False):
        return
    handed_off = False
    worker = None
    try:
        with _lock:
            if (generation != _generation or _closed or _draining.is_set()
                    or (_worker is not None and _worker.is_alive())
                    or time.monotonic() < _memo['refresh_at']):
                return
            worker = Thread(target=_refresh_version,
                            args=(generation, _memo['path']), daemon=True,
                            name='codex-version-refresh')
            _worker = worker
        worker.start()
        handed_off = True
    except Exception as exc:
        with _lock:
            if generation == _generation:
                _memo['refresh_at'] = time.monotonic() + _RETRY_INTERVAL_S
        logger.debug('[CodexVersion] refresh admission failed (%s)',
                     type(exc).__name__)
    finally:
        if not handed_off:
            with _lock:
                if worker is None:
                    _refresh_lock.release()
                elif worker.ident is None:
                    _worker = None
                    _refresh_lock.release()


def codex_client_version() -> str:
    """Return cached/floor immediately; stale metadata refreshes off-thread."""
    floor = _floor()
    with _lock:
        if not _memo and not _closed and not _draining.is_set():
            _load_cache(floor)
        resolved = call_rust('max_codex_version', {
            'a': floor,
            'b': _memo.get('version', floor),
        })
        refresh = (not _closed and not _draining.is_set()
                   and time.monotonic() >= _memo['refresh_at'])
        generation = _generation
    if refresh:
        _schedule_refresh(generation)
    return resolved


def _reset_cache(*, shutdown: bool = False) -> None:
    """Fence late publication, drain the exact worker, then forget local state."""
    global _worker, _generation, _closed
    with _lifecycle_lock:
        with _publish_lock, _lock:
            _generation += 1
            _closed = shutdown
            _draining.set()
        with _refresh_lock:
            with _lock:
                worker = _worker
                _worker = None
            if worker is not None:
                worker.join()
            with _lock:
                _memo.clear()
                _draining.clear()


def codex_user_agent() -> str:
    """The cloaked User-Agent carrying the resolved (not pinned) version."""
    return call_rust('codex_user_agent_for_version', {'version': codex_client_version()})


atexit.register(_reset_cache, shutdown=True)

__all__ = ['codex_client_version', 'codex_user_agent']
