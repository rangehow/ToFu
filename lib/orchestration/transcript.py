"""Thread-safe execution transcript and context projection for graph runs (Rust-backed)."""

from __future__ import annotations

import threading
from typing import Any

from lib.orchestration._rust_bridge import call as _rust_call


class OrchestrationTranscript:
    """Own completed node turns and verifier lookup for one executor."""

    def __init__(self, *, lock: Any | None = None) -> None:
        self._lock = lock or threading.Lock()
        self._entries: list[dict] = []

    def record(
        self, node_id, role, output, status, error, elapsed,
        *, state_changing=0, exploratory=0,
    ) -> None:
        entry = _rust_call('runtime.build_transcript_entry', {
            'node_id': node_id, 'role': role, 'output': output,
            'status': status, 'error': error, 'elapsed': float(elapsed),
            'state_changing': state_changing, 'exploratory': exploratory,
        })
        with self._lock:
            self._entries.append(entry)

    def snapshot(self) -> list[dict]:
        with self._lock:
            return [dict(entry) for entry in self._entries]

    def last_verifier_output(self, verifier_roles: set[str] | frozenset[str]) -> str:
        return _rust_call('runtime.last_verifier_output', {
            'entries': self.snapshot(),
            'verifier_roles': list(verifier_roles),
        })

    def last_verifier_role(self, verifier_roles: set[str] | frozenset[str]) -> str:
        return _rust_call('runtime.last_verifier_role', {
            'entries': self.snapshot(),
            'verifier_roles': list(verifier_roles),
        })


def append_role_context(context: str, role: str, output: str) -> str:
    """Append one labelled turn to the executor's accumulated scratchpad."""
    return _rust_call('runtime.append_role_context', {
        'context': context or '', 'role': str(role), 'output': str(output),
    })


def subflow_deliverable(
    result: dict, *, verifier_roles: set[str] | frozenset[str],
) -> str:
    """Project a nested result to its last producer output membrane."""
    slim = {
        k: result[k] for k in ('transcript', 'final')
        if isinstance(result, dict) and k in result
    }
    return _rust_call('runtime.subflow_deliverable', {
        'result': slim, 'verifier_roles': list(verifier_roles),
    })


__all__ = [
    'OrchestrationTranscript', 'append_role_context', 'subflow_deliverable',
]
