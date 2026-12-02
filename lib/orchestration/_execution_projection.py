"""Pure definition-to-execution presentation projections (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call

_PLANNER_ROLES = frozenset({'planner'})


def render_role_brief(node: dict) -> str:
    """Compose a role node's structured params into a delegation brief."""
    return _rust_call('validate.render_role_brief', {'node': node})


def first_executed_role(defn: dict) -> dict | None:
    """Return the first reachable role/subflow node, or ``None``."""
    return _rust_call('validate.first_executed_role', {'definition': defn})


def initial_phase_for_flow(defn: dict) -> str:
    """Classify a flow opening as planning, reviewing or working."""
    return _rust_call('validate.initial_phase_for_flow', {'definition': defn})
