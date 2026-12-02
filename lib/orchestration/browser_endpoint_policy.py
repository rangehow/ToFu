"""Browser-only method and response policies for orchestration endpoints (Rust-backed)."""

from __future__ import annotations

from types import MappingProxyType
from typing import Mapping

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.response_required_fields import (
    ORCHESTRATION_RESPONSE_REQUIRED_FIELDS,
)

_POLICY = _rust_call('contracts.browser_endpoint_policy', {})

ORCHESTRATION_RESPONSE_OPTIONS: Mapping[str, str] = MappingProxyType(
    dict(_POLICY['response_options']),
)

ORCHESTRATION_CLIENT_METHODS: Mapping[
    str, tuple[str, str],
] = MappingProxyType({
    key: (pair[0], pair[1])
    for key, pair in _POLICY['client_methods'].items()
})


__all__ = [
    'ORCHESTRATION_CLIENT_METHODS',
    'ORCHESTRATION_RESPONSE_REQUIRED_FIELDS',
    'ORCHESTRATION_RESPONSE_OPTIONS',
]
