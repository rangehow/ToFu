"""Snapshot-only lazy read-tool output; exact owner/revision detail decoding.

Routed directly to the pure-Rust `tofu-conversation-sync` engine.
"""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib.conversation_sync import _rust_bridge as _rb


class ConversationToolResultStale(RuntimeError):
    def __init__(self, current_projection_revision: int) -> None:
        super().__init__("Conversation tool result revision changed")
        self.current_projection_revision = current_projection_revision


def turns_with_lazy_tool_results(
    turns: Any, *, conversation_id: str, owner_scope: str,
) -> Any:
    """Defer only immutable output with uniquely referenceable segment mirrors."""
    if not isinstance(turns, list) or not owner_scope:
        return turns
    return _rb.call("tool_results", {
        "action": "turns_with_lazy_tool_results",
        "turns": turns,
        "conversation_id": conversation_id,
        "owner_scope": owner_scope,
    })


def tool_result_from_turn(
    turn: Mapping[str, Any], *, conversation_id: str, turn_id: str,
    round_index: int, projection_revision: int,
) -> dict[str, Any]:
    from .service import ConversationSyncNotFound

    if not isinstance(round_index, int) or isinstance(round_index, bool):
        current_revision = int(turn.get("projectionRevision") or 0)
        if current_revision != projection_revision:
            raise ConversationToolResultStale(current_revision)
        raise ConversationSyncNotFound("Conversation tool result not found")
    outcome = _rb.call("tool_results", {
        "action": "tool_result_from_turn",
        "turn": dict(turn),
        "conversation_id": conversation_id,
        "turn_id": turn_id,
        "round_index": round_index,
        "projection_revision": int(projection_revision),
    })
    status = outcome["status"]
    if status == "stale":
        raise ConversationToolResultStale(int(outcome["currentRevision"]))
    if status != "ok":
        raise ConversationSyncNotFound("Conversation tool result not found")
    return outcome["result"]
