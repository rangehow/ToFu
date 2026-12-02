"""Inline-or-stored definition selection request contract (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.request_limit_contract import MAX_RUN_INPUT_LENGTH
from lib.request_parser import optional_str


def definition_selection_contract() -> dict:
    """Return detached request field identity shared across transports."""
    return _rust_call('contracts.definition_selection_contract', {})


def definition_selection_request_schema(*, include_input: bool = False) -> dict:
    """Describe the same inline/stored selection accepted by services."""
    return _rust_call('contracts.definition_selection_request_schema', {
        'include_input': include_input,
    })


def definition_selection_values(body: dict) -> tuple[Any, str]:
    """Return raw inline value and normalized stored identity."""
    contract = definition_selection_contract()
    stored_id = body.get(contract['storedIdField'])
    return (
        body.get(contract['inlineField']),
        stored_id if isinstance(stored_id, str) else '',
    )


def definition_selection_input(body: dict) -> str:
    """Parse the optional run input through the published bound."""
    contract = definition_selection_contract()
    return optional_str(
        body, contract['inputField'], default='', max_len=contract['inputMaxLength'])


def definition_selection_origin_id(body: dict) -> str:
    """Return explicit inline-snapshot lineage without selecting storage."""
    value = body.get(definition_selection_contract()['originField'])
    return value.strip() if isinstance(value, str) else ''


__all__ = [
    'MAX_RUN_INPUT_LENGTH', 'definition_selection_contract',
    'definition_selection_request_schema', 'definition_selection_values',
    'definition_selection_input', 'definition_selection_origin_id',
]
