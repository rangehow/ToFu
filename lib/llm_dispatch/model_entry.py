# HOT_PATH — resolve_request_ids runs once per (provider, model, key) at slot build.
"""lib/llm_dispatch/model_entry.py — model-identity contract (Rust-backed)."""

from __future__ import annotations

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger(__name__)

__all__ = ['resolve_request_ids', 'routing_group', 'has_explicit_pool']


def _clean(values) -> list:
    return list(_bridge.call('model_entry_clean', {'values': values}))


def has_explicit_pool(entry: dict) -> bool:
    return bool(_bridge.call('model_entry_has_explicit_pool', {'entry': entry}))


def resolve_request_ids(entry: dict, cell: dict | None = None) -> list:
    return list(_bridge.call('model_entry_resolve_request_ids', {
        'entry': entry,
        'cell': cell,
    }))


def routing_group(entry: dict) -> set:
    return set(_bridge.call('model_entry_routing_group', {'entry': entry}))
