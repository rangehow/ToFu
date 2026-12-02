"""Bounded freshness-aware LRU cache for parsed Memory frontmatter (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping
from copy import deepcopy
import threading
import time
from types import MappingProxyType
import weakref

from lib.memory import _rust_bridge as _rb

MemoryFileFingerprint = tuple[int, int, int, int, int]
MEMORY_METADATA_FINGERPRINT_SETTLE_NS = 2_100_000_000


def _freeze_metadata_value(value, active_ids: set[int] | None = None):
    if active_ids is None:
        active_ids = set()
    if isinstance(value, (Mapping, list, tuple)):
        obj_id = id(value)
        if obj_id in active_ids:
            raise ValueError('cyclic metadata container')
        active_ids.add(obj_id)
        try:
            if isinstance(value, Mapping):
                return MappingProxyType({k: _freeze_metadata_value(v, active_ids) for k, v in value.items()})
            return tuple(_freeze_metadata_value(item, active_ids) for item in value)
        finally:
            active_ids.remove(obj_id)
    return deepcopy(value)


def _queue_cache_drop(handle_box: list[tuple[int, int] | None]) -> None:
    entry = handle_box[0]
    if entry is not None:
        _rb.queue_drop('cache', {'action': 'drop', 'handle': entry[0]}, entry[1])


class MemoryMetadataCache:
    """Thread-safe LRU keyed by file identity and exact stat fingerprint (Rust-backed)."""

    def __init__(self, *, max_entries: int, max_bytes: int,
                 fingerprint_settle_ns: int = MEMORY_METADATA_FINGERPRINT_SETTLE_NS) -> None:
        self._clock_ns = time.time_ns
        self._max_entries = max(1, int(max_entries))
        self._max_bytes = max(1, int(max_bytes))
        self._fingerprint_settle_ns = max(0, int(fingerprint_settle_ns))
        self._mirror_lock = threading.Lock()
        self._frozen: dict[str, tuple[MemoryFileFingerprint, Mapping]] = {}
        self._handle_box: list[tuple[int, int] | None] = [None]
        self._finalizer = weakref.finalize(self, _queue_cache_drop, self._handle_box)

    def _ensure_handle(self) -> int:
        with self._mirror_lock:
            entry = self._handle_box[0]
            gen = _rb.daemon_generation()
            if entry is not None and entry[1] == gen and gen > 0:
                return entry[0]
            self._frozen.clear()
            created = _rb.call('cache', {
                'action': 'create', 'max_entries': self._max_entries,
                'max_bytes': self._max_bytes, 'fingerprint_settle_ns': self._fingerprint_settle_ns,
            })
            handle = int(created['handle'])
            self._handle_box[0] = (handle, _rb.daemon_generation())
            return handle

    def handle(self) -> int:
        return self._ensure_handle()

    def clock_ns(self) -> int:
        return self._clock_ns()

    def lookup(self, identity: str, fingerprint: MemoryFileFingerprint) -> tuple[bool, dict]:
        res = _rb.call('cache', {
            'action': 'lookup', 'handle': self._ensure_handle(),
            'identity': identity, 'fingerprint': list(fingerprint), 'now_ns': int(self._clock_ns()),
        }, retry=False)
        if not res['hit']:
            with self._mirror_lock:
                self._frozen.pop(identity, None)
        return bool(res['hit']), res['metadata']

    def lookup_readonly(self, identity: str, fingerprint: MemoryFileFingerprint) -> tuple[bool, Mapping]:
        handle = self._ensure_handle()
        with self._mirror_lock:
            mirrored = self._frozen.get(identity)
        have_mirror = mirrored is not None and mirrored[0] == fingerprint
        res = _rb.call('cache', {
            'action': 'lookup', 'handle': handle, 'identity': identity,
            'fingerprint': list(fingerprint), 'now_ns': int(self._clock_ns()),
            'omit_metadata': have_mirror,
        }, retry=False)
        if not res['hit']:
            with self._mirror_lock:
                self._frozen.pop(identity, None)
            return False, {}
        if have_mirror:
            return True, mirrored[1]
        frozen = _freeze_metadata_value(res['metadata'])
        with self._mirror_lock:
            self._frozen[identity] = (fingerprint, frozen)
        return True, frozen

    def store(self, identity: str, fingerprint: MemoryFileFingerprint, metadata: dict, *,
              read_started_ns: int | None = None) -> bool:
        handle = self._ensure_handle()
        try:
            frozen = _freeze_metadata_value(metadata)
            res = _rb.call('cache', {
                'action': 'store', 'handle': handle, 'identity': identity,
                'fingerprint': list(fingerprint), 'metadata': metadata,
                'read_started_ns': int(read_started_ns) if read_started_ns is not None else None,
            }, retry=False)
            stored = bool(res['stored']) if isinstance(res, dict) else bool(res)
            with self._mirror_lock:
                for key in (res.get('evicted', []) if isinstance(res, dict) else []):
                    self._frozen.pop(key, None)
                if stored:
                    self._frozen[identity] = (fingerprint, frozen)
                else:
                    self._frozen.pop(identity, None)
            return stored
        except (TypeError, ValueError, RecursionError):
            _rb.call('cache', {'action': 'record_unfreezable', 'handle': handle}, retry=False)
            return False

    def clear(self) -> None:
        handle = self._ensure_handle()
        with self._mirror_lock:
            self._frozen.clear()
        _rb.call('cache', {'action': 'clear', 'handle': handle}, retry=False)

    def snapshot(self) -> dict[str, int]:
        return _rb.call('cache', {'action': 'snapshot', 'handle': self._ensure_handle()}, retry=False)


__all__ = ['MEMORY_METADATA_FINGERPRINT_SETTLE_NS', 'MemoryFileFingerprint', 'MemoryMetadataCache']
