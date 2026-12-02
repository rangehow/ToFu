"""Backend-owned orchestration ingress and authoring input limits (Rust-backed)."""

from __future__ import annotations

from lib.human_gate_contract import MAX_HUMAN_GATE_RESPONSE_LENGTH
from lib.orchestration._definition_contract import MAX_NAME_LEN, MAX_NODES
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration._subflow_contract import MAX_SUBFLOW_DEPTH

MAX_COMPOSE_REQUIREMENT_LENGTH = 4000
MAX_COMPOSE_HISTORY_ITEMS = 8
MAX_COMPOSE_HISTORY_CONTENT_LENGTH = 4000
MAX_RUN_INPUT_LENGTH = 8000
MAX_HUMAN_INPUT_LENGTH = MAX_HUMAN_GATE_RESPONSE_LENGTH


def request_limits_contract() -> dict:
    return _rust_call('contracts.request_limits_contract', {})


def normalize_compose_history(history: object) -> list[dict[str, str]]:
    return _rust_call('specs.normalize_compose_history', {'history': history})


def request_limits_contract_schema() -> dict:
    return _rust_call('contracts.request_limits_contract_schema', {})


__all__ = [
    'MAX_NAME_LEN', 'MAX_NODES', 'MAX_SUBFLOW_DEPTH',
    'MAX_COMPOSE_REQUIREMENT_LENGTH', 'MAX_COMPOSE_HISTORY_ITEMS',
    'MAX_COMPOSE_HISTORY_CONTENT_LENGTH', 'MAX_RUN_INPUT_LENGTH',
    'MAX_HUMAN_INPUT_LENGTH', 'normalize_compose_history',
    'request_limits_contract', 'request_limits_contract_schema',
]
