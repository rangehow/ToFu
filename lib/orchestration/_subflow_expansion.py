"""Pure inline-subflow macro expansion (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.orchestration._runtime_params import resolve_node_runtime_param
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration._subflow_contract import MAX_SUBFLOW_DEPTH


def _collect_resolved_refs(definition: dict, resolver: Any, resolved: dict[str, Any], depth: int) -> None:
    if depth > MAX_SUBFLOW_DEPTH or not isinstance(definition, dict):
        return
    for node in definition.get('nodes') or []:
        if not isinstance(node, dict) or node.get('type') != 'subflow' or resolve_node_runtime_param(node, 'scope') == 'isolated':
            continue
        params = node.get('params') or {}
        child = params.get('definition')
        if child is None and resolver and isinstance(ref := params.get('ref'), str) and ref:
            child = resolved[ref] if ref in resolved else resolved.setdefault(ref, resolver(ref))
        if isinstance(child, dict):
            _collect_resolved_refs(child, resolver, resolved, depth + 1)


def expand_subflows(definition: dict, *, resolver: Any = None, _depth: int = 0) -> dict:
    resolved_refs: dict[str, Any] = {}
    if resolver is not None:
        _collect_resolved_refs(definition, resolver, resolved_refs, _depth)
    return _rust_call('graph.expand_subflows', {'definition': definition, 'resolved_refs': resolved_refs, 'depth': _depth})
