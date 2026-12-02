"""Pure authored-graph to chat-presentation projection (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def chat_projection_for_flow(definition: dict) -> str:
    """Return ``autopilot``, ``critic`` or generic ``flow`` presentation."""
    return _rust_call('validate.chat_projection_for_flow', {'definition': definition})
