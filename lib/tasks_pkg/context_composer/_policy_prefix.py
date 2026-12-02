"""Registry-owned system-policy prefix; runtime facts stay in the tail (Rust-backed)."""
from __future__ import annotations

from .registry import block_spec
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

_MIGRATABLE_POLICY_IDS = (
    'platform_static', 'parallel_execution', 'delegate_mode',
)


def is_static_policy(block) -> bool:
    spec = block_spec(block.id)
    return bool(spec and spec.placement == 'system' and block.source == spec.source)


def policy_carrier(rows: list[dict]) -> dict:
    return dict(_rust_call('context.policy_carrier', {'rows': rows}))


def insert_policy(messages: list[dict], carrier: dict) -> None:
    index = next((i for i, m in enumerate(messages)
                  if m.get('role') not in ('system', 'developer')), len(messages))
    messages.insert(index, carrier)


def migrate_policy_prefix(messages: list[dict]) -> None:
    """Move verified legacy policy envelopes without changing quoted bytes."""
    migrated = _rust_call('context.migrate_policy_prefix', {'messages': messages})
    if migrated != messages:
        messages[:] = migrated
