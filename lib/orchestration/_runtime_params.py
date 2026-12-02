"""Unified persisted-node to effective-runtime parameter projection (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def resolve_node_runtime_param(node: dict, key: str):
    """Resolve one effective value without exposing node-type policy."""
    return _rust_call('specs.resolve_node_runtime_param', {
        'node': node, 'key': str(key),
    })


def node_runtime_defaults() -> dict:
    """Return detached fallbacks applied when persisted params are absent."""
    return _rust_call('specs.node_runtime_defaults', {})


__all__ = ['node_runtime_defaults', 'resolve_node_runtime_param']
