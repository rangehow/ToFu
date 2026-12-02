"""Browser response-field policy derived from backend-owned wire schemas (Rust-backed)."""

from __future__ import annotations

from types import MappingProxyType
from typing import Mapping

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.authoring_contract_schema import (
    authoring_contract_response_schema,
)
from lib.orchestration.durable_run_wire_schema import (
    durable_replay_response_schema,
)
from lib.task_replay.task_replay import live_task_replay_response_schema

_RAW_FIELDS = _rust_call('contracts.response_required_fields', {
    'run_poll_required': list(live_task_replay_response_schema()['required']),
    'task_events_required': list(durable_replay_response_schema()['required']),
    'authoring_contract_required': list(
        authoring_contract_response_schema()['required']),
})

ORCHESTRATION_RESPONSE_REQUIRED_FIELDS: Mapping[
    str, tuple[str, ...],
] = MappingProxyType({k: tuple(v) for k, v in _RAW_FIELDS.items()})

__all__ = ['ORCHESTRATION_RESPONSE_REQUIRED_FIELDS']
