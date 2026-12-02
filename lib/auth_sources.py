"""lib/auth_sources.py — Per-domain authenticated-fetch source store (pure-Rust backed)."""

from __future__ import annotations

import os
import threading
import time
from typing import Optional
from urllib.parse import urlparse

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call
from lib.config_dir import config_path
from lib.error_envelope import BadRequest
from lib.json_store import read_json, update_json_atomic
from lib.log import audit_log, get_logger
from lib.ttl_cache import TTLCache
from runtime_guards import resolve_resource_budget

logger = get_logger(__name__)

__all__ = [
    'list_sources', 'get_source', 'match_source', 'upsert_source',
    'set_enabled', 'delete_source', 'parse_cookie_header',
    'cookies_from_storage_state', 'cookies_from_fields',
    'source_spec', 'source_fields', 'missing_required_fields',
    'normalize_domain', 'invalidate_cache', 'live_session_status',
    'DEFAULT_SOURCES',
]

_STORE_PATH = config_path('auth_sources.json')
_STORE_VERSION = 1

_lock = threading.RLock()
_cache: list[dict] = []
_cache_loaded = False
_cache_mtime = 0.0

DEFAULT_SOURCES: list[dict] = []
_VALID_IMPORTANCE = ('required', 'recommended', 'optional')
_VALID_STRATEGIES = ('browser_first', 'cookies_replay', 'public')
_LIVE_SESSION_TTL_S = 20.0


def _static_catalog() -> list[dict]:
    try:
        from lib.site_packs import pack_auth_catalog
        projected = pack_auth_catalog()
    except Exception as exc:
        logger.debug('[AuthSources] site-pack catalog unavailable: %s', exc)
        projected = []
    pack_domains = {d['domain'] for d in projected}
    return projected + [d for d in DEFAULT_SOURCES if d['domain'] not in pack_domains]


def normalize_domain(value: str) -> str:
    return str(_rust_call('auth_src.normalize_domain', {'value': value}, sanitize=True, strict=False))


def source_spec(domain: str) -> dict:
    dom = normalize_domain(domain)
    for d in _static_catalog():
        if d['domain'] == dom:
            return d
    _ensure_loaded()
    with _lock:
        for r in _cache:
            if r.get('domain') == dom and (r.get('login_url') or r.get('fields')):
                return {
                    'domain': dom,
                    'label': r.get('label') or dom,
                    'aliases': list(r.get('aliases') or []),
                    'access_strategy': r.get('access_strategy') or 'browser_first',
                    'login_url': r.get('login_url') or '',
                    'fields': [dict(f) for f in (r.get('fields') or [])],
                }
    return {}


def source_fields(domain: str) -> list[dict]:
    fields = source_spec(domain).get('fields') or []
    return [dict(f) for f in fields]


def cookies_from_fields(fields: dict, domain: str) -> list[dict]:
    if not isinstance(fields, dict):
        return []
    return list(
        _rust_call(
            'auth_src.cookies_from_fields',
            {'fields': fields, 'domain': str(domain or '')},
            sanitize=True,
            strict=False,
        )
    )


def missing_required_fields(cookies: list, domain: str, *, fields: Optional[list] = None) -> list[str]:
    effective_fields = fields if fields is not None else source_fields(domain)
    return list(
        _rust_call(
            'auth_src.missing_required_fields',
            {'cookies': list(cookies or ()), 'fields': list(effective_fields or ())},
            sanitize=True,
            strict=False,
        )
    )


def _host_matches(host: str, domain: str) -> bool:
    return bool(
        _rust_call(
            'auth_src.host_matches',
            {'host': str(host or ''), 'domain': str(domain or '')},
            sanitize=True,
            strict=False,
        )
    )


def parse_cookie_header(raw: str, domain: str) -> list[dict]:
    if not raw or not str(raw).strip():
        return []
    return list(
        _rust_call(
            'auth_src.parse_cookie_header',
            {'raw': str(raw), 'domain': str(domain or '')},
            sanitize=True,
            strict=False,
        )
    )


def cookies_from_storage_state(state, domain: Optional[str] = None) -> list[dict]:
    if not isinstance(state, dict):
        return []
    return list(
        _rust_call(
            'auth_src.cookies_from_storage_state',
            {'state': state, 'domain': domain},
            sanitize=True,
            strict=False,
        )
    )


def _store_mtime() -> float:
    try:
        return os.path.getmtime(_STORE_PATH)
    except OSError as e:
        logger.debug('[AuthSrc] store mtime stat failed for %s: %s', _STORE_PATH, e)
        return 0.0


def invalidate_cache() -> None:
    global _cache_loaded, _cache_mtime
    with _lock:
        _cache_loaded = False
        _cache_mtime = 0.0
        _cache.clear()
    logger.debug('[AuthSrc] cache invalidated — next read re-loads from disk')


def _ensure_loaded() -> None:
    global _cache_loaded, _cache_mtime
    mtime = _store_mtime()
    if _cache_loaded and mtime == _cache_mtime:
        return
    with _lock:
        mtime = _store_mtime()
        if _cache_loaded and mtime == _cache_mtime:
            return
        store = read_json(_STORE_PATH, default=None)
        rows: list[dict] = []
        if isinstance(store, dict) and isinstance(store.get('sources'), list):
            rows = [r for r in store['sources'] if isinstance(r, dict) and r.get('domain')]
        known = {r['domain'] for r in rows}
        for d in _static_catalog():
            if d['domain'] not in known:
                rows.append({
                    'domain': d['domain'],
                    'label': d.get('label', d['domain']),
                    'aliases': list(d.get('aliases', [])),
                    'enabled': False,
                    'cookies': [],
                    'proxy': '',
                    'updated_at': 0.0,
                })
        _cache.clear()
        _cache.extend(rows)
        _cache_loaded = True
        _cache_mtime = mtime
        logger.info('[AuthSrc] loaded %d source(s) from %s', len(_cache), _STORE_PATH)


def _persist() -> None:
    global _cache_mtime
    payload = {'version': _STORE_VERSION, 'sources': list(_cache)}
    update_json_atomic(_STORE_PATH, lambda _: payload, default=payload, mode=0o600)
    _cache_mtime = _store_mtime()


def _redact(row: dict) -> dict:
    spec = source_spec(row.get('domain', ''))
    return dict(
        _rust_call(
            'auth_src.redact_row',
            {'row': dict(row), 'spec': dict(spec)},
            sanitize=True,
            strict=False,
        )
    )


def list_sources() -> list[dict]:
    _ensure_loaded()
    with _lock:
        rows = [dict(r) for r in _cache]
    rows.sort(key=lambda r: (not r.get('enabled'), r.get('label', r.get('domain', ''))))
    try:
        from lib.site_knowledge import legacy_candidates
        knowledge_map = legacy_candidates()
    except Exception as e:
        logger.debug('[AuthSrc] site-knowledge map unavailable: %s', e)
        knowledge_map = {}
    projected = [_redact(r) for r in rows]
    for row in projected:
        if row.get('domain') in knowledge_map:
            row['knowledge']['migration_required'] = True
    return projected


def _with_spec(row: dict) -> dict:
    spec = source_spec(row.get('domain', ''))
    return dict(
        _rust_call(
            'auth_src.with_spec',
            {'row': dict(row), 'spec': dict(spec)},
            sanitize=True,
            strict=False,
        )
    )


def get_source(domain: str) -> Optional[dict]:
    dom = normalize_domain(domain)
    if not dom:
        return None
    _ensure_loaded()
    with _lock:
        for r in _cache:
            if r.get('domain') == dom:
                return _with_spec(r)
    return None


def match_source(url: str) -> Optional[dict]:
    try:
        host = urlparse(url).netloc.lower().split(':')[0]
    except Exception as e:
        logger.debug('[AuthSrc] match_source host parse failed for %.80s: %s', url, e)
        return None
    if not host:
        return None
    _ensure_loaded()
    with _lock:
        for r in _cache:
            if not r.get('enabled'):
                continue
            strategy = (
                r.get('access_strategy')
                or source_spec(r.get('domain', '')).get('access_strategy')
                or 'browser_first'
            )
            if strategy == 'public':
                continue
            if not r.get('cookies') and strategy != 'browser_first':
                continue
            domains = [r.get('domain', '')] + list(r.get('aliases', []))
            if any(d and _host_matches(host, d) for d in domains):
                return _with_spec(r)
    return None


def upsert_source(domain: str, *, label: Optional[str] = None,
                  enabled: Optional[bool] = None,
                  cookies: Optional[list] = None,
                  cookie_header: Optional[str] = None,
                  cookie_fields: Optional[dict] = None,
                  proxy: Optional[str] = None,
                  aliases: Optional[list] = None,
                  access_strategy: Optional[str] = None,
                  login_url: Optional[str] = None,
                  fields: Optional[list] = None) -> dict:
    dom = normalize_domain(domain)
    if not dom:
        raise BadRequest('domain is required', field='domain')
    if access_strategy is not None or fields is not None:
        try:
            validated_fields = _rust_call(
                'auth_src.validate_fields',
                {'access_strategy': access_strategy, 'fields': fields},
                sanitize=True,
                strict=False,
            )
        except RustRpcError as exc:
            err_field = 'access_strategy' if 'access_strategy' in exc.message else 'fields'
            raise BadRequest(exc.message, field=err_field) from None
        if fields is not None:
            fields = validated_fields
    if cookie_fields is not None:
        cookies = cookies_from_fields(cookie_fields, dom)
    elif cookie_header is not None:
        cookies = parse_cookie_header(cookie_header, dom)
    if cookies is not None and cookies:
        missing = missing_required_fields(cookies, dom, fields=fields)
        if missing:
            raise BadRequest('missing required cookie(s): ' + ', '.join(missing), field='cookies')

    _ensure_loaded()
    with _lock:
        row = next((r for r in _cache if r.get('domain') == dom), None)
        if row is None:
            row = {'domain': dom, 'label': dom, 'aliases': [],
                   'enabled': False, 'cookies': [], 'proxy': '', 'updated_at': 0.0}
            _cache.append(row)
        if label is not None:
            row['label'] = str(label).strip()[:80] or dom
        if aliases is not None:
            row['aliases'] = [normalize_domain(a) for a in aliases if normalize_domain(a)]
        if cookies is not None:
            row['cookies'] = list(cookies)
        if proxy is not None:
            row['proxy'] = str(proxy).strip()
        if access_strategy is not None:
            row['access_strategy'] = access_strategy
        if login_url is not None:
            row['login_url'] = str(login_url).strip()[:2048]
        if fields is not None:
            row['fields'] = list(fields)
        if enabled is not None:
            row['enabled'] = bool(enabled)
        row['updated_at'] = time.time()
        _persist()
        snapshot = dict(row)

    audit_log('auth_source_upsert', domain=dom, enabled=snapshot.get('enabled'),
              cookie_count=len(snapshot.get('cookies') or []), has_proxy=bool(snapshot.get('proxy')))
    logger.info('[AuthSrc] upsert domain=%s enabled=%s cookies=%d proxy=%s',
                dom, snapshot.get('enabled'), len(snapshot.get('cookies') or []), bool(snapshot.get('proxy')))
    return _redact(snapshot)


def set_enabled(domain: str, enabled: bool) -> bool:
    dom = normalize_domain(domain)
    _ensure_loaded()
    with _lock:
        for r in _cache:
            if r.get('domain') == dom:
                r['enabled'] = bool(enabled)
                r['updated_at'] = time.time()
                _persist()
                audit_log('auth_source_toggle', domain=dom, enabled=bool(enabled))
                logger.info('[AuthSrc] toggle domain=%s enabled=%s', dom, bool(enabled))
                return True
    return False


def _live_session_cache_capacity() -> int:
    device_capacity = resolve_resource_budget(
        'TOFU_BROWSER_CLIENT_REGISTRY_CAPACITY',
        minimum=16,
        maximum=8192,
    )
    return max(64, min(8192, device_capacity * 4))


_LIVE_SESSION_CACHE_CAPACITY = _live_session_cache_capacity()
_live_session_cache = TTLCache(
    ttl=_LIVE_SESSION_TTL_S,
    max_size=_LIVE_SESSION_CACHE_CAPACITY,
    name='auth_live_session',
)


def live_session_status(
    domain: str,
    *,
    owner_user_id: int | str,
    client_id: str = '',
    refresh: bool = False,
) -> dict:
    dom = normalize_domain(domain)
    owner_user_id = str(owner_user_id or '').strip()
    if not owner_user_id.isdigit() or int(owner_user_id) < 1:
        raise ValueError('owner_user_id must be a positive integer')
    if not dom:
        return {'extension': False, 'live_session': False, 'matched': [], 'missing_required': []}
    client_id = str(client_id or '').strip()
    if not client_id:
        try:
            from lib.browser.queue import get_connected_clients
            clients = get_connected_clients(owner_user_id=owner_user_id)
            if clients:
                client_id = str(max(clients, key=lambda row: row.get('last_poll', 0)).get('client_id') or '')
        except Exception as exc:
            logger.debug('[AuthSrc] browser selection failed: %s', exc)
    cache_key = (owner_user_id, client_id, dom)
    if not refresh:
        hit = _live_session_cache.get(cache_key)
        if hit is not None:
            return dict(hit)
    out = {'extension': False, 'live_session': False, 'matched': [], 'missing_required': []}
    try:
        from lib.browser.queue import is_extension_connected, send_browser_command
        if is_extension_connected(client_id, owner_user_id=owner_user_id):
            out['extension'] = True
            res, err = send_browser_command(
                'get_cookies', {'domain': dom}, timeout=10,
                client_id=client_id, owner_user_id=owner_user_id,
            )
            if err:
                logger.info('[AuthSrc] live-session probe failed for %s: %s', dom, str(err)[:120])
            names = {str(c.get('name', '')) for c in (res or []) if isinstance(c, dict)}
            fields = source_fields(dom)
            wanted = [f['name'] for f in fields if f.get('importance') in ('required', 'recommended')]
            matched = [n for n in wanted if n in names]
            out['matched'] = matched
            out['missing_required'] = [
                f['name'] for f in fields if f.get('importance') == 'required' and f['name'] not in names
            ]
            out['live_session'] = bool(matched) if wanted else bool(names)
    except Exception as e:
        logger.debug('[AuthSrc] live-session probe crashed for %s: %s', dom, e)
    _live_session_cache.set(cache_key, dict(out))
    return out


def delete_source(domain: str) -> bool:
    dom = normalize_domain(domain)
    is_default = any(d['domain'] == dom for d in _static_catalog())
    _ensure_loaded()
    with _lock:
        for i, r in enumerate(_cache):
            if r.get('domain') != dom:
                continue
            if is_default:
                spec = source_spec(dom)
                r['enabled'] = False
                r['cookies'] = []
                r['proxy'] = ''
                r['label'] = spec.get('label', dom)
                r['aliases'] = list(spec.get('aliases', []))
                r['access_strategy'] = spec.get('access_strategy') or 'browser_first'
                r['updated_at'] = time.time()
            else:
                _cache.pop(i)
            _persist()
            audit_log('auth_source_delete', domain=dom, reset_default=is_default)
            logger.info('[AuthSrc] delete domain=%s (reset_default=%s)', dom, is_default)
            return True
    return False
