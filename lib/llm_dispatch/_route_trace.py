"""Bounded route ancestry for one dispatch (Rust-backed)."""

from __future__ import annotations

import copy
import time

from lib.llm_dispatch import _rust_bridge as _bridge


class RouteAttemptTrace:
    def __init__(self) -> None:
        self._handle: int | None = None
        self._gen: int = 0
        self._pending_cause: str = ''

    def _ensure_handle(self) -> int:
        gen = _bridge.daemon_generation()
        if self._handle is None or self._gen != gen:
            res = _bridge.call('route_trace_create')
            self._handle = int(res['handle'])
            self._gen = _bridge.daemon_generation()
        return self._handle

    def __del__(self) -> None:
        handle = getattr(self, '_handle', None)
        if handle is not None and _bridge is not None:
            _bridge.queue_drop('route_trace_drop', handle, getattr(self, '_gen', 0))

    def note_cause(self, cause) -> None:
        res = _bridge.call('route_trace_note_cause', {
            'handle': self._ensure_handle(),
            'cause': str(cause or ''),
        })
        self._pending_cause = str(res or '')

    def start(self, slot) -> None:
        from lib.model_routing.domain import MAX_ROUTE_SNAPSHOT_BYTES
        template = getattr(slot, 'route_snapshot', None)
        _bridge.call('route_trace_start', {
            'handle': self._ensure_handle(),
            'template': template if isinstance(template, dict) else None,
            'now': float(time.time()),
            'max_bytes': int(MAX_ROUTE_SNAPSHOT_BYTES),
        })
        res = _bridge.call('route_trace_snapshot', {'handle': self._ensure_handle()})
        self._pending_cause = str(res.get('pending_cause') or '')

    def snapshot(self) -> dict:
        if self._handle is None:
            return {}
        res = _bridge.call('route_trace_snapshot', {'handle': self._ensure_handle()})
        return copy.deepcopy(res.get('snapshot') or {})
