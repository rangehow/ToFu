"""Executable field registry and snapshot projection for durable runs (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.wire_formats import DURABLE_RUN_FORMAT

DURABLE_RUN_HEADER_FIELDS = (
    'id', 'orch_id', 'name', 'status', 'terminal', 'final', 'error',
    'created_by', 'created_at', 'updated_at', 'finished_at',
)
DURABLE_RUN_DETAIL_FIELDS = (*DURABLE_RUN_HEADER_FIELDS, 'definition', 'input')
DURABLE_RUN_OPTIONAL_FIELDS = ('outcome',)
DURABLE_RUN_LIST_PAGE_FIELDS = ('limit', 'has_more', 'next_limit')


def durable_run_list_envelope_contract() -> dict:
    return _rust_call('contracts.durable_run_list_envelope_contract', {})


def project_durable_run_snapshot(values: dict, *, detail: bool) -> dict:
    try:
        return _rust_call('contracts.project_durable_run_snapshot', {
            'values': values, 'detail': detail,
        })
    except ValueError as exc:
        if str(exc).startswith('missing durable run field: '):
            raise KeyError(str(exc).split(': ', 1)[1]) from exc
        raise


def durable_run_contract() -> dict:
    return _rust_call('contracts.durable_run_contract', {})


__all__ = [
    'DURABLE_RUN_FORMAT', 'DURABLE_RUN_HEADER_FIELDS',
    'DURABLE_RUN_DETAIL_FIELDS', 'DURABLE_RUN_OPTIONAL_FIELDS',
    'DURABLE_RUN_LIST_PAGE_FIELDS', 'durable_run_list_envelope_contract',
    'durable_run_contract', 'project_durable_run_snapshot',
]
