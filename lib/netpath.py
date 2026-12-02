"""lib/netpath.py — Adaptive direct-vs-proxy path selection (pure-Rust backed)."""

from __future__ import annotations

import math
import os
import random
import threading
import time
from copy import deepcopy
from urllib.parse import urlparse

from lib._core_lib_rust_bridge import call as _rust_call
from lib.config_dir import config_path
from lib.json_store import locked_path, read_json, write_json_atomic
from lib.log import get_logger
from lib.network_routes import HEALTH_CACHE_ORIGINS as _MAX_HOSTS
from lib.network_routes import HEALTH_CACHE_TTL_S as _HOST_TTL

logger = get_logger(__name__)

__all__ = [
    'note_url', 'decide', 'report_outcome', 'probe_host',
    'start_prober', 'stop_prober', 'status_summary',
    'reset_proxy_stats', 'reset_for_test',
]

_FAIL_THRESHOLD = 2
_LAT_MARGIN = 0.75
_MIN_SAMPLES = 2
_EWMA_ALPHA = 0.3
_SAVE_THROTTLE = 30
_MAX_LAT_MS = 30_000
_MIN_PROBE_INTERVAL = 30.0
_HARD_MAX_PROBE_INTERVAL = 6 * 3600.0
_MAX_PROBE_FAILURES = 16


def _bounded_probe_interval(value: object, default: float = 180.0) -> float:
    return float(
        _rust_call(
            'netpath.bounded_probe_interval',
            {'value': value, 'default': float(default)},
            sanitize=True,
            strict=False,
        )
    )


def _boot_interval(raw: str, default: float) -> float:
    try:
        s = float(raw)
        if not math.isfinite(s) or s <= 0:
            s = default
    except (ValueError, TypeError):
        s = default
    return min(_HARD_MAX_PROBE_INTERVAL, max(_MIN_PROBE_INTERVAL, s))


_PROBE_INTERVAL = _boot_interval(os.environ.get('TOFU_NETPATH_INTERVAL', '180'), 180.0)
_PROBE_MAX_INTERVAL = max(
    _PROBE_INTERVAL,
    _boot_interval(os.environ.get('TOFU_NETPATH_MAX_INTERVAL', '3600'), 3600.0),
)
try:
    _PROBE_TIMEOUT = float(os.environ.get('TOFU_NETPATH_TIMEOUT', '3'))
    if not math.isfinite(_PROBE_TIMEOUT) or _PROBE_TIMEOUT <= 0:
        _PROBE_TIMEOUT = 3.0
    _PROBE_TIMEOUT = min(30.0, max(0.1, _PROBE_TIMEOUT))
except (ValueError, TypeError) as _e:
    logger.debug('<module>: unparseable/unexpected type (%s)', _e)
    _PROBE_TIMEOUT = 3.0

_STORE_PATH = config_path('netpath.json')
_STORE_VERSION = 1


def _enabled() -> bool:
    return os.environ.get('TOFU_NETPATH', 'on').strip().lower() not in ('0', 'off', 'false', 'no')


_EXEMPT_HOSTNAMES = frozenset({'localhost', 'localhost.localdomain'})


def _is_ip_literal(host: str) -> bool:
    return bool(
        _rust_call('netpath.is_ip_literal', {'host': str(host or '')}, sanitize=True, strict=False)
    )


def _is_exempt_host(host: str) -> bool:
    return bool(
        _rust_call('netpath.is_exempt_host', {'host': str(host or '')}, sanitize=True, strict=False)
    )


def _proxy_url() -> 'str | None':
    return (
        os.environ.get('https_proxy')
        or os.environ.get('HTTPS_PROXY')
        or os.environ.get('http_proxy')
        or os.environ.get('HTTP_PROXY')
        or None
    )


def _new_path() -> dict:
    return {
        'ewma_ms': None, 'samples': 0, 'fails': 0,
        'last_ok': 0.0, 'last_fail': 0.0,
        'last_probe': 0.0, 'probe_failures': 0, 'next_probe': 0.0,
    }


def _new_state(host: str, sample_url: str) -> dict:
    return {
        'host': host, 'sample_url': sample_url, 'last_seen': time.time(),
        'decision': None, 'effective': None, 'decision_since': 0.0,
        'paths': {'direct': _new_path(), 'proxy': _new_path()},
    }


_lock = threading.Lock()
_states: 'dict[str, dict]' = {}
_dirty = False
_generation = 0
_last_save = 0.0

_prober_thread: 'threading.Thread | None' = None
_prober_stop = threading.Event()
_prober_wake = threading.Event()


def note_url(url: str) -> None:
    if not _enabled():
        return
    try:
        parsed = urlparse(url)
        host = (parsed.hostname or '').lower()
        if not host or _is_exempt_host(host):
            return
        origin = '%s://%s/' % (parsed.scheme or 'https', parsed.netloc.split('@')[-1])
    except Exception as _e:
        logger.debug('note url: failed (%s)', _e)
        return
    should_wake_prober = False
    now = time.time()
    with _lock:
        st = _states.get(host)
        if st is None:
            if len(_states) >= _MAX_HOSTS:
                stale = min(_states, key=lambda h: _states[h]['last_seen'])
                _states.pop(stale, None)
            st = _new_state(host, origin)
            _states[host] = st
            should_wake_prober = True
            logger.debug('[Netpath] Tracking host: %s', host)
        elif now - st['last_seen'] >= _HOST_TTL:
            should_wake_prober = True
        st['last_seen'] = now
    if should_wake_prober:
        _prober_wake.set()


def decide(host: str) -> 'str | None':
    if not _enabled():
        return None
    host = (host or '').lower()
    if _is_exempt_host(host):
        return None
    with _lock:
        st = _states.get(host)
        if st is None:
            return None
        eff = st['decision']
        if eff is None:
            eff = 'proxy' if _proxy_url() else 'direct'
        st['effective'] = eff
        return st['decision']


def _apply_state_in_place(st: dict, updated: dict) -> None:
    paths = st.get('paths')
    new_paths = updated.get('paths')
    if isinstance(paths, dict) and isinstance(new_paths, dict):
        for k in list(paths):
            if k not in new_paths:
                del paths[k]
        for k, v in new_paths.items():
            if isinstance(paths.get(k), dict) and isinstance(v, dict):
                paths[k].clear()
                paths[k].update(v)
            else:
                paths[k] = v
        for k in list(st):
            if k != 'paths' and k not in updated:
                del st[k]
        for k, v in updated.items():
            if k != 'paths':
                st[k] = v
    else:
        st.clear()
        st.update(updated)


def _reevaluate(st: dict) -> None:
    res = _rust_call(
        'netpath.reevaluate',
        {'state': st, 'have_proxy': _proxy_url() is not None, 'now': time.time()},
        sanitize=True,
        strict=False,
    )
    _apply_state_in_place(st, res['state'])
    tr = res.get('transition')
    if tr:
        logger.info('[Netpath] %s: path %s → %s (direct=%s proxy=%s)',
                    st['host'], tr[0], tr[1], tr[2], tr[3])


def report_outcome(url: str, ok: bool, latency_ms: 'float | None' = None,
                   *, path: 'str | None' = None) -> None:
    _record_outcome(url, ok, latency_ms, path=path, probe_interval=None)


def _stable_probe_delay(period: float) -> float:
    return max(_bounded_probe_interval(period), _PROBE_MAX_INTERVAL)


def _failed_probe_delay(period: float, consecutive_failures: int) -> float:
    base = _bounded_probe_interval(period)
    exponent = max(0, min(int(consecutive_failures) - 1, _MAX_PROBE_FAILURES - 1))
    return min(_stable_probe_delay(base), base * (2 ** exponent))


def _record_outcome(
    url: str,
    ok: bool,
    latency_ms: 'float | None',
    *,
    path: 'str | None',
    probe_interval: 'float | None',
) -> None:
    if not _enabled():
        return
    global _dirty, _generation
    try:
        host = (urlparse(url).hostname or '').lower()
    except Exception as _e:
        logger.debug('report outcome: failed (%s)', _e)
        return
    if not host:
        return
    now = time.time()
    have_proxy = _proxy_url() is not None
    wake_prober = False
    with _lock:
        st = _states.get(host)
        if st is None:
            return
        res = _rust_call(
            'netpath.record_outcome',
            {
                'state': st,
                'ok': bool(ok),
                'latency_ms': float(latency_ms) if latency_ms is not None else None,
                'path': path,
                'probe_interval': float(probe_interval) if probe_interval is not None else None,
                'have_proxy': have_proxy,
                'now': now,
                'base_probe_interval': float(_PROBE_INTERVAL),
                'probe_max_interval': float(_PROBE_MAX_INTERVAL),
            },
            sanitize=True,
            strict=False,
        )
        _apply_state_in_place(st, res['state'])
        wake_prober = bool(res.get('wake_prober'))
        tr = res.get('transition')
        if tr:
            logger.info('[Netpath] %s: path %s → %s (direct=%s proxy=%s)',
                        st['host'], tr[0], tr[1], tr[2], tr[3])
        _dirty = True
        _generation += 1
    _maybe_save()
    if wake_prober:
        _prober_wake.set()


def _probe_once(url: str, use_proxy: bool) -> 'tuple[bool, float | None]':
    import requests
    if use_proxy:
        proxy = _proxy_url()
        if not proxy:
            return (False, None)
        proxies = {'http': proxy, 'https': proxy}
    else:
        proxies = {'no_proxy': '*'}
    t0 = time.monotonic()
    try:
        resp = requests.get(
            url, timeout=(_PROBE_TIMEOUT, _PROBE_TIMEOUT),
            proxies=proxies, stream=True, allow_redirects=False)
        resp.close()
        return (True, (time.monotonic() - t0) * 1000.0)
    except Exception as _e:
        logger.debug('probe once: failed (%s)', _e)
        return (False, None)


def _probe_path(host: str, path_name: str, period: float) -> None:
    host = (host or '').lower()
    with _lock:
        st = _states.get(host)
        url = st['sample_url'] if st else None
    if not url:
        return
    use_proxy = path_name == 'proxy'
    if use_proxy and not _proxy_url():
        return
    ok, latency_ms = _probe_once(url, use_proxy)
    _record_outcome(url, ok, latency_ms, path=path_name, probe_interval=period)


def probe_host(host: str) -> None:
    for path_name in ('direct', 'proxy'):
        _probe_path(host, path_name, _PROBE_INTERVAL)


def _eligible_probe_paths(now: float) -> list[tuple[str, str]]:
    have_proxy = _proxy_url() is not None
    with _lock:
        due: list[tuple[str, str]] = []
        for host, state in _states.items():
            if now - state['last_seen'] >= _HOST_TTL:
                continue
            for path_name in ('direct', 'proxy'):
                if path_name == 'proxy' and not have_proxy:
                    continue
                if float(state['paths'][path_name].get('next_probe') or 0.0) <= now:
                    due.append((host, path_name))
        return due


def _seconds_until_next_probe(period: float) -> float:
    now = time.time()
    have_proxy = _proxy_url() is not None
    stable_delay = _stable_probe_delay(period)
    with _lock:
        deadlines = [
            float(path_state.get('next_probe') or 0.0)
            for state in _states.values()
            if now - state['last_seen'] < _HOST_TTL
            for path_name, path_state in state['paths'].items()
            if path_name == 'direct' or have_proxy
        ]
    if not deadlines:
        return stable_delay
    return min(stable_delay, max(0.0, min(deadlines) - now))


def _defer_probe_after_internal_error(host: str, path_name: str, period: float) -> None:
    global _dirty, _generation
    with _lock:
        state = _states.get(host)
        if state is None:
            return
        state['paths'][path_name]['next_probe'] = time.time() + _bounded_probe_interval(period)
        _dirty = True
        _generation += 1


def _probe_round(period: 'float | None' = None) -> float:
    bounded_period = _bounded_probe_interval(_PROBE_INTERVAL if period is None else period)
    due_paths = _eligible_probe_paths(time.time())
    previous_host = None
    for host, path_name in due_paths:
        if _prober_stop.is_set():
            return _stable_probe_delay(bounded_period)
        if previous_host is not None and host != previous_host:
            if _prober_stop.wait(random.uniform(0.1, 0.4)):
                return _stable_probe_delay(bounded_period)
        try:
            _probe_path(host, path_name, bounded_period)
        except Exception as e:
            logger.debug('[Netpath] %s probe failed for %s: %s', path_name, host, e)
            _defer_probe_after_internal_error(host, path_name, bounded_period)
        previous_host = host
    _save()
    return _seconds_until_next_probe(bounded_period)


def start_prober(interval: 'float | None' = None) -> bool:
    global _prober_thread
    if not _enabled():
        logger.debug('[Netpath] Disabled via TOFU_NETPATH — prober not started')
        return False
    with _lock:
        if _prober_thread is not None and _prober_thread.is_alive():
            return not _prober_stop.is_set()
        _prober_stop.clear()
        period = _bounded_probe_interval(_PROBE_INTERVAL if interval is None else interval)
        _prober_wake.clear()
        _prober_thread = threading.Thread(
            target=_prober_loop, args=(period,), name='netpath-prober', daemon=True)
        _prober_thread.start()
    logger.info('[Netpath] Prober started (base %.0fs, stable max %.0fs, timeout %.1fs)',
                period, _stable_probe_delay(period), _PROBE_TIMEOUT)
    return True


def _prober_loop(period: float) -> None:
    _prober_wake.wait(10)
    if _prober_stop.is_set():
        return
    while not _prober_stop.is_set():
        _prober_wake.clear()
        try:
            delay = _probe_round(period)
        except Exception as e:
            logger.debug('[Netpath] probe round failed: %s', e)
            delay = period
        if _prober_stop.is_set():
            return
        _prober_wake.wait(max(0.05, delay))


def stop_prober() -> None:
    global _prober_thread
    _prober_stop.set()
    _prober_wake.set()
    t = _prober_thread
    if t is not None and t.is_alive():
        t.join(timeout=max(5.0, min(15.0, (_PROBE_TIMEOUT * 2) + 1.0)))
    with _lock:
        if _prober_thread is t and (t is None or not t.is_alive()):
            _prober_thread = None
    if t is not None and t.is_alive():
        logger.warning('[Netpath] Prober did not stop before the join deadline; retaining its owner and stop signal')
    else:
        _prober_wake.clear()


def _maybe_save() -> None:
    global _last_save
    if time.time() - _last_save >= _SAVE_THROTTLE:
        _save()


def _save() -> None:
    global _dirty, _last_save
    with _lock:
        if not _dirty:
            return
        generation = _generation
        payload = {
            'version': _STORE_VERSION,
            'saved_at': time.time(),
            'hosts': deepcopy(list(_states.values())),
        }
    try:
        with locked_path(_STORE_PATH):
            write_json_atomic(_STORE_PATH, payload, fsync=False, indent=None)
    except Exception as e:
        with _lock:
            _dirty = True
            _last_save = time.time()
        logger.warning('[Netpath] save failed; state remains dirty: %s', e)
        return
    with _lock:
        if _generation == generation:
            _dirty = False
        _last_save = time.time()


def _restored_timestamp(value: object, *, now: float, latest: 'float | None' = None) -> float:
    return float(
        _rust_call(
            'netpath.restored_timestamp',
            {'value': value, 'now': float(now), 'latest': float(latest) if latest is not None else None},
            sanitize=True,
            strict=False,
        )
    )


def _load() -> None:
    global _dirty, _generation
    payload = read_json(_STORE_PATH, default=None)
    if not isinstance(payload, dict) or payload.get('version') != _STORE_VERSION:
        return
    if not payload.get('hosts'):
        return
    now = time.time()
    with _lock:
        loaded = _rust_call(
            'netpath.load_states',
            {
                'payload': payload,
                'existing_hosts': list(_states.keys()),
                'now': now,
                'store_version': _STORE_VERSION,
            },
            sanitize=True,
            strict=False,
        )
        for fresh in loaded:
            _states[fresh['host']] = fresh
        _dirty = False
        _generation = 0
    logger.info('[Netpath] Restored %d host(s) from disk', len(loaded))


def status_summary() -> dict:
    with _lock:
        snap = deepcopy(_states)
    return dict(
        _rust_call(
            'netpath.status_summary',
            {'states': snap, 'enabled': _enabled()},
            sanitize=True,
            strict=False,
        )
    )


def reset_proxy_stats() -> None:
    global _dirty, _generation
    changed = False
    with _lock:
        for st in _states.values():
            old = st['paths']['proxy']
            if old['ewma_ms'] is not None or old['samples'] or old['fails'] or st['decision'] == 'proxy':
                changed = True
            st['paths']['proxy'] = _new_path()
            if st['decision'] == 'proxy':
                st['decision'] = None
        if changed:
            _dirty = True
            _generation += 1
    if changed:
        _save()
    _prober_wake.set()
    logger.info('[Netpath] Proxy stats reset (proxy address changed)')


def reset_for_test() -> None:
    global _dirty, _generation, _last_save
    stop_prober()
    with _lock:
        _states.clear()
        _dirty = False
        _generation = 0
        _last_save = 0.0


_load()
