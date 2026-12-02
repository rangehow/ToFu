"""JSON/OpenAPI schemas derived from the durable-run field registry (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call


def durable_run_contract_schema() -> dict:
    return _rust_call('contracts.durable_run_contract_schema', {})


def durable_run_schema(*, detail: bool = False) -> dict:
    return _rust_call('contracts.durable_run_schema', {'detail': detail})


def durable_run_list_response_schema() -> dict:
    return _rust_call('contracts.durable_run_list_response_schema', {})


def durable_run_read_response_schema() -> dict:
    return _rust_call('contracts.durable_run_read_response_schema', {})


def durable_replay_response_schema(*, missing: bool = False) -> dict:
    from lib.task_replay.task_replay import (
        task_replay_contract,
        task_replay_response_schema,
    )
    if missing:
        return task_replay_response_schema(
            missing=True,
            snapshot_schema=durable_run_schema(detail=True),
            message_required=True,
        )
    caught_up_field = task_replay_contract()['caughtUpField']
    return task_replay_response_schema(
        snapshot_schema=durable_run_schema(detail=True),
        extra_properties={caught_up_field: {'type': 'boolean'}},
        extra_required=(caught_up_field,),
    )


__all__ = [
    'durable_run_contract_schema', 'durable_run_schema',
    'durable_run_list_response_schema', 'durable_run_read_response_schema',
    'durable_replay_response_schema',
]
