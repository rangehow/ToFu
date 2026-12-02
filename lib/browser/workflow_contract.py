"""Model-facing bounded site workflow schemas; consumed by tools and execution (Rust-backed)."""

from . import _rust_bridge

_SCHEMAS = _rust_bridge.call('workflow_contract_schemas')
MAX_DURATION_S = int(_SCHEMAS['MAX_DURATION_S'])
SESSION_REF_SCHEMA = _SCHEMAS['SESSION_REF_SCHEMA']
SESSION_SCHEMA = _SCHEMAS['SESSION_SCHEMA']
WORKFLOW_SCHEMA = _SCHEMAS['WORKFLOW_SCHEMA']
WORKFLOW_TOOL_SCHEMA = _SCHEMAS['WORKFLOW_TOOL_SCHEMA']
