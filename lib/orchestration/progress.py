"""Producer progress ledger for orchestration verifier loops (Rust-backed)."""

from __future__ import annotations

import threading
from typing import Any

from lib.orchestration._rust_bridge import call as _rust_call

REPLAN_SUMMARY_CHARS = 2000


class OrchestrationProgressLedger:
    """Thread-safe latest-turn and per-iteration producer accounting."""

    def __init__(self, *, lock: Any | None = None):
        self._lock = lock or threading.Lock()
        self._latest: dict = {}
        self._iteration: list[dict] = []

    def record_producer(self, snapshot: dict) -> None:
        entry = dict(snapshot or {})
        with self._lock:
            self._latest = entry
            self._iteration.append(entry)

    def reset_iteration(self) -> None:
        with self._lock:
            self._iteration = []

    def replace_iteration(self, snapshots: list[dict]) -> None:
        with self._lock:
            self._iteration = [dict(s) for s in snapshots or []]

    def iteration_snapshot(self) -> list[dict]:
        with self._lock:
            return [dict(s) for s in self._iteration]

    def replace_latest(self, snapshot: dict) -> None:
        with self._lock:
            self._latest = dict(snapshot or {})

    def latest_snapshot(self) -> dict:
        with self._lock:
            return dict(self._latest)

    def aggregate_iteration(self) -> dict:
        return _rust_call('runtime.aggregate_iteration', {
            'producers': self.iteration_snapshot(),
        })

    def append_deliverables_snapshot(self, context: str, *, in_loop: bool) -> str:
        snapshot = self.aggregate_iteration() if in_loop else None
        if not snapshot:
            snapshot = self.latest_snapshot()
        return _rust_call('runtime.append_deliverables_snapshot', {
            'context': context or '', 'snapshot': snapshot,
        })

    def build_replan_summary(
        self,
        transcript: list[dict],
        *,
        verifier_roles: set[str] | frozenset[str],
        limit: int = REPLAN_SUMMARY_CHARS,
    ) -> str:
        return _rust_call('runtime.build_replan_summary', {
            'transcript': transcript or [],
            'verifier_roles': list(verifier_roles),
            'limit': max(1, int(limit)),
        })


__all__ = ['REPLAN_SUMMARY_CHARS', 'OrchestrationProgressLedger']
