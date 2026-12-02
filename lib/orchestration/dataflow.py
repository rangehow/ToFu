"""Runtime Typed-I/O state for orchestration execution (Rust-backed)."""

from __future__ import annotations

import threading
from typing import Any

from lib.orchestration._rust_bridge import call as _rust_call


class OrchestrationDataflow:
    """Thread-safe output store and typed-input projector for one flow run."""

    def __init__(self, *, lock: Any | None = None):
        self._lock = lock or threading.Lock()
        self._outputs: dict[str, dict] = {}
        self._initial_context = ''

    def set_initial_context(self, value: str) -> None:
        with self._lock:
            self._initial_context = value or ''

    def publish_outputs(
        self,
        node: dict,
        output: str,
        state_changing_names: list,
        exploratory_count: int,
    ) -> None:
        published = _rust_call('io.publish_outputs', {
            'node': node,
            'output': output or '',
            'state_changing_names': list(state_changing_names or []),
            'exploratory_count': int(exploratory_count),
        })
        if published is None:
            return
        with self._lock:
            self._outputs[published['node_id']] = published['values']

    def compose_inputs(self, node: dict) -> str | None:
        with self._lock:
            output_store = {nid: dict(vals) for nid, vals in self._outputs.items()}
            seed = self._initial_context
        return _rust_call('io.compose_inputs', {
            'node': node,
            'output_store': output_store,
            'seed': seed,
        })

    def output_snapshot(self) -> dict[str, dict]:
        with self._lock:
            return {nid: dict(vals) for nid, vals in self._outputs.items()}


def build_change_manifest(
    state_changing_names: list,
    exploratory_count: int,
) -> str:
    """Project raw tool names into a deterministic artifact manifest."""
    return _rust_call('io.build_change_manifest', {
        'state_changing_names': list(state_changing_names or []),
        'exploratory_count': int(exploratory_count),
    })


__all__ = ['OrchestrationDataflow', 'build_change_manifest']
