"""Inline-or-stored definition selection request contract (Rust-backed)."""

from __future__ import annotations

from typing import Any

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.request_limit_contract import MAX_RUN_INPUT_LENGTH
from lib.request_parser import optional_str


def definition_selection_contract() -> dict: return _rust_call('contracts.definition_selection_contract', {})


def definition_selection_request_schema(*, include_input: bool = False) -> dict:
    return _rust_call('contracts.definition_selection_request_schema', {'include_input': include_input})


def definition_selection_values(body: dict) -> tuple[Any, str]:
    c = definition_selection_contract()
    sid = body.get(c['storedIdField'])
    return (body.get(c['inlineField']), sid if isinstance(sid, str) else '')


def definition_selection_input(body: dict) -> str:
    c = definition_selection_contract()
    return optional_str(body, c['inputField'], default='', max_len=c['inputMaxLength'])


def definition_selection_origin_id(body: dict) -> str:
    v = body.get(definition_selection_contract()['originField'])
    return v.strip() if isinstance(v, str) else ''


__all__ = [
    'MAX_RUN_INPUT_LENGTH', 'definition_selection_contract', 'definition_selection_request_schema',
    'definition_selection_values', 'definition_selection_input', 'definition_selection_origin_id',
]
