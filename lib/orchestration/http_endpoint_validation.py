"""Startup invariants for the orchestration HTTP endpoint registry (Rust-backed)."""

from __future__ import annotations

from typing import Mapping

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.http_endpoint_model import OrchestrationHttpEndpoint


def validate_orchestration_http_endpoints(endpoints: Mapping[str, OrchestrationHttpEndpoint]) -> None:
    _rust_call('contracts.validate_http_endpoints', {'endpoints': {
        k: {
            'route': v.route, 'method': v.method, 'response_contract': v.response_contract,
            'path_args': [list(p) for p in v.path_args], 'query_args': [list(p) for p in v.query_args],
            'body_args': [list(p) for p in v.body_args], 'body_arg': v.body_arg,
            'request_options_arg': v.request_options_arg, 'write_operation': v.write_operation,
            'write_version_arg': v.write_version_arg, 'write_contract_arg': v.write_contract_arg,
        } for k, v in endpoints.items()
    }})


__all__ = ['validate_orchestration_http_endpoints']
