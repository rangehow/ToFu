"""Backend-owned authoring catalogue and canonical built-in definitions (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._control_specs import CONTROL_KINDS as CONTROL_KINDS
from lib.orchestration._runtime_params import node_runtime_defaults
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.authoring_builtin_registry import (
    build_builtin_definition,
    builtin_names,
)
from lib.orchestration.authoring_contract_registry import (
    AUTHORING_OBJECT_SECTION_NAMES,
    RUNTIME_CONTRACT_SECTION_NAMES,
    contract_section_registry,
    contract_section_registry_schema,
    rolling_optional_section_fields,
)
from lib.orchestration.authoring_contract_schema import (
    authoring_contract_response_schema,
    authoring_object_section_schemas,
    node_authoring_defaults_schema,
)
from lib.orchestration.authoring_contract_sections import (
    authoring_object_sections,
    node_authoring_defaults,
    persona_registry,
)
from lib.task_replay.task_replay import task_replay_contract


def authoring_contract() -> dict:
    """Return the complete detached Orchestration Studio contract."""
    return _rust_call('contracts.authoring_contract_full', {
        'personas': persona_registry(),
        'replay_contract': task_replay_contract(),
        'builtins': list(builtin_names()),
    })


__all__ = [
    'AUTHORING_OBJECT_SECTION_NAMES', 'authoring_contract',
    'authoring_object_sections', 'authoring_object_section_schemas',
    'authoring_contract_response_schema',
    'build_builtin_definition', 'builtin_names',
    'node_authoring_defaults', 'node_authoring_defaults_schema',
    'node_runtime_defaults',
    'RUNTIME_CONTRACT_SECTION_NAMES',
    'contract_section_registry', 'contract_section_registry_schema',
    'rolling_optional_section_fields',
]
