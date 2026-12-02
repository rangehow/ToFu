"""Canonical data registry for orchestration HTTP operations (Rust-backed)."""

from __future__ import annotations

from types import MappingProxyType
from typing import Mapping

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.http_endpoint_model import OrchestrationHttpEndpoint
from lib.task_replay.task_replay import task_replay_request_contract


def _pairs(rows: list | None) -> tuple[tuple[str, int], ...]:
    return tuple((str(name), int(idx)) for name, idx in (rows or ()))


_RAW_ENDPOINTS = _rust_call('contracts.http_endpoint_registry', {
    'replay_query_field': task_replay_request_contract()['queryField'],
})

ORCHESTRATION_HTTP_ENDPOINTS: Mapping[
    str, OrchestrationHttpEndpoint,
] = MappingProxyType({
    key: OrchestrationHttpEndpoint(
        route=spec['route'],
        method=spec['method'],
        response_contract=spec['response_contract'],
        path_args=_pairs(spec.get('path_args')),
        query_args=_pairs(spec.get('query_args')),
        body_arg=spec.get('body_arg'),
        body_args=_pairs(spec.get('body_args')),
        request_options_arg=spec.get('request_options_arg'),
        write_operation=spec.get('write_operation'),
        write_version_arg=spec.get('write_version_arg'),
        write_contract_arg=spec.get('write_contract_arg'),
    )
    for key, spec in _RAW_ENDPOINTS.items()
})


__all__ = ['ORCHESTRATION_HTTP_ENDPOINTS']
