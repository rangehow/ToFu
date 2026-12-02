"""lib/key_stats/_query.py — Thin Rust-backed stats projection and override API."""

import sys as _sys

from lib.error_envelope import _rust_bridge as _bridge
from lib.key_stats._enable import _subset_unlocked
from lib.key_stats._state import (
    _cache, _commit_decision, _ensure_fresh_unlocked, _list_siblings, _lock, _pair_key,
)
from lib.log import get_logger

logger = get_logger(__name__)


def _siblings_for(provider_id: str) -> list:
    pkg = _sys.modules.get('lib.key_stats')
    return list((pkg._list_siblings if pkg is not None else _list_siblings)(provider_id))


def get_today_stats(provider_id: str, key_name: str) -> dict:
    pk = _pair_key(provider_id, key_name)
    siblings = _siblings_for(provider_id)
    with _lock:
        _ensure_fresh_unlocked()
        stats_sub, ov_sub = _subset_unlocked({pk, *siblings})
        return _bridge.call('ks_project_today_stats', {
            'pk': pk, 'day': _cache['day'], 'siblings': siblings,
            'stats': stats_sub, 'overrides': ov_sub})


def get_all_stats() -> dict:
    provider_ids: set[str] = set()
    with _lock:
        _ensure_fresh_unlocked()
        for pk in (*_cache['stats'], *_cache['overrides']):
            if '::' in pk:
                provider_ids.add(pk.split('::', 1)[0])
    siblings_by_provider = {pid: _siblings_for(pid) for pid in provider_ids}
    with _lock:
        _ensure_fresh_unlocked()
        return _bridge.call('ks_project_all_stats', {
            'day': _cache['day'], 'stats': _cache['stats'],
            'overrides': _cache['overrides'], 'siblings_by_provider': siblings_by_provider})


def set_key_override(provider_id: str, key_name: str, enabled: bool) -> dict:
    pk = _pair_key(provider_id, key_name)
    _commit_decision({'op': 'set_override', 'pk': pk, 'enabled': bool(enabled)}, day_scoped=False)
    with _lock:
        day = _cache['day']
    logger.info('[KeyStats] User override %s=%s (day=%s)', pk, bool(enabled), day)
    return get_today_stats(provider_id, key_name)


def clear_key_override(provider_id: str, key_name: str) -> dict:
    pk = _pair_key(provider_id, key_name)
    with _lock:
        had_override = pk in _cache['overrides']
    _commit_decision({'op': 'clear_override', 'pk': pk}, day_scoped=False)
    if had_override:
        with _lock:
            day = _cache['day']
        logger.info('[KeyStats] Cleared override for %s (day=%s)', pk, day)
    return get_today_stats(provider_id, key_name)
