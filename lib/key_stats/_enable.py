"""lib/key_stats/_enable.py — Thin Rust-backed enablement and last-resort guard."""

import sys as _sys
from collections.abc import Iterator
from contextlib import contextmanager
from contextvars import ContextVar

from lib.error_envelope import _rust_bridge as _bridge
from lib.key_stats._admission import is_strict_billing_stop_admission
from lib.key_stats._state import (
    _SELECTION_CREDENTIALS, _cache, _ensure_fresh_unlocked, _last_resort_logged,
    _list_siblings, _lock, _observe_store, _pair_key,
)
from lib.log import get_logger

logger = get_logger(__name__)
_FRESH_WITHIN_BATCH: ContextVar[bool] = ContextVar('key_admission_batch_fresh', default=False)


@contextmanager
def key_admission_batch(credentials=None) -> Iterator[None]:
    observed = _observe_store()
    with _lock:
        _ensure_fresh_unlocked(observed)
    token = _FRESH_WITHIN_BATCH.set(True)
    source = None if credentials is None else _SELECTION_CREDENTIALS.set(credentials)
    try:
        yield
    finally:
        if source is not None:
            _SELECTION_CREDENTIALS.reset(source)
        _FRESH_WITHIN_BATCH.reset(token)


def _pkg():
    return _sys.modules.get('lib.key_stats')


def _pair_key_for(provider_id: str, key_name: str) -> str:
    pkg = _pkg()
    return pkg._pair_key(provider_id, key_name) if pkg is not None else _pair_key(provider_id, key_name)


def _subset_unlocked(pks) -> tuple[dict, dict]:
    stats_map, ov_map = _cache['stats'], _cache['overrides']
    return ({k: stats_map[k] for k in pks if k in stats_map},
            {k: ov_map[k] for k in pks if k in ov_map})


def _credential_auto_disabled(entry: dict) -> bool:
    return bool(_bridge.call('ks_credential_auto_disabled', {'entry': entry}))


def _has_explicit_false_override_unlocked(pk: str) -> bool:
    return _cache['overrides'].get(pk) is False


def _raw_enabled_unlocked(pk: str) -> bool:
    stats_sub, ov_sub = _subset_unlocked((pk,))
    return bool(_bridge.call('ks_raw_enabled', {'pk': pk, 'stats': stats_sub, 'overrides': ov_sub}))


def _rank_for_last_resort_unlocked(pk: str) -> tuple:
    return tuple(_bridge.call('ks_rank_last_resort', {'entry': _cache['stats'].get(pk)}))


def _pick_last_resort_unlocked(siblings: list, model: str = ''):
    stats_sub, ov_sub = _subset_unlocked(set(siblings))
    return _bridge.call('ks_pick_last_resort', {
        'siblings': list(siblings), 'model': model, 'stats': stats_sub, 'overrides': ov_sub})


def _is_last_resort_unlocked(pk: str, siblings: list, model: str = '') -> bool:
    stats_sub, ov_sub = _subset_unlocked({pk, *siblings})
    return bool(_bridge.call('ks_is_last_resort', {
        'pk': pk, 'siblings': list(siblings), 'model': model, 'stats': stats_sub, 'overrides': ov_sub}))


def is_key_refused_for_optional_work(
    provider_id: str, key_name: str, model: str = '', *, honor_override: bool = False,
) -> bool:
    if not key_name:
        return False
    pk = _pair_key_for(provider_id, key_name)
    observed = None if _FRESH_WITHIN_BATCH.get() else _observe_store()
    with _lock:
        if observed is not None:
            _ensure_fresh_unlocked(observed)
        return bool(_bridge.call('ks_is_key_refused', {
            'entry': _cache['stats'].get(pk), 'override': _cache['overrides'].get(pk),
            'model': model, 'honor_override': bool(honor_override)}))


def billing_stop_probe_due(provider_id: str, key_name: str) -> bool:
    if not key_name:
        return False
    pk = _pair_key_for(provider_id, key_name)
    observed = None if _FRESH_WITHIN_BATCH.get() else _observe_store()
    with _lock:
        if observed is not None:
            _ensure_fresh_unlocked(observed)
        return bool(_bridge.call('ks_probe_due', {
            'entry': _cache['stats'].get(pk), 'override': _cache['overrides'].get(pk)}))


def is_key_enabled(provider_id: str, key_name: str, model: str = '') -> bool:
    if not key_name:
        return True
    pkg = _pkg()
    pk = _pair_key_for(provider_id, key_name)
    siblings = list((pkg._list_siblings if pkg is not None else _list_siblings)(provider_id))
    observed = None if _FRESH_WITHIN_BATCH.get() else _observe_store()
    strict = is_strict_billing_stop_admission()
    with _lock:
        if observed is not None:
            _ensure_fresh_unlocked(observed)
        stats_sub, ov_sub = _subset_unlocked({pk, *siblings})
        res = _bridge.call('ks_is_key_enabled', {
            'pk': pk, 'model': model, 'strict': strict,
            'siblings': siblings, 'stats': stats_sub, 'overrides': ov_sub})
        if res['promoted_last_resort']:
            key = (_cache['day'], pk)
            if key not in _last_resort_logged:
                _last_resort_logged.add(key)
                logger.info('[KeyStats] Keeping %s enabled as last-resort (all siblings disabled)', pk)
        return bool(res['enabled'])
