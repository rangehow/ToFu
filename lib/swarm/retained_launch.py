"""Retained launch evidence shared by assign and stable-message activation (Rust-backed)."""
from __future__ import annotations

from dataclasses import dataclass

from lib.swarm._rust_bridge import op as _rust_op

_msgs = _rust_op("messages")


@dataclass(frozen=True)
class LaunchOutcome:
    state: str
    handle: dict


def classify_launch(reply, *, run_id: str, swarm_key: str,
                    conversation_id: str) -> LaunchOutcome:
    """Accept only the exact single requested child with a real session handle."""
    res = _msgs(
        "classify_launch",
        reply=reply if isinstance(reply, str) else None,
        run_id=run_id,
        swarm_key=swarm_key,
        conversation_id=conversation_id,
    )
    return LaunchOutcome(res["state"], res["handle"])


def launch_lookup(*, run_id: str, swarm_key: str, session_id: str = '',
                  handle: dict | None = None) -> dict:
    """Keep original requested IDs/key plus any returned session lookup name."""
    return _msgs(
        "launch_lookup",
        run_id=run_id,
        swarm_key=swarm_key,
        session_id=session_id,
        handle=handle,
    )


def apply_launch_outcome(value: dict, *, run_id: str, generation: int,
                         outcome: LaunchOutcome) -> dict:
    """CAS transform fenced against completion, abandonment and a newer run."""
    updated = _msgs(
        "apply_launch_outcome",
        value=value,
        run_id=run_id,
        generation=generation,
        outcome_state=outcome.state,
        outcome_handle=outcome.handle,
    )
    value.clear()
    value.update(updated)
    return value
