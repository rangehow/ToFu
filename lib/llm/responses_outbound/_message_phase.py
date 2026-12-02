"""Bounded assistant phase replay for stateless Responses requests (Rust-backed)."""

from __future__ import annotations

from lib.llm._rust_bridge import call as _rust_call

MAX_PHASE_MESSAGES = 64
MAX_PHASE_TEXT_BYTES = 256 * 1024
_PHASES = frozenset({'commentary', 'final_answer'})


def capture_phase_messages(items) -> list[dict]:
    """Capture a complete bounded single-agent message sequence, or none."""
    if not items:
        return []
    return _rust_call("replay_capture_phase_messages", {"items": list(items)})


def replay_phase_messages(message: dict) -> list[dict]:
    """Return detached phase items only while their text matches live prose."""
    if not isinstance(message, dict) or message.get('role') != 'assistant':
        return []
    return _rust_call("replay_phase_messages", {"message": message})


def is_commentary_only(message: dict) -> bool:
    if not isinstance(message, dict) or message.get('role') != 'assistant':
        return False
    return bool(_rust_call("replay_is_commentary_only", {"message": message}))
