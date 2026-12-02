"""Backend-owned values for Orchestration Studio contract sections (Rust-backed)."""

from __future__ import annotations

import copy

from lib.orchestration._role_axes import KNOWN_ROLES
from lib.orchestration._role_personas import role_persona
from lib.orchestration._rust_bridge import call as _rust_call
from lib.task_replay.task_replay import task_replay_contract


def execution_options_contract() -> dict:
    return _rust_call('specs.bootstrap', {})['execution_option_order']


def default_emits_contract() -> dict:
    return _rust_call('contracts.default_emits_contract', {})


def role_schema_registry() -> dict:
    return _rust_call('contracts.role_schema_registry', {})


def persona_registry() -> dict:
    return {
        role_name: copy.deepcopy(role_persona(role_name))
        for role_name in sorted(KNOWN_ROLES)
    }


def node_authoring_defaults() -> dict:
    return _rust_call('contracts.node_authoring_defaults', {
        'personas': persona_registry(),
    })


def authoring_object_sections() -> dict:
    return _rust_call('contracts.authoring_object_sections', {
        'personas': persona_registry(),
        'replay_contract': task_replay_contract(),
    })


__all__ = [
    'authoring_object_sections', 'default_emits_contract',
    'execution_options_contract', 'node_authoring_defaults',
    'persona_registry', 'role_schema_registry',
]
