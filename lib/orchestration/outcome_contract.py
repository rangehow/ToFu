"""Published orchestration outcome policy and OpenAPI schema (Rust-backed)."""

from __future__ import annotations

from typing import Final

from lib.orchestration._rust_bridge import call as _rust_call

OUTCOME_FINAL_DISPLAY_CHARS: Final = 16000
OUTCOME_ERROR_DISPLAY_CHARS: Final = 4000


def outcome_contract() -> dict:
    return _rust_call('lifecycle.outcome_contract', {})


def outcome_contract_schema() -> dict:
    return _rust_call('lifecycle.outcome_contract_schema', {})


def outcome_payload_schema() -> dict:
    return _rust_call('lifecycle.outcome_payload_schema', {})


__all__ = [
    'OUTCOME_ERROR_DISPLAY_CHARS', 'OUTCOME_FINAL_DISPLAY_CHARS',
    'outcome_contract', 'outcome_contract_schema', 'outcome_payload_schema',
]
