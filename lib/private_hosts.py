"""lib/private_hosts.py — Internal-host SSRF allowlist store (pure-Rust backed)."""

from __future__ import annotations

import threading
import time
from typing import Optional

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call
from lib.config_dir import config_path
from lib.error_envelope import BadRequest
from lib.json_store import read_json, update_json_atomic
from lib.log import audit_log, get_logger

logger = get_logger(__name__)

__all__ = [
    'list_hosts', 'enabled_hosts', 'get_host', 'upsert_host',
    'set_enabled', 'delete_host', 'normalize_host',
]

_STORE_PATH = config_path('private_hosts.json')
_STORE_VERSION = 1

_lock = threading.RLock()
_cache: list[dict] = []
_cache_loaded = False


def normalize_host(value: str) -> str:
    """Reduce user input to a bare lowercase hostname; refuse bare IPs."""
    try:
        return str(_rust_call('priv_hosts.normalize', {'value': value}, sanitize=True, strict=False))
    except RustRpcError as exc:
        raise BadRequest(exc.message, field='host') from None


def _ensure_loaded() -> None:
    global _cache_loaded
    if _cache_loaded:
        return
    with _lock:
        if _cache_loaded:
            return
        store = read_json(_STORE_PATH, default=None)
        rows = _rust_call('priv_hosts.sanitize_store', {'store': store}, sanitize=True, strict=False)
        _cache.clear()
        _cache.extend(rows)
        _cache_loaded = True
        logger.info('[PrivHosts] loaded %d host(s) from %s', len(_cache), _STORE_PATH)


def _persist() -> None:
    payload = {'version': _STORE_VERSION, 'hosts': list(_cache)}
    update_json_atomic(_STORE_PATH, lambda _: payload, default=payload)


def list_hosts() -> list[dict]:
    _ensure_loaded()
    with _lock:
        rows = [dict(r) for r in _cache]
    rows.sort(key=lambda r: (not r.get('enabled'), r.get('host', '')))
    return rows


def enabled_hosts() -> set[str]:
    _ensure_loaded()
    with _lock:
        return {r['host'] for r in _cache if r.get('enabled') and r.get('host')}


def get_host(host: str) -> Optional[dict]:
    try:
        h = normalize_host(host)
    except ValueError as e:
        logger.debug('[PrivHosts] get_host rejected %r: %s', host, e)
        return None
    _ensure_loaded()
    with _lock:
        for r in _cache:
            if r.get('host') == h:
                return dict(r)
    return None


def upsert_host(host: str, *, label: Optional[str] = None,
                enabled: Optional[bool] = None) -> dict:
    h = normalize_host(host)
    _ensure_loaded()
    with _lock:
        row = next((r for r in _cache if r.get('host') == h), None)
        if row is None:
            row = {'host': h, 'label': h, 'enabled': True, 'updated_at': 0.0}
            _cache.append(row)
        if label is not None:
            row['label'] = str(label).strip()[:80] or h
        if enabled is not None:
            row['enabled'] = bool(enabled)
        row['updated_at'] = time.time()
        _persist()
        snapshot = dict(row)
    audit_log('private_host_upsert', host=h, enabled=snapshot.get('enabled'))
    logger.info('[PrivHosts] upsert host=%s enabled=%s', h, snapshot.get('enabled'))
    return snapshot


def set_enabled(host: str, enabled: bool) -> bool:
    try:
        h = normalize_host(host)
    except ValueError as e:
        logger.debug('[PrivHosts] set_enabled rejected %r: %s', host, e)
        return False
    _ensure_loaded()
    with _lock:
        for r in _cache:
            if r.get('host') == h:
                r['enabled'] = bool(enabled)
                r['updated_at'] = time.time()
                _persist()
                audit_log('private_host_toggle', host=h, enabled=bool(enabled))
                logger.info('[PrivHosts] toggle host=%s enabled=%s', h, bool(enabled))
                return True
    return False


def delete_host(host: str) -> bool:
    try:
        h = normalize_host(host)
    except ValueError as e:
        logger.debug('[PrivHosts] delete rejected %r: %s', host, e)
        return False
    _ensure_loaded()
    with _lock:
        for i, r in enumerate(_cache):
            if r.get('host') == h:
                _cache.pop(i)
                _persist()
                audit_log('private_host_delete', host=h)
                logger.info('[PrivHosts] delete host=%s', h)
                return True
    return False
