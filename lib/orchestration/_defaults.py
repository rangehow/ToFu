"""Canonical params for newly-authored orchestration nodes (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.orchestration._control_specs import CONTROL_NODE_DEFAULTS as CONTROL_NODE_DEFAULTS
from lib.orchestration._role_axes import DEFAULT_ROLE_TIER
from lib.orchestration._rust_bridge import call as _rust_call


def node_authoring_params(
    node_type: str,
    *,
    kind: str = '',
    **overrides: Any,
) -> dict:
    """Return detached defaults through the canonical node-type interface."""
    return _rust_call('specs.node_authoring_params', {
        'node_type': str(node_type or ''),
        'kind': str(kind or ''),
        'overrides': overrides,
    })


def role_node_params(
    *,
    tier: str = DEFAULT_ROLE_TIER,
    **overrides: Any,
) -> dict:
    """Compatibility convenience for a newly-authored role node."""
    return node_authoring_params('role', tier=tier, **overrides)


def control_node_params(kind: str, **overrides: Any) -> dict:
    """Compatibility convenience for a newly-authored control node."""
    return node_authoring_params('control', kind=kind, **overrides)


def subflow_node_params(**overrides: Any) -> dict:
    """Compatibility convenience for a newly-authored subflow node."""
    return node_authoring_params('subflow', **overrides)


def all_control_node_params() -> dict[str, dict]:
    """Return all canonical control defaults as a detached mapping."""
    return _rust_call('specs.all_control_node_params', {})


__all__ = [
    'node_authoring_params', 'role_node_params', 'control_node_params',
    'all_control_node_params', 'subflow_node_params',
]
