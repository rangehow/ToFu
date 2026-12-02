"""Shared outbound network reachability and route recovery (pure-Rust backed)."""

from __future__ import annotations

from collections import OrderedDict
import concurrent.futures
import random
import threading
import time
from dataclasses import dataclass
from urllib.parse import urlsplit, urlunsplit

from lib._core_lib_rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.observability import InstrumentedThreadPoolExecutor

logger = get_logger(__name__)

__all__ = [
    'Route', 'RouteManager', 'ProbeResult',
    'manager', 'probe_route', 'origin_key', 'is_safe_connect_failure',
    'export_fabric_observations',
]

HEALTH_CACHE_ORIGINS = 64
HEALTH_CACHE_TTL_S = 24 * 3600

_PROBE_CONNECT_TIMEOUT_S = 2.0
_PROBE_READ_TIMEOUT_S = 3.0
_COLD_RACE_TIMEOUT_S = 5.5
_HEALTH_REFRESH_S = 60.0
_NETWORK_BACKOFF_S = (5.0, 15.0, 30.0, 60.0, 120.0)
_POLICY_BACKOFF_S = 300.0
_EWMA_ALPHA = 0.3
_PREFERRED_HYSTERESIS = 1.25
_PROBE_IDLE_REUSE_HINT = 32


@dataclass(frozen=True, repr=False)
class Route:
    route_id: str
    label: str
    mode: str
    priority: int = 0
    proxy_url: str = ''
    pool_id: str = ''

    def requests_proxies(self) -> dict:
        if self.mode == 'direct':
            return {'no_proxy': '*'}
        if self.mode == 'proxy':
            return {'http': self.proxy_url, 'https': self.proxy_url}
        return {}

    def async_proxy_url(self) -> 'str | None':
        if self.mode == 'direct':
            return None
        return self.proxy_url or None


@dataclass(frozen=True)
class ProbeResult:
    verdict: str
    latency_ms: 'float | None' = None
    status_code: int = 0
    quality: int = 1

    @property
    def ok(self) -> bool:
        return self.verdict == 'ok'


def is_safe_connect_failure(error: BaseException) -> bool:
    """Whether retrying another route cannot replay an accepted request."""
    try:
        import requests
        from lib.http_transport.connection_setup import NetworkRoutesExhausted
        if isinstance(error, NetworkRoutesExhausted):
            return True
        if isinstance(error, (requests.exceptions.ReadTimeout,
                              requests.exceptions.ChunkedEncodingError)):
            return False
        if isinstance(error, (requests.exceptions.ConnectTimeout,
                              requests.exceptions.ProxyError)):
            return True
    except Exception as exc:
        logger.debug('[NetworkRoute] requests error types unavailable: %s', type(exc).__name__)
    try:
        from urllib3 import exceptions as urllib3_errors
        from lib.http_transport.connection_setup import TLSConnectionSetupError
        safe_urllib3 = tuple(
            cls for cls in (
                getattr(urllib3_errors, 'ConnectTimeoutError', None),
                getattr(urllib3_errors, 'NewConnectionError', None),
                getattr(urllib3_errors, 'NameResolutionError', None),
                getattr(urllib3_errors, 'ProxyError', None),
                TLSConnectionSetupError,
            ) if cls is not None)
    except Exception as exc:
        logger.debug('[NetworkRoute] urllib3 error types unavailable: %s', type(exc).__name__)
        safe_urllib3 = ()
    seen = set()
    stack = [error]
    while stack:
        current = stack.pop()
        if id(current) in seen:
            continue
        seen.add(id(current))
        if safe_urllib3 and isinstance(current, safe_urllib3):
            return True
        cause = getattr(current, '__cause__', None)
        if isinstance(cause, BaseException):
            stack.append(cause)
        for arg in getattr(current, 'args', ()):
            if isinstance(arg, BaseException):
                stack.append(arg)
    return False


@dataclass
class _Health:
    has_success: bool = False
    consecutive_failures: int = 0
    ewma_ms: 'float | None' = None
    samples: int = 0
    last_success: float = 0.0
    last_failure: float = 0.0
    last_probe: float = 0.0
    circuit_until: float = 0.0
    backoff_step: int = 0
    failure_kind: str = ''
    quality: int = 0
    request_revision: int = 0


def origin_key(url: str) -> str:
    """Credential-free network identity, including scheme and effective port."""
    return str(_rust_call('net_routes.origin_key', {'url': str(url or '')}, sanitize=True, strict=False))


def probe_route(url: str, route: Route) -> ProbeResult:
    """Reach the real endpoint without auth over exactly ``route``."""
    import requests
    from lib.proxy import is_subscription_host

    started = time.monotonic()
    session = requests.Session()
    session.trust_env = route.mode == 'env'
    try:
        parts = urlsplit(url)
        scheme = {'ws': 'http', 'wss': 'https'}.get(parts.scheme, parts.scheme)
        subscription = is_subscription_host((parts.hostname or '').lower())
        host = parts.hostname or ''
        authority = f'[{host}]' if ':' in host else host
        if parts.port:
            authority += f':{parts.port}'
        probe_url = urlunsplit((scheme, authority, parts.path if subscription else '/', '', ''))
        response = session.request(
            'POST' if subscription else 'HEAD',
            probe_url,
            **({'json': {}} if subscription else {}),
            timeout=(_PROBE_CONNECT_TIMEOUT_S, _PROBE_READ_TIMEOUT_S),
            proxies=route.requests_proxies() if route.mode == 'proxy' else None,
            allow_redirects=False,
            stream=True,
        )
        status = int(response.status_code or 0)
        response.close()
        latency = (time.monotonic() - started) * 1000.0
        if status == 403 and subscription:
            return ProbeResult('policy_blocked', latency, status)
        if status == 407:
            return ProbeResult('proxy_auth', latency, status)
        if status <= 0:
            return ProbeResult('network_fail', latency, status)
        return ProbeResult('ok', latency, status)
    except Exception as error:
        logger.debug('[NetworkRoute] probe via %s failed (%s)', route.label, type(error).__name__)
        return ProbeResult('network_fail')
    finally:
        session.close()


class RouteManager:
    """Concurrent probe race plus per-host circuit breaker."""

    def __init__(self, *, probe=probe_route, clock=time.monotonic,
                 jitter=None, max_workers: int = _PROBE_IDLE_REUSE_HINT,
                 target_key=None):
        self._probe = probe
        self._clock = clock
        self._jitter = jitter or (lambda seconds: seconds * random.uniform(0.8, 1.2))
        self._target_key = target_key or self._default_target_key
        self._lock = threading.RLock()
        self._health: dict[tuple[str, str], _Health] = {}
        self._preferred: dict[str, str] = {}
        self._touched: OrderedDict[str, float] = OrderedDict()
        self._inflight: dict[tuple[str, str], concurrent.futures.Future] = {}
        self._generation = 0
        self._max_workers = max_workers
        self._executor: 'concurrent.futures.ThreadPoolExecutor | None' = None
        self._closed = False

    @staticmethod
    def _default_target_key(url: str) -> str:
        return origin_key(url)

    def _host(self, url: str) -> str:
        try:
            return str(self._target_key(url) or '').lower()
        except Exception as error:
            logger.debug('[NetworkRoute] target-key resolver failed (%s)', type(error).__name__)
            return ''

    @staticmethod
    def _dedupe(routes: list[Route]) -> list[Route]:
        seen = set()
        out = []
        for route in routes:
            if route.route_id not in seen:
                seen.add(route.route_id)
                out.append(route)
        return out

    def reset(self) -> None:
        with self._lock:
            self._generation += 1
            futures = list(self._inflight.values())
            self._inflight.clear()
            self._health.clear()
            self._preferred.clear()
            self._touched.clear()
            executor = self._executor
            self._executor = None
        for future in futures:
            future.cancel()
        if executor is not None:
            executor.shutdown(wait=False, cancel_futures=True)

    def close(self) -> None:
        with self._lock:
            if self._closed:
                return
            self._closed = True
            self._generation += 1
            futures = list(self._inflight.values())
            self._inflight.clear()
            self._health.clear()
            self._preferred.clear()
            self._touched.clear()
            executor = self._executor
            self._executor = None
        for future in futures:
            future.cancel()
        if executor is not None:
            executor.shutdown(wait=True, cancel_futures=True)

    def _touch_locked(self, host: str, now: float) -> None:
        self._touched[host] = now
        self._touched.move_to_end(host)
        if (len(self._touched) <= HEALTH_CACHE_ORIGINS
                and now - next(iter(self._touched.values())) < HEALTH_CACHE_TTL_S):
            return
        protected = {target for target, _route in self._inflight}
        for target, touched in list(self._touched.items()):
            if target == host or target in protected:
                continue
            if len(self._touched) <= HEALTH_CACHE_ORIGINS and now - touched < HEALTH_CACHE_TTL_S:
                continue
            del self._touched[target]
            self._preferred.pop(target, None)
            for key in [k for k in self._health if k[0] == target]:
                del self._health[key]

    def _record(self, host: str, route: Route, result: ProbeResult, *,
                source: str = 'request',
                probe_snapshot: 'tuple[int, int] | None' = None) -> None:
        now = self._clock()
        recovered = False
        opened_for = 0.0
        with self._lock:
            if self._closed:
                return
            key = (host, route.route_id)
            state = self._health.get(key)
            if source == 'probe':
                request_revision = state.request_revision if state else 0
                if probe_snapshot != (self._generation, request_revision):
                    return
            self._touch_locked(host, now)
            if state is None:
                state = self._health[key] = _Health()
            if source == 'request':
                state.request_revision += 1
            state.last_probe = now
            if result.ok:
                recovered = state.consecutive_failures > 0
                state.has_success = True
                state.consecutive_failures = 0
                state.circuit_until = 0.0
                if source == 'request':
                    state.backoff_step = 0
                state.failure_kind = ''
                state.last_success = now
                observed_quality = max(0, int(result.quality or 0))
                state.quality = (observed_quality if source == 'probe' or state.quality <= 0
                                 else max(state.quality, observed_quality))
                if result.latency_ms is not None and result.latency_ms > 0:
                    state.samples += 1
                    state.ewma_ms = (float(result.latency_ms) if state.ewma_ms is None
                                     else _EWMA_ALPHA * float(result.latency_ms) + (1.0 - _EWMA_ALPHA) * state.ewma_ms)
            else:
                state.consecutive_failures += 1
                state.last_failure = now
                state.failure_kind = result.verdict or 'network_fail'
                state.has_success = False
                if source == 'request' and state.failure_kind in ('midstream_io', 'midstream_close'):
                    opened_for = 0.0
                elif state.failure_kind in ('policy_blocked', 'proxy_auth'):
                    opened_for = _POLICY_BACKOFF_S
                else:
                    idx = min(state.backoff_step, len(_NETWORK_BACKOFF_S) - 1)
                    opened_for = self._jitter(_NETWORK_BACKOFF_S[idx])
                    state.backoff_step = min(state.backoff_step + 1, len(_NETWORK_BACKOFF_S) - 1)
                state.circuit_until = now + max(0.0, opened_for)
                if self._preferred.get(host) == route.route_id:
                    self._preferred.pop(host, None)
        if result.ok and recovered:
            logger.info('[NetworkRoute] %s via %s recovered', host, route.label)
        elif not result.ok and source == 'probe':
            logger.debug('[NetworkRoute] probe: %s via %s unavailable (%s) — circuit open %.1fs',
                         host, route.label, result.verdict, opened_for)
        elif not result.ok and opened_for == 0.0:
            logger.info('[NetworkRoute] %s via %s response interrupted (%s) — revalidating shared route',
                        host, route.label, result.verdict)
        elif not result.ok:
            logger.warning('[NetworkRoute] %s via %s unavailable (%s) — circuit open %.1fs',
                           host, route.label, result.verdict, opened_for)

    def report(self, url: str, route: Route, ok: bool,
               latency_ms: 'float | None' = None,
               failure_kind: str = 'network_fail') -> None:
        host = self._host(url)
        if not host:
            return
        self._record(host, route, ProbeResult('ok' if ok else failure_kind, latency_ms))

    def _run_probe(self, url: str, host: str, route: Route, snapshot: tuple[int, int]) -> ProbeResult:
        try:
            result = self._probe(url, route)
            if not isinstance(result, ProbeResult):
                result = ProbeResult('network_fail')
        except Exception as error:
            logger.debug('[NetworkRoute] probe worker via %s raised (%s)', route.label, type(error).__name__)
            result = ProbeResult('network_fail')
        self._record(host, route, result, source='probe', probe_snapshot=snapshot)
        return result

    def _probe_done(self, key: tuple[str, str], future: concurrent.futures.Future,
                    executor: concurrent.futures.ThreadPoolExecutor) -> None:
        executor_to_shutdown = None
        with self._lock:
            if self._inflight.get(key) is future:
                self._inflight.pop(key, None)
                if not self._inflight and self._executor is executor:
                    self._executor = None
                    executor_to_shutdown = executor
        if executor_to_shutdown is not None:
            executor_to_shutdown.shutdown(wait=False, cancel_futures=False)

    def _executor_locked(self) -> concurrent.futures.ThreadPoolExecutor:
        if self._closed:
            raise RuntimeError('subscription route manager is closed')
        if self._executor is None:
            self._executor = InstrumentedThreadPoolExecutor(
                max_workers=self._max_workers, metric_pool='subscription-probe',
                thread_name_prefix='subscription-probe')
        return self._executor

    def _ensure_probe(self, url: str, host: str, route: Route):
        key = (host, route.route_id)
        executor_to_shutdown = None
        submission_failed = False
        try:
            with self._lock:
                existing = self._inflight.get(key)
                if existing is not None:
                    return existing
                state = self._health.get(key)
                snapshot = (self._generation, state.request_revision if state else 0)
                executor = self._executor_locked()
                try:
                    future = executor.submit(self._run_probe, url, host, route, snapshot)
                except BaseException:
                    submission_failed = True
                    if not self._inflight and self._executor is executor:
                        self._executor = None
                        executor_to_shutdown = executor
                    raise
                self._inflight[key] = future
        except BaseException as error:
            if executor_to_shutdown is not None:
                executor_to_shutdown.shutdown(wait=False, cancel_futures=True)
            if submission_failed and isinstance(error, Exception):
                future = concurrent.futures.Future()
                future.set_exception(error)
                return future
            raise
        future.add_done_callback(lambda done: self._probe_done(key, done, executor))
        return future

    def _healthy(self, host: str, routes: list[Route], now: float) -> list[Route]:
        with self._lock:
            return [
                route for route in routes
                if ((state := self._health.get((host, route.route_id))) is not None
                    and state.has_success and state.consecutive_failures == 0
                    and now >= state.circuit_until)
            ]

    def _due(self, host: str, route: Route, now: float, *, force: bool = False) -> bool:
        with self._lock:
            if (host, route.route_id) in self._inflight:
                return True
            state = self._health.get((host, route.route_id))
            if force or state is None:
                return True
            if now < state.circuit_until:
                return False
            if state.consecutive_failures:
                return True
            return now - state.last_probe >= _HEALTH_REFRESH_S

    def _rank(self, host: str, routes: list[Route]) -> list[Route]:
        with self._lock:
            route_specs = [{'route_id': r.route_id, 'priority': int(r.priority)} for r in routes]
            health_map = {}
            for r in routes:
                st = self._health.get((host, r.route_id))
                if st is not None:
                    health_map[r.route_id] = {'quality': int(st.quality), 'ewma_ms': st.ewma_ms}
            preferred = self._preferred.get(host, '')
            ranked = _rust_call(
                'net_routes.rank_route_ids',
                {'routes': route_specs, 'health': health_map, 'preferred': preferred},
                sanitize=True,
                strict=False,
            )
            if ranked.get('preferred'):
                self._preferred[host] = ranked['preferred']
            by_id = {r.route_id: r for r in routes}
            return [by_id[rid] for rid in ranked['ordered'] if rid in by_id]

    def candidates(self, url: str, routes: list[Route], *,
                   wait_timeout: float = _COLD_RACE_TIMEOUT_S,
                   force_probe: bool = False, cancelled=None,
                   wait_for_all: bool = False,
                   minimum_quality: 'int | None' = None) -> list[Route]:
        host = self._host(url)
        routes = self._dedupe(routes)
        if not host or not routes:
            return []
        now = self._clock()
        with self._lock:
            self._touch_locked(host, now)
        healthy = self._healthy(host, routes, now)
        futures = [self._ensure_probe(url, host, route)
                   for route in routes if self._due(host, route, now, force=force_probe)]
        if healthy:
            return self._rank(host, healthy)
        pending = set(futures)
        deadline = time.monotonic() + max(0.0, wait_timeout)
        while pending:
            if cancelled is not None and cancelled():
                break
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            wait_slice = min(0.1, remaining) if cancelled is not None else remaining
            done, pending = concurrent.futures.wait(
                pending, timeout=wait_slice, return_when=concurrent.futures.FIRST_COMPLETED)
            if not done:
                if cancelled is not None:
                    continue
                break
            healthy = self._healthy(host, routes, self._clock())
            if healthy:
                if not wait_for_all:
                    return self._rank(host, healthy)
                if minimum_quality is not None:
                    with self._lock:
                        reached_quality = max(
                            (state.quality for route in healthy
                             if (state := self._health.get((host, route.route_id))) is not None),
                            default=0)
                    if reached_quality >= minimum_quality:
                        return self._rank(host, healthy)
        healthy = self._healthy(host, routes, self._clock())
        return self._rank(host, healthy) if healthy else []

    def cached_candidates(self, url: str, routes: list[Route]) -> list[Route]:
        host = self._host(url)
        routes = self._dedupe(routes)
        if not host or not routes:
            return []
        healthy = self._healthy(host, routes, self._clock())
        return self._rank(host, healthy) if healthy else []

    def verdict(self, url: str, routes: list[Route]) -> str:
        host = self._host(url)
        routes = self._dedupe(routes)
        if not host or not routes:
            return 'unknown'
        now = self._clock()
        if self._healthy(host, routes, now):
            return 'ok'
        with self._lock:
            states = [self._health.get((host, route.route_id)) for route in routes]
        if any(state is None for state in states):
            return 'unknown'
        kinds = {state.failure_kind for state in states if state}
        if kinds and kinds <= {'policy_blocked', 'proxy_auth'}:
            return 'geo_blocked'
        return 'network_fail'

    def recovery_delay(self, url: str, routes: list[Route]) -> float | None:
        host = self._host(url)
        routes = self._dedupe(routes)
        now = self._clock()
        if self._healthy(host, routes, now):
            return 0.0
        with self._lock:
            delays = []
            for route in routes:
                state = self._health.get((host, route.route_id))
                if state and state.failure_kind not in ('policy_blocked', 'proxy_auth'):
                    if state.consecutive_failures:
                        delays.append(max(0.05, state.circuit_until - now))
                elif state is None and (host, route.route_id) in self._inflight:
                    delays.append(0.1)
            return min(delays) if delays else None

    def circuit_delay(self, url: str, route: Route) -> float:
        host = self._host(url)
        with self._lock:
            state = self._health.get((host, route.route_id))
            if state is None:
                return 0.0
            return max(0.0, state.circuit_until - self._clock())

    def status(self) -> dict:
        now = self._clock()
        with self._lock:
            routes = {}
            for (host, route_id), state in self._health.items():
                routes.setdefault(host, {})[route_id] = {
                    'healthy': bool(state.has_success and state.consecutive_failures == 0 and now >= state.circuit_until),
                    'ewma_ms': None if state.ewma_ms is None else round(state.ewma_ms, 1),
                    'failures': state.consecutive_failures,
                    'failure_kind': state.failure_kind,
                    'quality': state.quality,
                    'retry_in_s': round(max(0.0, state.circuit_until - now), 1),
                }
            return {'preferred': dict(self._preferred), 'routes': routes}


manager = RouteManager()


def status_summary() -> dict:
    return dict(
        _rust_call(
            'net_routes.status_summary',
            {'status': manager.status()},
            sanitize=True,
            strict=False,
        )
    )


def export_fabric_observations(
    *,
    home_node_id: str = 'home',
    ttl_seconds: float = 300.0,
    route_manager: RouteManager | None = None,
) -> list[dict]:
    rm = route_manager or manager
    now_mono = rm._clock()
    now_wall = time.time()
    rows = []
    with rm._lock:
        for (origin, _route_id), state in rm._health.items():
            if not origin:
                continue
            rows.append({
                'origin': origin,
                'has_success': state.has_success,
                'consecutive_failures': state.consecutive_failures,
                'circuit_until': state.circuit_until,
                'failure_kind': state.failure_kind,
                'last_success': state.last_success,
                'last_failure': state.last_failure,
                'last_probe': state.last_probe,
                'samples': state.samples,
                'request_revision': state.request_revision,
                'ewma_ms': state.ewma_ms,
            })
    return list(
        _rust_call(
            'net_routes.export_fabric_observations',
            {
                'health_rows': rows,
                'home_node_id': str(home_node_id),
                'ttl_seconds': float(ttl_seconds),
                'now_mono': float(now_mono),
                'now_wall': float(now_wall),
            },
            sanitize=True,
            strict=False,
        )
    )
