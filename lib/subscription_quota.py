"""Capture subscription quota snapshots exposed by Codex responses (pure-Rust backed)."""

from __future__ import annotations

import copy
import threading
import time
from collections.abc import Mapping
from typing import Any

from lib._core_lib_rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.ttl_cache import TTLCache

USAGE_QUOTA_KEY = '_subscription_quota'
logger = get_logger(__name__)

_MAX_QUOTA_IDENTITIES = 256
_MAX_CACHE_KEY_CHARS = 256
_latest_snapshots = TTLCache(
    ttl=0,
    max_size=_MAX_QUOTA_IDENTITIES,
    name='subscription_quota',
)
_quota_update_lock = threading.Lock()


def _normalize_cache_key(value: object) -> str:
    return str(_rust_call('quota.normalize_cache_key', {'value': value}, sanitize=True, strict=False))


def _add_observed_deltas(snapshot: dict, previous: dict | None) -> None:
    if not isinstance(previous, dict):
        return
    updated = _rust_call(
        'quota.add_observed_deltas',
        {'snapshot': snapshot, 'previous': previous},
        sanitize=True,
        strict=False,
    )
    if isinstance(updated, dict):
        snapshot.clear()
        snapshot.update(updated)


def parse_codex_usage_payload(
    payload: Any, *, now: float | None = None,
) -> dict[str, Any] | None:
    """Project the wham ``/usage`` control-plane payload into a snapshot."""
    if not isinstance(payload, dict):
        return None
    current = int(time.time() if now is None else now)
    return _rust_call(
        'quota.parse_codex_usage_payload',
        {'payload': payload, 'now': current},
        sanitize=True,
        strict=False,
    )


def record_codex_usage_snapshot(
    payload: Any, *, now: float | None = None,
    cache_key: str = 'oauth_codex',
) -> dict | None:
    """Cache the wham ``/usage`` quota projection; returns it or ``None``."""
    snapshot = parse_codex_usage_payload(payload, now=now)
    if snapshot is None:
        return None
    cache_key = _normalize_cache_key(cache_key)
    with _quota_update_lock:
        previous = _latest_snapshots.get(cache_key)
        _add_observed_deltas(snapshot, previous)
        _latest_snapshots.set(cache_key, copy.deepcopy(snapshot))
    return snapshot


def codex_rate_limit_event_headers(event: Mapping | None) -> dict[str, str]:
    """Project a WebSocket ``codex.rate_limits`` frame onto the header names."""
    if not isinstance(event, Mapping):
        return {}
    return dict(
        _rust_call(
            'quota.codex_rate_limit_event_headers',
            {'event': dict(event)},
            sanitize=True,
            strict=False,
        )
    )


def parse_codex_quota_headers(
    headers: Mapping | None, *, now: float | None = None,
    source: str = 'response_headers',
) -> dict[str, Any] | None:
    """Return a normalized Codex quota snapshot, or ``None`` when absent."""
    if not headers:
        return None
    try:
        plain = {str(k): str(v) for k, v in headers.items()}
    except (AttributeError, TypeError, ValueError) as exc:
        logger.debug('[SubscriptionQuota] invalid header mapping ignored: %s', exc)
        return None
    current = int(time.time() if now is None else now)
    return _rust_call(
        'quota.parse_codex_quota_headers',
        {'headers': plain, 'now': current, 'source': str(source)},
        sanitize=True,
        strict=False,
    )


def record_codex_quota(
    headers: Mapping | None, usage: dict | None = None, *,
    now: float | None = None, cache_key: str = 'codex',
    source: str = 'response_headers',
) -> dict | None:
    """Attach a response quota snapshot to ``usage`` and update the cache."""
    snapshot = parse_codex_quota_headers(headers, now=now, source=source)
    if snapshot is None:
        return usage
    cache_key = _normalize_cache_key(cache_key)
    with _quota_update_lock:
        previous = _latest_snapshots.get(cache_key)
        _add_observed_deltas(snapshot, previous)
        _latest_snapshots.set(cache_key, copy.deepcopy(snapshot))
    target = usage if isinstance(usage, dict) else {}
    target[USAGE_QUOTA_KEY] = snapshot
    return target


def account_quota_cache_key(provider: str, account_id: str) -> str:
    """One owner/account quota identity shared by readers and routing."""
    return str(
        _rust_call(
            'quota.account_cache_key',
            {'provider': str(provider or ''), 'account_id': str(account_id or '')},
            sanitize=True,
            strict=False,
        )
    )


def record_subscription_quota(snapshot: Mapping[str, Any], *, cache_key: str) -> dict | None:
    """Publish one secret-free quota snapshot for routing and Settings."""
    if not isinstance(snapshot, Mapping):
        return None
    row = copy.deepcopy(dict(snapshot))
    key = _normalize_cache_key(cache_key)
    with _quota_update_lock:
        previous = _latest_snapshots.get(key)
        _add_observed_deltas(row, previous)
        _latest_snapshots.set(key, copy.deepcopy(row))
    return row


def scoped_quota_cache_key(base_scope: str, scoped_account: object) -> str:
    """Per-account quota identity when a bound account generation answered."""
    binding = (scoped_account[0]
               if isinstance(scoped_account, tuple) and scoped_account
               else scoped_account)
    account_id = getattr(binding, 'account_id', '') or ''
    if account_id and base_scope == 'oauth_codex':
        return f'oauth_codex:{account_id}'
    return base_scope


def latest_subscription_quota(provider: str = 'codex', *,
                              now: float | None = None,
                              cache_key: str | None = None) -> dict | None:
    """Return a copy of the process's latest successful quota snapshot."""
    lookup_key = _normalize_cache_key(cache_key or provider)
    cached = _latest_snapshots.get(lookup_key)
    snapshot = copy.deepcopy(cached) if cached else None
    if snapshot is None:
        return None
    captured_at = int(snapshot.get('captured_at') or 0)
    current = int(time.time() if now is None else now)
    snapshot['age_seconds'] = max(0, current - captured_at)
    return snapshot


def clear_subscription_quota(provider: str = 'codex', *,
                             cache_key: str | None = None) -> None:
    """Forget a cached snapshot when its subscription identity logs out."""
    _latest_snapshots.invalidate(_normalize_cache_key(cache_key or provider))


def _reset_subscription_quota_cache_for_tests() -> None:
    _latest_snapshots.clear()


__all__ = [
    'USAGE_QUOTA_KEY',
    'codex_rate_limit_event_headers',
    'parse_codex_quota_headers',
    'parse_codex_usage_payload',
    'record_codex_quota',
    'record_codex_usage_snapshot',
    'account_quota_cache_key',
    'record_subscription_quota',
    'scoped_quota_cache_key',
    'latest_subscription_quota',
    'clear_subscription_quota',
]
