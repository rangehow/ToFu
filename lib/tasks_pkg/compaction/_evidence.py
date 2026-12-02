"""Source-derived observations shared by summary input and continuation state (Rust-backed)."""

from __future__ import annotations

from copy import deepcopy
from typing import Any

from lib.tasks_pkg.compaction import _rust_bridge

COMPACTED_OBSERVATION_FIELD = "_compactionObservation"


def _projection_digest(call: dict, message: dict, packet: dict) -> str:
    return str(
        _rust_bridge.call(
            "evidence_projection_digest",
            {"call": call, "message": message, "packet": packet},
        )
    )


def retain_compacted_observation(
    message: dict, call: dict, original_content, task: dict | None
) -> None:
    """Carry one original execution observation through a lossy L1 view."""
    from ._ownership import compaction_owner_key

    res = _rust_bridge.call(
        "evidence_retain_observation",
        {
            "message": message,
            "call": call,
            "original_content": original_content,
            "task": {"config": (task or {}).get("config") or {}} if isinstance(task, dict) else {},
            "owner_key": compaction_owner_key(task),
        },
    )
    if res and res.get("retained"):
        message["content"] = res["content"]
        message[COMPACTED_OBSERVATION_FIELD] = res["packet"]


def read_compacted_observation(
    message: dict, call: dict, task: dict | None
) -> dict | None:
    """Validate producer-owned projection evidence; text cannot mint it."""
    from ._ownership import compaction_owner_key

    value = message.get(COMPACTED_OBSERVATION_FIELD)
    if value is None:
        return None
    res = _rust_bridge.call(
        "evidence_read_observation",
        {
            "message": message,
            "call": call,
            "owner_key": compaction_owner_key(task),
        },
    )
    return deepcopy(res) if res is not None else None


def build_evidence_ledger(messages: list, task: dict | None = None) -> dict:
    """Extract chronological, addressable observations from paired receipts."""
    from ._ownership import compaction_owner_key

    return _rust_bridge.call(
        "evidence_build_ledger",
        {
            "messages": list(messages or []),
            "task": task if isinstance(task, dict) else {},
            "owner_key": compaction_owner_key(task),
        },
    )


def format_evidence_ledger(ledger: dict) -> str:
    return str(_rust_bridge.call("evidence_format_ledger", {"ledger": ledger}))


def bound_evidence_ledger(ledger: dict, max_chars: int) -> dict:
    """Keep whole addressable entries within a summary-prompt char budget."""
    return _rust_bridge.call(
        "evidence_bound_ledger",
        {"ledger": ledger, "max_chars": int(max_chars or 0)},
    )


def evidence_retention(summary: str, ledger: dict) -> tuple[list[str], list[str]]:
    res = _rust_bridge.call(
        "evidence_retention",
        {"summary": summary or "", "ledger": ledger},
    )
    return list(res["retained"]), list(res["lost"])


__all__ = [
    "bound_evidence_ledger",
    "build_evidence_ledger",
    "evidence_retention",
    "format_evidence_ledger",
]
