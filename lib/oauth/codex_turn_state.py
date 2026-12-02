"""Per-turn ``x-codex-turn-state`` sticky-routing tokens for the Codex backend.

Single-path pure-Rust state authority via ``packages/tofu-oauth``.
"""

from __future__ import annotations

from lib.oauth._rust_bridge import call as _rust_call

TURN_STATE_HEADER = 'x-codex-turn-state'


def turn_state(task_id: object) -> str:
    """Return the turn's routing token, or ``''`` before the first response."""
    key = str(task_id or '')
    if not key:
        return ''
    return str(_rust_call('turn_state_get', {'task_id': key}))


def observe_turn_state(task_id: object, value: object) -> None:
    """Record a server-issued token; the first value of a turn is kept."""
    key = str(task_id or '')
    if not key or not isinstance(value, str):
        return
    _rust_call('turn_state_observe', {'task_id': key, 'value': value})


def observe_turn_state_headers(task_id: object, headers) -> None:
    """Record the token from an HTTP response's (case-insensitive) headers."""
    key = str(task_id or '')
    if not key or headers is None:
        return
    hdr_map = {str(name): value for name, value in headers.items() if isinstance(value, str)}
    if hdr_map:
        _rust_call('turn_state_observe_headers', {'task_id': key, 'headers': hdr_map})


def release_turn_state(task_id: object) -> None:
    """Forget a finished turn so its token can never reach another turn."""
    key = str(task_id or '')
    if not key:
        return
    _rust_call('turn_state_release', {'task_id': key})


__all__ = [
    'TURN_STATE_HEADER', 'observe_turn_state', 'observe_turn_state_headers',
    'release_turn_state', 'turn_state',
]
