"""Validated browser projection of canonical orchestration endpoints (Rust-backed)."""

from __future__ import annotations

from typing import Mapping

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.browser_endpoint_policy import (
    ORCHESTRATION_CLIENT_METHODS, ORCHESTRATION_RESPONSE_OPTIONS,
    ORCHESTRATION_RESPONSE_REQUIRED_FIELDS,
)
from lib.orchestration.browser_endpoint_validation import validate_orchestration_browser_endpoint_policy
from lib.orchestration.http_endpoint_contract import orchestration_http_endpoint_dicts, orchestration_http_endpoints

validate_orchestration_browser_endpoint_policy(
    orchestration_http_endpoints(), ORCHESTRATION_RESPONSE_OPTIONS,
    ORCHESTRATION_CLIENT_METHODS, ORCHESTRATION_RESPONSE_REQUIRED_FIELDS,
)


def _browser_contracts() -> dict:
    from lib.generated_api_v4_constants import API_MAJOR
    return _rust_call('service.browser_request_contracts', {
        'endpoints': orchestration_http_endpoint_dicts(),
        'response_options': dict(ORCHESTRATION_RESPONSE_OPTIONS),
        'client_methods': {k: list(v) for k, v in ORCHESTRATION_CLIENT_METHODS.items()},
        'required_fields': {k: list(v) for k, v in ORCHESTRATION_RESPONSE_REQUIRED_FIELDS.items()},
        'api_major': int(API_MAJOR),
    })


def orchestration_response_options() -> Mapping[str, str]:
    return ORCHESTRATION_RESPONSE_OPTIONS


def orchestration_response_contract_dicts() -> dict[str, dict[str, object]]:
    return _browser_contracts()['response_contracts']


def orchestration_client_methods() -> Mapping[str, tuple[str, str]]:
    return ORCHESTRATION_CLIENT_METHODS


def orchestration_browser_request_contract_dicts() -> dict[str, dict[str, object]]:
    return _browser_contracts()['request_contracts']


__all__ = [
    'orchestration_browser_request_contract_dicts', 'orchestration_client_methods',
    'orchestration_response_contract_dicts', 'orchestration_response_options',
]
