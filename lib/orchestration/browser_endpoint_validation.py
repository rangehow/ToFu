"""Invariants for browser policies joined to orchestration HTTP endpoints (Rust-backed)."""

from __future__ import annotations

from typing import Mapping

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.http_endpoint_model import OrchestrationHttpEndpoint


def validate_orchestration_browser_endpoint_policy(
    endpoints: Mapping[str, OrchestrationHttpEndpoint],
    response_options: Mapping[str, str],
    client_methods: Mapping[str, tuple[str, str]],
    response_required_fields: Mapping[str, tuple[str, ...]] | None = None,
) -> None:
    _rust_call('contracts.validate_browser_endpoint_policy', {
        'endpoints': {
            k: {'response_contract': v.response_contract}
            for k, v in endpoints.items()
        },
        'response_options': dict(response_options),
        'client_methods': {k: list(v) for k, v in client_methods.items()},
        'response_required_fields': (
            {k: list(v) for k, v in response_required_fields.items()}
            if response_required_fields is not None else None
        ),
    })


__all__ = ['validate_orchestration_browser_endpoint_policy']
