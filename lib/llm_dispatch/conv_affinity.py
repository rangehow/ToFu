"""lib/llm_dispatch/conv_affinity.py — Conversation-sticky slot routing (Rust-backed)."""

from __future__ import annotations

from collections.abc import MutableMapping
import contextlib
import os
import threading
import time

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = [
    'sticky_routing_enabled',
    'sticky_hold_enabled',
    'sticky_hold_budget_ms',
    'sticky_hold_max_ms',
    'get_conv_affinity',
    'set_conv_affinity',
    'clear_conv_affinity',
    'conv_affinity',
    'get_preferred_key',
    'record_conv_key',
    'conv_affinity_cleared',
    'isolated_conv_affinity',
    'record_pick_decision',
    'get_pick_decision',
]

_MAX_ENTRIES = 4096
_state = threading.local()
_conv_lock = threading.Lock()


def sticky_routing_enabled() -> bool:
    val = os.environ.get('TOFU_CONV_STICKY_ROUTING', '1')
    return val.strip().lower() not in ('0', 'false', 'no', 'off', '')


def sticky_hold_enabled() -> bool:
    val = os.environ.get('TOFU_CONV_STICKY_HOLD', '0')
    return val.strip().lower() not in ('0', 'false', 'no', 'off', '')


def sticky_hold_budget_ms() -> float:
    try:
        ms = float(os.environ.get('TOFU_CONV_STICKY_HOLD_MS', '1500'))
        return ms if ms > 0 else 1500.0
    except (ValueError, TypeError) as e:
        logger.debug('[ConvAffinity] TOFU_CONV_STICKY_HOLD_MS parse failed: %s', e)
        return 1500.0


def sticky_hold_max_ms() -> float:
    try:
        ms = float(os.environ.get('TOFU_CONV_STICKY_HOLD_MAX_MS', '8000'))
        base = sticky_hold_budget_ms()
        return ms if ms >= base else base
    except (ValueError, TypeError) as e:
        logger.debug('[ConvAffinity] TOFU_CONV_STICKY_HOLD_MAX_MS parse failed: %s', e)
        return max(8000.0, sticky_hold_budget_ms())


def _ttl_seconds() -> float:
    try:
        ttl = float(os.environ.get('TOFU_CONV_STICKY_TTL', '1800'))
        return ttl if ttl > 0 else 1800.0
    except (ValueError, TypeError) as e:
        logger.debug('[ConvAffinity] TOFU_CONV_STICKY_TTL parse failed: %s', e)
        return 1800.0


def get_conv_affinity() -> str | None:
    return getattr(_state, 'conv_id', None)


def set_conv_affinity(conv_id: str | None) -> None:
    _state.conv_id = (conv_id or None)


def clear_conv_affinity() -> None:
    _state.conv_id = None


def _hash_key(key_name) -> str:
    if not key_name:
        return ''
    return str(_bridge.call('conv_affinity_hash_key', {'key_name': str(key_name)}))


def record_pick_decision(*, preferred_key, chosen_key, fell_back, cooldown_remaining_s=None):
    _state.pick_decision = dict(_bridge.call('conv_affinity_pick_decision', {
        'preferred_key': str(preferred_key) if preferred_key else None,
        'chosen_key': str(chosen_key) if chosen_key else None,
        'fell_back': bool(fell_back),
        'cooldown_remaining_s': cooldown_remaining_s,
    }))


def get_pick_decision() -> dict | None:
    return getattr(_state, 'pick_decision', None)


def set_pick_decision(decision: dict | None) -> None:
    _state.pick_decision = decision


@contextlib.contextmanager
def conv_affinity(conv_id: str | None):
    if not conv_id:
        yield
        return
    prev = getattr(_state, 'conv_id', None)
    _state.conv_id = conv_id
    try:
        yield
    finally:
        _state.conv_id = prev


@contextlib.contextmanager
def isolated_conv_affinity(scope_id: str, *, ephemeral: bool = True):
    previous = get_conv_affinity()
    previous_pick = get_pick_decision()
    set_conv_affinity(scope_id)
    _state.pick_decision = None
    try:
        yield
    finally:
        set_conv_affinity(previous)
        _state.pick_decision = previous_pick
        if ephemeral:
            with _conv_lock:
                _bridge.call('conv_affinity_clear_scope', {'scope_id': str(scope_id)})


@contextlib.contextmanager
def conv_affinity_cleared():
    prev = getattr(_state, 'conv_id', None)
    _state.conv_id = None
    try:
        yield
    finally:
        _state.conv_id = prev


def _encode_key(key):
    if isinstance(key, tuple) and len(key) == 2:
        return [str(key[0]), str(key[1])]
    return str(key)


def _decode_key(raw):
    if isinstance(raw, list) and len(raw) == 2:
        return (str(raw[0]), str(raw[1]))
    return str(raw)


class _RustConvKeysMap(MutableMapping):
    """MutableMapping proxy over the Rust `ConvAffinityStore`."""

    def __getitem__(self, key):
        res = _bridge.call('conv_affinity_get_raw', {'key': _encode_key(key)})
        if res is None:
            raise KeyError(key)
        return (str(res[0]), float(res[1]))

    def __setitem__(self, key, value):
        key_name, ts = value
        _bridge.call('conv_affinity_set_raw', {
            'key': _encode_key(key),
            'key_name': str(key_name),
            'ts': float(ts),
        })

    def __delitem__(self, key):
        existed = _bridge.call('conv_affinity_del_raw', {'key': _encode_key(key)})
        if not existed:
            raise KeyError(key)

    def __iter__(self):
        for raw_key, _val in _bridge.call('conv_affinity_items'):
            yield _decode_key(raw_key)

    def __len__(self) -> int:
        return int(_bridge.call('conv_affinity_len'))

    def clear(self) -> None:
        _bridge.call('conv_affinity_clear')


_conv_keys: MutableMapping = _RustConvKeysMap()


def _map_key(conv_id: str, route_key: str = ''):
    return (conv_id, route_key) if route_key else conv_id


def get_preferred_key(conv_id: str, *, route_key: str = '') -> str | None:
    if not conv_id:
        return None
    with _conv_lock:
        return _bridge.call('conv_affinity_get_preferred', {
            'conv_id': str(conv_id),
            'route_key': str(route_key or ''),
            'now': float(time.time()),
            'ttl_s': _ttl_seconds(),
        })


def record_conv_key(conv_id: str, key_name: str, *, route_key: str = '') -> None:
    if not conv_id or not key_name:
        return
    with _conv_lock:
        _bridge.call('conv_affinity_record', {
            'conv_id': str(conv_id),
            'key_name': str(key_name),
            'route_key': str(route_key or ''),
            'now': float(time.time()),
            'ttl_s': _ttl_seconds(),
        })
