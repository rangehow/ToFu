"""OpenAPI schema projection for the backend-owned authoring contract (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.authoring_builtin_registry import builtin_names
from lib.orchestration.authoring_contract_sections import persona_registry
from lib.task_replay.task_replay import task_replay_contract_schema


def node_authoring_defaults_schema() -> dict:
    return _rust_call('contracts.node_authoring_defaults_schema', {
        'personas': persona_registry(),
    })


def authoring_object_section_schemas() -> dict[str, dict]:
    return _rust_call('contracts.authoring_object_section_schemas', {
        'personas': persona_registry(),
        'replay_contract_schema': task_replay_contract_schema(),
    })


def authoring_contract_response_schema() -> dict:
    return _rust_call('contracts.authoring_contract_response_schema', {
        'personas': persona_registry(),
        'replay_contract_schema': task_replay_contract_schema(),
        'builtins': list(builtin_names()),
    })


__all__ = [
    'authoring_contract_response_schema', 'authoring_object_section_schemas',
    'node_authoring_defaults_schema',
]
