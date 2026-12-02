"""Framework-neutral response schemas for Studio authoring actions (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def definition_action_response_schema(
    *,
    inspection: bool = False,
    definition_source: bool = False,
    layout: bool = False,
) -> dict:
    return _rust_call('contracts.definition_action_response_schema', {
        'inspection': inspection,
        'definition_source': definition_source,
        'layout': layout,
    })


def compose_response_schema() -> dict:
    return _rust_call('contracts.compose_response_schema', {})


def plan_response_schema() -> dict:
    return _rust_call('contracts.plan_response_schema', {})


__all__ = [
    'definition_action_response_schema', 'compose_response_schema',
    'plan_response_schema',
]
