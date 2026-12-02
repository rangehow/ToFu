"""Retain declared direct-call schemas from the live task catalog (pure-Rust backed)."""
from __future__ import annotations

from typing import Any

from lib.tools import _rust_bridge as _bridge
from lib.tools.contracts import tool_schema_name  # noqa: F401


def declared_direct_names(declared: Any) -> set[str]:
    """Read a registry sidecar; malformed metadata grants no projection."""
    if not isinstance(declared, (list, tuple, set, frozenset)):
        return set()
    return set(_bridge.call('declared_direct_names', {'declared': list(declared)}, sanitize=True))


def live_direct_names(authority_catalog: list[dict[str, Any]],
                      declared: Any) -> set[str]:
    if not isinstance(declared, (list, tuple, set, frozenset)):
        return set()
    return set(
        _bridge.call(
            'live_direct_names',
            {'authority_catalog': list(authority_catalog or ()), 'declared': list(declared)},
            sanitize=True,
        )
    )


def preserve_direct_wire_tools(tools: list[dict[str, Any]] | None, *,
                               authority_catalog: list[dict[str, Any]],
                               declared: Any) -> list[dict[str, Any]]:
    """Restore exact live schemas, remove revoked copies and deduplicate."""
    dec = list(declared) if isinstance(declared, (list, tuple, set, frozenset)) else None
    raw_tools = list(tools or ())
    auth = list(authority_catalog or ())
    projected = list(
        _bridge.call(
            'preserve_direct_wire_tools',
            {
                'tools': raw_tools,
                'authority_catalog': auth,
                'declared': dec,
            },
            sanitize=True,
        )
    )
    originals: dict[str, Any] = {}
    for item in raw_tools:
        n = tool_schema_name(item)
        if n:
            originals.setdefault(n, item)
    for item in auth:
        n = tool_schema_name(item)
        if n:
            originals[n] = item
    return [originals[tool_schema_name(it)] if tool_schema_name(it) in originals and originals[tool_schema_name(it)] == it else it for it in projected]
