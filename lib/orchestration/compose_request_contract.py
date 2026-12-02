"""Canonical request contract for orchestration Composer actions (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.request_limit_contract import (
    MAX_COMPOSE_HISTORY_CONTENT_LENGTH,
    MAX_COMPOSE_HISTORY_ITEMS,
    MAX_COMPOSE_REQUIREMENT_LENGTH,
)


def compose_request_contract() -> dict:
    return _rust_call('contracts.compose_request_contract', {})


def compose_request_schema() -> dict:
    return _rust_call('contracts.compose_request_schema', {})


__all__ = [
    'MAX_COMPOSE_HISTORY_CONTENT_LENGTH', 'MAX_COMPOSE_HISTORY_ITEMS',
    'MAX_COMPOSE_REQUIREMENT_LENGTH', 'compose_request_contract',
    'compose_request_schema',
]
