"""Canonical control-node FieldSpecs shared by authoring and validation (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._role_specs import MAX_OBJECTIVE_LEN
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.field_spec_validation import validate_field_specs

DEFAULT_HUMAN_APPROVAL_TIMEOUT = 300
MAX_ARTIFACT_PATH_LEN = 512

_TABLES = _rust_call('specs.bootstrap', {})
CONTROL_KINDS = {**_TABLES['control_kinds']}
CONTROL_NODE_DEFAULTS = {**_TABLES['control_node_defaults']}
CONTROL_PARAM_SCHEMA = {**_TABLES['control_param_schema']}


def _control_select_values(kind: str, key: str) -> frozenset[str]:
    field = next(spec for spec in CONTROL_PARAM_SCHEMA[kind] if spec['key'] == key)
    return frozenset(option['value'] for option in field['options'])


VALID_ARTIFACT_FORMATS = _control_select_values('artifact', 'format')
VALID_HUMAN_MODES = _control_select_values('human', 'mode')
_CONTROL_INFRA_KEYS = frozenset({'io'})


def control_param_schema(kind: str) -> list[dict]:
    """Return the shared FieldSpec list for one control kind."""
    return CONTROL_PARAM_SCHEMA.get(kind, [])


def resolve_control_param(node: dict, key: str, *, kind: str = ''):
    """Resolve one non-empty control value against its authored default."""
    return _rust_call('specs.resolve_control_param', {
        'node': node, 'key': str(key), 'kind': str(kind or ''),
    })


def _validate_control_params(kind: str, where: str, params: dict,
                             errors: list, warnings: list,
                             path: str = '') -> None:
    """Validate control params from the same FieldSpecs the Studio renders."""
    validate_field_specs(
        control_param_schema(kind),
        where=where,
        params=params,
        owner_kind='control',
        owner_name=kind,
        infra_keys=_CONTROL_INFRA_KEYS,
        errors=errors,
        warnings=warnings,
        max_text_length=MAX_OBJECTIVE_LEN,
        path_prefix=f'{path}/params' if path else '',
    )
