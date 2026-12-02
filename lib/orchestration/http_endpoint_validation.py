"""Startup invariants for the orchestration HTTP endpoint registry (Rust-backed)."""

from __future__ import annotations

from typing import Mapping

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.http_endpoint_model import OrchestrationHttpEndpoint


def _serialize_endpoint(ep: OrchestrationHttpEndpoint) -> dict:
    return {
        'route': ep.route,
        'method': ep.method,
        'response_contract': ep.response_contract,
        'path_args': [list(p) for p in ep.path_args],
        'query_args': [list(p) for p in ep.query_args],
        'body_args': [list(p) for p in ep.body_args],
        'body_arg': ep.body_arg,
        'request_options_arg': ep.request_options_arg,
        'write_operation': ep.write_operation,
        'write_version_arg': ep.write_version_arg,
        'write_contract_arg': ep.write_contract_arg,
    }


def validate_orchestration_http_endpoints(
    endpoints: Mapping[str, OrchestrationHttpEndpoint],
) -> None:
    _rust_call('contracts.validate_http_endpoints', {
        'endpoints': {k: _serialize_endpoint(v) for k, v in endpoints.items()},
    })


__all__ = ['validate_orchestration_http_endpoints']
