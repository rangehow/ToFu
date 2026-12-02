"""Canonical request contracts for orchestration human-gate mutations (Rust-backed)."""

from __future__ import annotations

from lib.human_gate_contract import MAX_HUMAN_GATE_REQUEST_ID_LENGTH
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.request_limit_contract import MAX_HUMAN_INPUT_LENGTH


def human_gate_request_contract() -> dict:
    return _rust_call('contracts.human_gate_request_contract', {})


def human_approval_request_schema() -> dict:
    return _rust_call('contracts.human_approval_request_schema', {})


def human_input_request_schema() -> dict:
    return _rust_call('contracts.human_input_request_schema', {})


__all__ = [
    'MAX_HUMAN_INPUT_LENGTH', 'MAX_HUMAN_GATE_REQUEST_ID_LENGTH',
    'human_approval_request_schema', 'human_gate_request_contract',
    'human_input_request_schema',
]
