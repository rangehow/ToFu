"""Pure run-header state derived from the orchestration event contract (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


class RuntimeHeaderProjectionState:
    """Return only nonterminal header transitions not already projected."""

    def __init__(self):
        self._state: dict = {
            'status': 'pending',
            'gate_ids': [],
            'anonymous_gate_count': 0,
        }

    def consume(self, event_type: str, event: dict) -> str:
        res = _rust_call('events.header_state_step', {
            'state': self._state,
            'event_type': str(event_type or ''),
            'event': event if isinstance(event, dict) else {},
        })
        self._state = res['state']
        return res['transition']


__all__ = ['RuntimeHeaderProjectionState']
