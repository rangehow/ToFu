"""Outbound configuration and eligible routes (pure-Rust backed)."""

import ipaddress
import os
import socket
import threading
import time
from urllib.parse import urlparse, urlsplit

from lib._core_lib_rust_bridge import call as _rust_call
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = [
    'proxies_for', 'describe_route', 'report_outcome',
    'get_bypass_domains', 'set_bypass_domains', 'sanitize_bypass_domains',
    'get_proxy_config', 'set_proxy_config',
    'register_no_proxy_host', 'register_no_proxy_url',
    'lease_no_proxy_url', 'release_no_proxy_host',
    'async_proxy_for', 'resolve_async_route',
    'SUBSCRIPTION_HOSTS', 'is_subscription_host',
    'sanitize_proxy_pool', 'get_proxy_pool', 'set_proxy_pool',
    'pool_probe_entries', 'pool_note_outcome', 'test_proxy_entry',
    'first_global_proxy_url', 'first_reachable_global_proxy_url',
    'global_proxy_failover_urls',
    'global_egress_route_specs',
    'subscription_route_specs', 'subscription_route_candidates',
    'subscription_route_verdict', 'subscription_route_recovery_delay', 'report_subscription_route',
    'network_route_specs', 'network_route_candidates', 'async_network_route_candidates',
    'report_network_route',
]

_netpath_mod = None
_np_decide_warned = False
_POOL_ATTRIBUTION_UNSET = object()

_NO_PROXY = {'no_proxy': '*'}
_ALWAYS_BYPASS = ('localhost', '127.0.0.1', '0.0.0.0')
_lock = threading.Lock()

_ENV_HTTP_PROXY = os.environ.get('http_proxy') or os.environ.get('HTTP_PROXY', '')
_ENV_HTTPS_PROXY = os.environ.get('https_proxy') or os.environ.get('HTTPS_PROXY', '')
_ENV_NO_PROXY = os.environ.get('no_proxy') or os.environ.get('NO_PROXY', '')
_proxy_config: dict = {}

SUBSCRIPTION_HOSTS = frozenset({
    'api.anthropic.com', 'console.anthropic.com', 'platform.claude.com',
    'claude.ai', 'auth.openai.com', 'auth0.openai.com', 'chatgpt.com',
    'api.openai.com',
})

_SCOPE_GLOBAL = 'global'
_SCOPE_SUBSCRIPTION = 'subscription'
_POOL_SCOPES = (_SCOPE_GLOBAL, _SCOPE_SUBSCRIPTION)
_POOL_MAX = 16
_POOL_FAIL_THRESHOLD = 2
_POOL_COOLDOWN_S = 60.0
_CRED_CACHE_TTL_S = 60.0
_BYPASS_MAX = 128
_DEFAULT_REACH_PROBE_URL = 'https://pypi.org/simple/'
_REACH_PROBE_TTL_S = 60.0

_pool_lock = threading.Lock()
_proxy_pool: list = []
_pool_health: dict = {}
_pool_choice: dict = {}
_cred_cache: dict = {}
_reach_probe_cache: dict = {}
_topology_lock = threading.Lock()
_proxy_topology_epoch = 0

_env_domains: tuple = tuple(
    d.strip() for d in os.environ.get('PROXY_BYPASS_DOMAINS', '').split(',') if d.strip()
)
_settings_domains: tuple = ()
_bypass_domains: tuple = _env_domains
_registered_hosts: set = set()
_host_leases: dict[str, int] = {}
_lease_env_tokens: set[str] = set()


def _np():
    global _netpath_mod
    if _netpath_mod is None:
        try:
            from lib import netpath as _m
            _netpath_mod = _m
        except Exception as e:
            logger.debug('[Proxy] netpath unavailable — adaptive path selection off: %s', e)
            _netpath_mod = False
    return _netpath_mod or None


def report_outcome(url: str, ok: bool, latency_ms=None, *,
                   pool_id=_POOL_ATTRIBUTION_UNSET) -> None:
    np = _np()
    if np is not None:
        try:
            np.report_outcome(url, ok, latency_ms)
        except Exception as e:
            logger.debug('[Proxy] netpath.report_outcome failed for %s: %s', url, e)
    try:
        host = (urlparse(url).hostname or '').lower()
        if pool_id is _POOL_ATTRIBUTION_UNSET:
            with _pool_lock:
                pid = _pool_choice.get(host) if host else None
        else:
            pid = str(pool_id or '')
        if pid:
            pool_note_outcome(pid, ok, latency_ms)
    except Exception as e:
        logger.debug('[Proxy] pool outcome attribution failed for %s: %s', url, e)


def get_proxy_config() -> dict:
    return {
        'http_proxy': _proxy_config.get('http_proxy', '') or _ENV_HTTP_PROXY,
        'https_proxy': _proxy_config.get('https_proxy', '') or _ENV_HTTPS_PROXY,
        'no_proxy': os.environ.get('no_proxy', ''),
        'env_http_proxy': _ENV_HTTP_PROXY,
        'env_https_proxy': _ENV_HTTPS_PROXY,
        'env_no_proxy': _ENV_NO_PROXY,
        'configured': bool(_proxy_config),
    }


def _apply_to_env(key: str, value: str):
    if value:
        os.environ[key] = value
        os.environ[key.upper()] = value
    else:
        os.environ.pop(key, None)
        os.environ.pop(key.upper(), None)


def set_proxy_config(http_proxy: str = '', https_proxy: str = ''):
    global _proxy_config
    with _lock:
        prev_effective = (
            _proxy_config.get('http_proxy', '') or _ENV_HTTP_PROXY,
            _proxy_config.get('https_proxy', '') or _ENV_HTTPS_PROXY,
        )
        _proxy_config = {'http_proxy': http_proxy.strip(), 'https_proxy': https_proxy.strip()}
        _apply_to_env('http_proxy', http_proxy.strip() or _ENV_HTTP_PROXY)
        _apply_to_env('https_proxy', https_proxy.strip() or _ENV_HTTPS_PROXY)
        _sync_no_proxy()
        new_effective = (
            _proxy_config.get('http_proxy', '') or _ENV_HTTP_PROXY,
            _proxy_config.get('https_proxy', '') or _ENV_HTTPS_PROXY,
        )
    if new_effective != prev_effective:
        _on_proxy_topology_changed()
    logger.info('[Proxy] Config updated: http=%s https=%s',
                http_proxy.strip() or '(env)', https_proxy.strip() or '(env)')


def is_subscription_host(host: str) -> bool:
    return bool(
        _rust_call('proxy.is_subscription_host', {'host': str(host or '')}, sanitize=True, strict=False)
    )


def _on_proxy_topology_changed() -> None:
    global _proxy_topology_epoch
    with _topology_lock:
        _proxy_topology_epoch += 1
    try:
        from lib.desktop import egress as _eg
        _eg.invalidate_probe_cache()
    except Exception as e:
        logger.debug('[Proxy] egress probe invalidation failed: %s', e)
    try:
        from lib.network_routes import manager as _route_manager
        _route_manager.reset()
    except Exception as e:
        logger.debug('[Proxy] subscription route reset failed: %s', e)
    np = _np()
    if np is not None:
        try:
            np.reset_proxy_stats()
        except Exception as e:
            logger.warning('[Proxy] netpath.reset_proxy_stats failed after proxy topology change: %s', e)


def sanitize_proxy_pool(raw_list):
    res = _rust_call('proxy.sanitize_pool', {'raw_list': raw_list}, sanitize=True, strict=False)
    return res['entries'], res['creds'], res['error']


def get_proxy_pool() -> list:
    with _pool_lock:
        pool = [dict(e) for e in _proxy_pool]
        health = {k: dict(v) for k, v in _pool_health.items()}
    now = time.monotonic()
    out = []
    for e in pool:
        h = health.get(e.get('id')) or {}
        out.append({
            'id': e.get('id', ''), 'name': e.get('name', ''),
            'url': e.get('url', ''), 'scope': e.get('scope', _SCOPE_SUBSCRIPTION),
            'enabled': bool(e.get('enabled', True)),
            'credential_vault': e.get('credential_vault', ''),
            'has_credential': bool(e.get('credential_vault')),
            'health': {
                'fails': int(h.get('fails') or 0),
                'ewma_ms': h.get('ewma_ms'),
                'cooling': bool(h.get('cooldown_until') and now < h['cooldown_until']),
            },
        })
    return out


def set_proxy_pool(entries: list) -> int:
    global _proxy_pool
    clean = []
    for e in entries or []:
        if not isinstance(e, dict) or not e.get('url'):
            logger.warning('[Proxy] pool entry skipped (malformed): %s', str(e)[:120])
            continue
        clean.append(dict(e))
    with _pool_lock:
        _cred_cache.clear()
        if clean == _proxy_pool:
            logger.debug('[Proxy] pool unchanged (%d entries); keeping learned routing state', len(clean))
            return len(clean)
        _proxy_pool = clean
        _pool_health.clear()
        _pool_choice.clear()
    _on_proxy_topology_changed()
    logger.info('[Proxy] pool updated: %d entries (%s)', len(clean),
                ', '.join('%s:%s' % (e.get('id') or '?', e.get('scope')) for e in clean) or 'empty')
    return len(clean)


def _pool_candidates(host: str) -> list:
    with _pool_lock:
        pool = [e for e in _proxy_pool if e.get('enabled')]
    if not pool:
        return []
    if is_subscription_host(host):
        return ([e for e in pool if e.get('scope') == _SCOPE_SUBSCRIPTION]
                + [e for e in pool if e.get('scope') == _SCOPE_GLOBAL])
    return [e for e in pool if e.get('scope') == _SCOPE_GLOBAL]


def _healthy_candidates(entries: list) -> list:
    now = time.monotonic()
    with _pool_lock:
        candidates = []
        for e in entries:
            h = _pool_health.get(e.get('id'))
            if h and h['fails'] >= _POOL_FAIL_THRESHOLD and now < h.get('cooldown_until', 0.0):
                continue
            candidates.append(dict(e))
    return candidates


def _pick_resolved(entries: list):
    for e in _healthy_candidates(entries):
        resolved = _resolve_entry(e)
        if resolved:
            return e, resolved
        pool_note_outcome(e.get('id', ''), False)
    return None, None


def _inject_credential(url: str, credential: str) -> 'str | None':
    return _rust_call(
        'proxy.inject_credential',
        {'url': str(url or ''), 'credential': str(credential or '')},
        sanitize=True,
        strict=False,
    )


def _vault_credential(name: str) -> 'str | None':
    now = time.time()
    with _pool_lock:
        hit = _cred_cache.get(name)
        if hit and now - hit[1] < _CRED_CACHE_TTL_S:
            return hit[0]
    try:
        from lib.credentials_vault import get_entry
        value = get_entry(name)
    except Exception as e:
        logger.warning('[Proxy] vault credential %s unreadable: %s', name, e)
        value = None
    with _pool_lock:
        _cred_cache[name] = (value, now)
    return value


def _resolve_entry(entry: dict) -> 'str | None':
    url = (entry.get('url') or '').strip()
    if not url:
        return None
    cv = entry.get('credential_vault') or ''
    if not cv:
        return url
    cred = _vault_credential(cv)
    return _inject_credential(url, cred) if cred else None


def pool_note_outcome(pid: str, ok: bool, latency_ms=None) -> None:
    if not pid:
        return
    with _pool_lock:
        res = _rust_call(
            'proxy.pool_note_outcome',
            {
                'health': _pool_health.get(pid),
                'ok': bool(ok),
                'latency_ms': float(latency_ms) if latency_ms is not None else None,
                'now_mono': time.monotonic(),
            },
            sanitize=True,
            strict=False,
        )
        _pool_health[pid] = res['health']
        fails = res['health']['fails']
    if res.get('marked_unhealthy'):
        logger.warning('[Proxy] pool entry %s marked unhealthy (%d consecutive failures) — failing over for %ds',
                       pid, fails, int(_POOL_COOLDOWN_S))
    elif res.get('recovered'):
        logger.info('[Proxy] pool entry %s healthy again', pid)


def pool_probe_entries() -> list:
    with _pool_lock:
        enabled = [dict(e) for e in _proxy_pool if e.get('enabled')]
    pool = ([e for e in enabled if e.get('scope') == _SCOPE_SUBSCRIPTION]
            + [e for e in enabled if e.get('scope') == _SCOPE_GLOBAL])
    out = []
    for e in pool:
        resolved = _resolve_entry(e)
        if resolved:
            out.append((e['id'], resolved))
        else:
            logger.warning('[Proxy] subscription pool entry %s skipped in probe — credential unresolvable', e.get('id'))
    return out


def global_egress_route_specs(url: str, *, include_bypassed: bool = False,
                              include_credentialed: bool = False, limit: int | None = None) -> list:
    routes = network_route_specs(
        url, scope=_SCOPE_GLOBAL, include_bypassed=include_bypassed,
        include_credentialed=include_credentialed)
    return routes if limit is None else routes[:1 + max(0, int(limit))]


def subscription_route_specs(url: str) -> list:
    host = (urlparse(url).hostname or '').lower()
    if not is_subscription_host(host):
        return []
    return network_route_specs(url, scope=_SCOPE_SUBSCRIPTION)


def network_topology_epoch() -> int:
    with _topology_lock:
        return _proxy_topology_epoch


def network_route_specs(url: str, *, scope: str | None = None,
                        include_bypassed: bool = False,
                        include_credentialed: bool = True) -> list:
    from lib.network_routes import Route
    from requests.utils import get_environ_proxies, should_bypass_proxies

    parsed = urlsplit(url)
    host = (parsed.hostname or '').lower()
    if not host:
        return []
    if scope not in (None, _SCOPE_GLOBAL, _SCOPE_SUBSCRIPTION):
        raise ValueError('unknown network scope')
    direct = Route('direct', 'direct', 'direct')
    local = host in _ALWAYS_BYPASS or host == '::1'
    try:
        address = ipaddress.ip_address(host)
        local = local or address.is_loopback or address.is_link_local
    except ValueError:
        pass
    if local or (not include_bypassed and (
            _is_registered_bypass(host)
            or _host_matches_bypass(host, _bypass_domains)
            or should_bypass_proxies(url, no_proxy=None))):
        return [direct]

    subscription = scope == _SCOPE_SUBSCRIPTION or (scope is None and is_subscription_host(host))
    with _pool_lock:
        enabled = [dict(entry) for entry in _proxy_pool if entry.get('enabled')]
    scoped = ([entry for entry in enabled if entry.get('scope') == _SCOPE_SUBSCRIPTION] if subscription else [])
    scoped += [entry for entry in enabled if entry.get('scope') == _SCOPE_GLOBAL]
    with _topology_lock:
        epoch = _proxy_topology_epoch
    routes, seen = [direct], set()
    for entry in scoped:
        if not include_credentialed and entry.get('credential_vault'):
            continue
        resolved = _resolve_entry(entry)
        if not resolved or resolved in seen:
            continue
        seen.add(resolved)
        pid = str(entry.get('id') or '')
        routes.append(Route(f'pool:{pid}:g{epoch}', 'proxy ' + pid, 'proxy',
                            priority=len(routes), proxy_url=resolved, pool_id=pid))
    if include_bypassed:
        from urllib.request import getproxies
        env = getproxies()
    else:
        env = get_environ_proxies(url)
    scheme = 'https' if parsed.scheme == 'wss' else 'http' if parsed.scheme == 'ws' else parsed.scheme
    configured = get_proxy_config()
    if scheme == 'ssh':
        scheme = 'https'
    effective = env.get(scheme) or env.get('all') or configured.get(scheme + '_proxy') or ''
    if not include_credentialed and effective and urlsplit(effective).username is not None:
        effective = ''
    if effective and effective not in seen:
        routes.append(Route(f'env:g{epoch}', 'environment proxy', 'proxy',
                            priority=len(routes), proxy_url=effective))
    try:
        from lib.http_transport import local_proxy
        extra = local_proxy.fallback_route(url, priority=len(routes))
    except Exception as error:
        logger.debug('[Proxy] machine egress route unavailable: %s', error)
        extra = None
    if extra is not None and extra.proxy_url not in seen:
        routes.append(extra)
    return routes


def network_route_candidates(url: str, *, scope: str | None = None,
                             wait_timeout: float | None = None, cancelled=None,
                             force_probe: bool = False) -> list:
    from lib.network_routes import manager
    routes = network_route_specs(url, scope=scope)
    if len(routes) == 1 and routes[0].mode == 'direct':
        return routes
    subscription = scope == _SCOPE_SUBSCRIPTION or (
        scope is None and is_subscription_host((urlsplit(url).hostname or '').lower()))
    if subscription and os.environ.get('TOFU_SUBSCRIPTION_TRUST_CONFIGURED_PROXY', '').lower() in ('1', 'true', 'yes'):
        configured = [route for route in routes if route.mode != 'direct']
        if configured:
            return configured
    kwargs = {'cancelled': cancelled, 'force_probe': force_probe}
    if wait_timeout is not None:
        kwargs['wait_timeout'] = wait_timeout
    return manager.candidates(url, routes, **kwargs)


def report_network_route(url: str, route, ok: bool, latency_ms=None, *,
                         failure_kind: str = 'network_fail') -> None:
    if route.route_id.startswith('explicit:'):
        return
    from lib.network_routes import manager
    manager.report(url, route, ok, latency_ms, failure_kind)


async def async_network_route_candidates(url: str, **kwargs) -> list:
    import asyncio
    stopped = threading.Event()
    caller_cancelled = kwargs.pop('cancelled', None)
    def cancelled():
        return stopped.is_set() or bool(caller_cancelled and caller_cancelled())
    waiting = asyncio.create_task(asyncio.to_thread(
        network_route_candidates, url, cancelled=cancelled, **kwargs))
    try:
        return await asyncio.shield(waiting)
    except asyncio.CancelledError:
        stopped.set()
        while not waiting.done():
            try:
                await asyncio.shield(waiting)
            except asyncio.CancelledError:
                continue
            except Exception as error:
                logger.debug('Bounded network route wait failed; returning the routes found: %s', error)
                break
        if not waiting.cancelled():
            waiting.exception()
        raise


def subscription_route_candidates(url: str, *, wait_timeout: float = 5.5,
                                  force_probe: bool = False, cancelled=None) -> list:
    if not is_subscription_host((urlparse(url).hostname or '').lower()):
        return []
    return network_route_candidates(url, scope=_SCOPE_SUBSCRIPTION,
                                    wait_timeout=wait_timeout, force_probe=force_probe,
                                    cancelled=cancelled)


def subscription_route_verdict(url: str) -> str:
    from lib.network_routes import manager
    return manager.verdict(url, subscription_route_specs(url))


def subscription_route_recovery_delay(url: str) -> float | None:
    from lib.network_routes import manager
    return manager.recovery_delay(url, subscription_route_specs(url))


def report_subscription_route(url: str, route, ok: bool,
                              latency_ms=None, failure_kind: str = 'network_fail') -> None:
    from lib.network_routes import manager
    manager.report(url, route, ok, latency_ms, failure_kind)


def _cached_subscription_route(url: str):
    from lib.network_routes import manager
    routes = subscription_route_specs(url)
    cached = manager.cached_candidates(url, routes)
    return cached[0] if cached else None


def first_global_proxy_url() -> str:
    with _pool_lock:
        pool = [dict(e) for e in _proxy_pool if e.get('enabled') and e.get('scope') == _SCOPE_GLOBAL]
    _pick, resolved = _pick_resolved(pool)
    return resolved or ''


def global_proxy_failover_urls(limit: int = 4) -> list:
    with _pool_lock:
        pool = [dict(e) for e in _proxy_pool if e.get('enabled') and e.get('scope') == _SCOPE_GLOBAL]
    urls = []
    for e in _healthy_candidates(pool):
        resolved = _resolve_entry(e)
        if resolved and resolved not in urls:
            urls.append(resolved)
            if len(urls) >= limit:
                break
    return urls


def _tcp_reachable(url: str, timeout: float) -> bool:
    try:
        parts = urlsplit(url)
        host = parts.hostname or ''
        if not host:
            return False
        port = parts.port or (443 if parts.scheme == 'https' else 80)
    except ValueError as e:
        logger.debug('[Proxy] TCP probe: unparseable proxy URL: %s', e)
        return False
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except OSError as e:
        logger.debug('[Proxy] TCP probe %s:%s refused: %s', host, port, e)
        return False


def _scrub_secret(text: str, *secrets: str) -> str:
    return str(
        _rust_call(
            'proxy.scrub_secret',
            {'text': str(text), 'secrets': [str(s) for s in secrets if s]},
            sanitize=True,
            strict=False,
        )
    )


def _http_probe_ok(url: str, probe_url: str, timeout: float) -> bool:
    hostport = '?'
    secrets = [url]
    try:
        parts = urlsplit(url)
        hostport = f'{parts.hostname}:{parts.port or 80}'
        if parts.password:
            secrets.append(parts.password)
    except ValueError:
        pass
    try:
        import requests
        resp = requests.get(
            probe_url, proxies={'http': url, 'https': url},
            timeout=(min(1.5, timeout), timeout), allow_redirects=False, stream=True)
        resp.close()
        return True
    except Exception as e:
        logger.debug('[Proxy] reach probe via %s failed: %s: %s',
                     hostport, type(e).__name__, _scrub_secret(str(e)[:160], *secrets))
        return False


def first_reachable_global_proxy_url(probe_url: str = '', timeout: float = 3.0) -> str:
    probe = probe_url or os.environ.get('TOFU_PROXY_REACH_PROBE_URL') or _DEFAULT_REACH_PROBE_URL
    with _pool_lock:
        pool = [dict(e) for e in _proxy_pool if e.get('enabled') and e.get('scope') == _SCOPE_GLOBAL]
    for e in _healthy_candidates(pool):
        resolved = _resolve_entry(e)
        if not resolved or not _tcp_reachable(resolved, min(0.8, timeout)):
            continue
        with _pool_lock:
            passed_at = float(_reach_probe_cache.get(resolved) or 0.0)
        if time.monotonic() - passed_at < _REACH_PROBE_TTL_S:
            return resolved
        if _http_probe_ok(resolved, probe, timeout):
            with _pool_lock:
                _reach_probe_cache[resolved] = time.monotonic()
            return resolved
    return ''


def test_proxy_entry(entry: dict, credential: 'str | None' = None) -> dict:
    if credential is not None and credential:
        resolved = _inject_credential(entry.get('url') or '', credential)
    else:
        resolved = _resolve_entry(entry)
        credential = ''
    if not resolved:
        return {'ok': False, 'results': [], 'error': 'proxy credential could not be resolved'}
    secret_bits = [resolved]
    if '@' in resolved:
        secret_bits.append(resolved.split('://', 1)[1].split('@', 1)[0])
    if credential:
        secret_bits.append(credential)
    targets = (
        ('https://auth.openai.com/oauth/token', 'OpenAI Auth'),
        ('https://api.anthropic.com/v1/messages', 'Anthropic API'),
    )
    import requests
    results = []
    for url, label in targets:
        t0 = time.monotonic()
        try:
            resp = requests.post(url, json={}, timeout=(5, 8),
                                 proxies={'http': resolved, 'https': resolved})
            latency = (time.monotonic() - t0) * 1000.0
            resp.close()
            results.append({
                'target': url, 'label': label, 'status': resp.status_code,
                'latency_ms': round(latency),
                'verdict': ('proxy_auth' if resp.status_code == 407
                            else 'geo_blocked' if resp.status_code == 403 else 'ok'),
            })
        except Exception as e:
            latency = (time.monotonic() - t0) * 1000.0
            results.append({
                'target': url, 'label': label, 'status': 0, 'latency_ms': round(latency),
                'verdict': 'proxy_auth' if '407' in str(e) else 'network_fail',
                'error': _scrub_secret(str(e), *secret_bits)[:200],
            })
    return {'ok': any(r['verdict'] == 'ok' for r in results), 'results': results}


def _host_matches_bypass(host: str, patterns) -> bool:
    if not patterns:
        return False
    return bool(
        _rust_call(
            'proxy.host_matches_bypass',
            {'host': str(host or ''), 'patterns': list(patterns)},
            sanitize=True,
            strict=False,
        )
    )


def sanitize_bypass_domains(raw_list):
    res = _rust_call(
        'proxy.sanitize_bypass_domains',
        {'raw_list': raw_list},
        sanitize=True,
        strict=False,
    )
    return res['values'], res['error']


def _rebuild():
    global _bypass_domains
    seen = set()
    merged = []
    for d in _env_domains + _settings_domains:
        dl = d.lower().strip()
        if dl and dl not in seen:
            seen.add(dl)
            merged.append(dl)
    _bypass_domains = tuple(merged)


def _sync_no_proxy():
    parts = []
    seen = set()
    for group in (_ALWAYS_BYPASS, (d.strip() for d in _ENV_NO_PROXY.split(',')), _bypass_domains):
        for d in group:
            if d and d not in seen:
                parts.append(d)
                seen.add(d)
    _apply_to_env('no_proxy', ','.join(parts))


def proxies_for(url: str) -> dict:
    host = (urlparse(url).hostname or '').lower()
    if not host:
        return {}
    if host in _ALWAYS_BYPASS or _is_registered_bypass(host) or _host_matches_bypass(host, _bypass_domains):
        return _NO_PROXY
    if is_subscription_host(host):
        route = _cached_subscription_route(url)
        if route is not None:
            with _pool_lock:
                if route.pool_id:
                    _pool_choice[host] = route.pool_id
                else:
                    _pool_choice.pop(host, None)
            return route.requests_proxies()
    np = _np()
    if np is not None:
        try:
            np.note_url(url)
            if np.decide(host) == 'direct':
                return _NO_PROXY
        except Exception as e:
            global _np_decide_warned
            if not _np_decide_warned:
                _np_decide_warned = True
                logger.warning('[Proxy] netpath decide/note_url failing; requests fall back to proxy without learned direct-pin (first: %s)', e)
    entries = _pool_candidates(host)
    if entries:
        pick, resolved = _pick_resolved(entries)
        if pick is not None:
            with _pool_lock:
                _pool_choice[host] = pick.get('id', '')
            return {'http': resolved, 'https': resolved}
    return {}


def describe_route(url: str, *, proxies=None, async_proxy_url=None,
                   async_resolved: bool = False) -> dict:
    host = (urlparse(url).hostname or '').lower()
    explicit_proxy = ''
    if isinstance(proxies, dict):
        explicit_proxy = '' if proxies.get('no_proxy') else str(proxies.get('https') or proxies.get('http') or '')
    if async_resolved:
        explicit_proxy = str(async_proxy_url or '')
    with _pool_lock:
        pool_id_for_host = str(_pool_choice.get(host) or '') if host else ''
    env_bypassed = False
    if not explicit_proxy and host not in _ALWAYS_BYPASS and not _is_registered_bypass(host) and not _host_matches_bypass(host, _bypass_domains):
        try:
            from requests.utils import should_bypass_proxies
            env_bypassed = bool(should_bypass_proxies(url, no_proxy=None))
        except Exception as error:
            logger.debug('[Proxy] route description bypass check failed for %s: %s', url, error)
    env_proxy_present = bool(
        os.environ.get('https_proxy') or os.environ.get('HTTPS_PROXY')
        or os.environ.get('http_proxy') or os.environ.get('HTTP_PROXY')
    )
    return dict(
        _rust_call(
            'proxy.describe_route',
            {
                'host': host,
                'explicit_proxy': explicit_proxy,
                'pool_id_for_host': pool_id_for_host,
                'always_bypass': host in _ALWAYS_BYPASS,
                'registered_bypass': _is_registered_bypass(host),
                'configured_bypass': _host_matches_bypass(host, _bypass_domains),
                'env_bypassed': env_bypassed,
                'proxies_no_proxy': bool(isinstance(proxies, dict) and proxies.get('no_proxy')),
                'async_resolved': bool(async_resolved),
                'env_proxy_present': env_proxy_present,
            },
            sanitize=True,
            strict=False,
        )
    )


def _async_proxy_from_requests_decision(url: str, proxies: dict) -> 'str | None':
    pf = proxies or {}
    if pf:
        if pf.get('no_proxy'):
            return None
        pooled = pf.get('https') or pf.get('http')
        if pooled:
            return pooled
    try:
        from requests.utils import should_bypass_proxies
        if should_bypass_proxies(url, no_proxy=None):
            return None
    except Exception as e:
        logger.debug('[Proxy] env no_proxy check failed for %s: %s', url, e)
    return (
        os.environ.get('https_proxy') or os.environ.get('HTTPS_PROXY')
        or os.environ.get('http_proxy') or os.environ.get('HTTP_PROXY') or None
    )


def resolve_async_route(url: str) -> tuple['str | None', dict]:
    proxies = proxies_for(url)
    return _async_proxy_from_requests_decision(url, proxies), describe_route(url, proxies=proxies)


def async_proxy_for(url: str) -> 'str | None':
    return resolve_async_route(url)[0]


def register_no_proxy_host(host: str) -> bool:
    if not host:
        return False
    h = host.strip().lower()
    if not h:
        return False
    with _lock:
        if h in _registered_hosts:
            return False
        _registered_hosts.add(h)
        cur = os.environ.get('no_proxy', '')
        if h not in cur.split(','):
            _apply_to_env('no_proxy', (cur + ',' + h) if cur else h)
    logger.info('[Proxy] Registered no-proxy host: %s', h)
    if is_subscription_host(h):
        _on_proxy_topology_changed()
    return True


def register_no_proxy_url(url: str) -> bool:
    if not url:
        return False
    try:
        host = urlparse(url).hostname or ''
    except Exception as e:
        logger.debug('[Proxy] Failed to parse URL %s: %s', url, e)
        return False
    return register_no_proxy_host(host)


def _is_registered_bypass(host: str) -> bool:
    return host in _registered_hosts or host in _host_leases


def lease_no_proxy_url(url: str) -> str:
    try:
        host = (urlparse(url).hostname or '').lower()
    except ValueError as e:
        logger.debug('[Proxy] Failed to parse URL %s: %s', url, e)
        return ''
    if not host:
        return ''
    with _lock:
        first = host not in _host_leases
        _host_leases[host] = _host_leases.get(host, 0) + 1
        if first and host not in _registered_hosts:
            current = os.environ.get('no_proxy', '')
            if host not in current.split(','):
                _apply_to_env('no_proxy', f'{current},{host}' if current else host)
                _lease_env_tokens.add(host)
    if first and is_subscription_host(host):
        _on_proxy_topology_changed()
    return host


def release_no_proxy_host(host: str) -> None:
    with _lock:
        held = _host_leases.get(host, 0)
        if not held:
            return
        if held > 1:
            _host_leases[host] = held - 1
            return
        del _host_leases[host]
        if host in _lease_env_tokens:
            _lease_env_tokens.discard(host)
            tokens = os.environ.get('no_proxy', '').split(',')
            if host not in _registered_hosts and host in tokens:
                _apply_to_env('no_proxy', ','.join(t for t in tokens if t != host))
    if is_subscription_host(host):
        _on_proxy_topology_changed()


def get_bypass_domains() -> list:
    return list(_settings_domains)


def set_bypass_domains(domains: list):
    global _settings_domains
    clean, err = sanitize_bypass_domains(domains)
    if err:
        logger.warning('[Proxy] legacy bypass domains kept without strict normalization: %s', err)
        legacy_values = domains.split(',') if isinstance(domains, str) else (domains or [])
        clean = [str(d).strip().lower() for d in legacy_values if str(d).strip()]
    with _lock:
        unchanged = tuple(clean) == _settings_domains
        _settings_domains = tuple(clean)
        _rebuild()
        _sync_no_proxy()
    if unchanged:
        logger.debug('[Proxy] Bypass domains unchanged; keeping learned routing state')
        return
    if _settings_domains:
        logger.info('[Proxy] Bypass domains updated: %s (no_proxy synced)', ', '.join(_settings_domains))
    else:
        logger.debug('[Proxy] Settings bypass domains cleared')
    _on_proxy_topology_changed()


_rebuild()
_sync_no_proxy()
