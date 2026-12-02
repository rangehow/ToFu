"""Bounded node-local repository for disposable model replay projections.

Cache key hashing, integrity-checked reads, bounded framing, and LRU/TTL
eviction execute in pure Rust (`packages/tofu-storage-ops`).
"""
from __future__ import annotations

import base64
from pathlib import Path
import time

from lib.json_store import locked_path, write_bytes_atomic
from lib.runtime.runtime_paths import data_root
from lib.storage._ops_rust_bridge import call as _ops_call
from runtime_guards import resolve_resource_budget

MAX_ENTRY_BYTES = 8 * 1024 * 1024
MAX_ENTRIES = 256
TTL_SECONDS = 86400
_HEADER_PREFIX = b'{"sha256":"'
_HEADER_SUFFIX = b'","payload":'
_PAYLOAD_OFFSET = len(_HEADER_PREFIX) + 64 + len(_HEADER_SUFFIX)


class ModelReplayCache:
    """Backend-neutral get/put boundary; keys always include repository owner."""

    def __init__(self, *, root=None, max_bytes=None, clock=time.time):
        self.root = Path(root) if root is not None else Path(data_root()) / 'model_replay_cache'
        self.max_bytes = (max(0, int(max_bytes)) if max_bytes is not None else
                          resolve_resource_budget('TOFU_MODEL_REPLAY_CACHE_MAX_MIB',
                                                  minimum=1, maximum=256) * 1024 * 1024)
        self.clock = clock

    def _path(self, user_id, conversation_id, lane_id):
        if isinstance(user_id, bool) or not isinstance(user_id, int) or user_id < 1:
            raise ValueError('model replay cache requires an explicit owner')
        filename = _ops_call('storage.replay_cache.key', {
            'user_id': user_id,
            'conversation_id': conversation_id,
            'lane_id': lane_id,
        })
        return self.root / str(filename)

    def get(self, *, user_id, conversation_id, lane_id):
        path = self._path(user_id, conversation_id, lane_id)
        result = _ops_call('storage.replay_cache.read', {
            'path': str(path),
            'user_id': user_id,
            'max_bytes': self.max_bytes,
            'max_entry_bytes': MAX_ENTRY_BYTES,
            'now': float(self.clock()),
        })
        return result['projection'] if result.get('hit') else None

    def put(self, *, user_id, conversation_id, lane_id, projection):
        path = self._path(user_id, conversation_id, lane_id)
        if min(MAX_ENTRY_BYTES, self.max_bytes) <= _PAYLOAD_OFFSET + 1:
            return False
        now = float(self.clock())
        self.root.mkdir(parents=True, exist_ok=True, mode=0o700)
        with locked_path(str(self.root / 'budget')):
            res = _ops_call('storage.replay_cache.encode_and_evict', {
                'user_id': user_id,
                'now': now,
                'max_bytes': self.max_bytes,
                'max_entry_bytes': MAX_ENTRY_BYTES,
                'max_entries': MAX_ENTRIES,
                'ttl_seconds': float(TTL_SECONDS),
                'projection': projection,
                'root': str(self.root),
                'target': str(path),
            })
            if not res.get('ok'):
                return False
            serialized = base64.b64decode(res['serialized_b64'])
            write_bytes_atomic(str(path), serialized, fsync=False, mode=0o600)
        return True
