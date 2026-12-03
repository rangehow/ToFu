"""Collision-free human-gate request identities for one execution tree (Rust-backed)."""

from __future__ import annotations

import secrets
import threading
from typing import Any

from lib.orchestration._rust_bridge import call as _rust_call


def _request_fragment(value: Any, fallback: str) -> str:
    return _rust_call('engine.human_gate_request_fragment', {
        'value': str(value or ''), 'fallback': fallback,
    })


class HumanGateRequestIdentity:
    """One collision-free request-id sequence shared by an execution tree."""

    def __init__(self, scope: str = '') -> None:
        self.scope = _request_fragment(scope, 'exec-' + secrets.token_hex(8))
        self._sequence = 0
        self._lock = threading.Lock()

    def next(self, node_id: Any) -> str:
        with self._lock:
            self._sequence += 1
            sequence = self._sequence
        return _rust_call('engine.human_gate_request_id', {
            'scope': self.scope, 'node_id': str(node_id or ''), 'sequence': sequence,
        })


__all__ = ['HumanGateRequestIdentity']
