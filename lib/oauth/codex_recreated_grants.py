"""Prevent recreated Codex credentials from bypassing retained owner policy.

Single-path pure-Rust authority via ``packages/tofu-oauth``.
"""

from lib.oauth._rust_bridge import call as _rust_call


def suppress_recreated_codex_grants(previous: dict, candidate: dict) -> None:
    """Apply durable denials to new Codex credentials in a normalized candidate."""
    updated = _rust_call('suppress_recreated_codex_grants', {
        'previous': previous,
        'candidate': candidate,
    })
    candidate.clear()
    candidate.update(updated)
