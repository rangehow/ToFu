"""Canonical data registry for orchestration HTTP operations (Rust-backed)."""

from __future__ import annotations

from types import MappingProxyType
from typing import Mapping

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.http_endpoint_model import OrchestrationHttpEndpoint
from lib.task_replay.task_replay import task_replay_request_contract

def _pairs(rows: list | None) -> tuple[tuple[str, int], ...]:
    return tuple((str(n), int(i)) for n, i in (rows or ()))

_RAW_ENDPOINTS = _rust_call('contracts.http_endpoint_registry', {
    'replay_query_field': task_replay_request_contract()['queryField'],
})
ORCHESTRATION_HTTP_ENDPOINTS: Mapping[str, OrchestrationHttpEndpoint] = MappingProxyType({
    k: OrchestrationHttpEndpoint(
        route=s['route'], method=s['method'], response_contract=s['response_contract'],
        path_args=_pairs(s.get('path_args')), query_args=_pairs(s.get('query_args')),
        body_arg=s.get('body_arg'), body_args=_pairs(s.get('body_args')),
        request_options_arg=s.get('request_options_arg'), write_operation=s.get('write_operation'),
        write_version_arg=s.get('write_version_arg'), write_contract_arg=s.get('write_contract_arg'),
    ) for k, s in _RAW_ENDPOINTS.items()
})

__all__ = ['ORCHESTRATION_HTTP_ENDPOINTS']
