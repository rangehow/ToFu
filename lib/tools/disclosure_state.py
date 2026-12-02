"""Bounded task-level Tool Search disclosure state (pure-Rust backed)."""

from __future__ import annotations

import threading
from collections.abc import Iterable, Mapping
from typing import Any

from lib.tools import _rust_bridge as _bridge

TOOL_DISCLOSURE_STATE_CONTRACT = "tofu.tool-disclosure-state/v1"
TOOL_DISCLOSURE_STATE_TASK_KEY = "_toolDisclosureState"
TOOL_DISCLOSURE_STATE_MAXIMUM = 512
_DISCLOSURE_STATE_LOCK = threading.Lock()


def schema_fingerprint(schema: Any) -> str:
    """Return a stable short identity for one model-facing argument schema."""
    return str(
        _bridge.call(
            'schema_fingerprint',
            {'schema': dict(schema) if isinstance(schema, Mapping) else {}},
            sanitize=True,
        )
    )


def _argument_signature(schema: Any) -> dict[str, list[str]]:
    if not isinstance(schema, Mapping):
        return {}
    return dict(_bridge.call('argument_signature', {'schema': dict(schema)}, sanitize=True))


def _normalized_entries(value: Any) -> list[dict[str, Any]]:
    return list(_bridge.call('disclosed_entries', {'state': value}, sanitize=True))


def disclosed_entries(task: Mapping[str, Any]) -> list[dict[str, Any]]:
    """Return normalized disclosure ledger entries, oldest first."""
    return _normalized_entries(task.get(TOOL_DISCLOSURE_STATE_TASK_KEY))


def disclosed_names_for_catalog(
    task: Mapping[str, Any], catalog: Iterable[Any],
) -> frozenset[str]:
    """Return catalog names whose current schema was already disclosed."""
    return frozenset(
        _bridge.call(
            'disclosed_names_for_catalog',
            {
                'state': task.get(TOOL_DISCLOSURE_STATE_TASK_KEY),
                'catalog': list(catalog or ()),
            },
            sanitize=True,
        )
    )


def record_search_items(
    task: dict[str, Any],
    items: Any,
    *,
    catalog: Iterable[Any] | None = None,
) -> None:
    """Record catalog identities for schemas returned by a successful search."""
    if not isinstance(items, list) or not items:
        return
    with _DISCLOSURE_STATE_LOCK:
        updated = _bridge.call(
            'record_search_items',
            {
                'state': task.get(TOOL_DISCLOSURE_STATE_TASK_KEY),
                'items': items,
                'catalog': list(catalog or ()),
            },
            sanitize=True,
        )
        task[TOOL_DISCLOSURE_STATE_TASK_KEY] = updated


__all__ = [
    "TOOL_DISCLOSURE_STATE_CONTRACT",
    "TOOL_DISCLOSURE_STATE_MAXIMUM",
    "TOOL_DISCLOSURE_STATE_TASK_KEY",
    "disclosed_entries",
    "disclosed_names_for_catalog",
    "record_search_items",
    "schema_fingerprint",
]
