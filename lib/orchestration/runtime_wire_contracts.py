"""Versioned identity contract for ephemeral and durable runtime starts (Rust-backed)."""

from __future__ import annotations

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.wire_formats import RUNTIME_START_FORMAT

RUNTIME_START_KINDS = ('ephemeral', 'durable')


def runtime_start_contract() -> dict:
    return _rust_call('contracts.runtime_start_contract', {})


def runtime_start_contract_schema() -> dict:
    return _rust_call('contracts.runtime_start_contract_schema', {})


def runtime_start_identity_schema(kind: str) -> dict:
    return _rust_call('contracts.runtime_start_identity_schema', {'kind': kind})


def run_start_response_schema(kind: str) -> dict:
    return _rust_call('contracts.run_start_response_schema', {'kind': kind})


def project_runtime_start(runtime_id: str, kind: str) -> dict:
    return _rust_call('contracts.project_runtime_start', {
        'runtime_id': str(runtime_id or ''), 'kind': str(kind or ''),
    })


__all__ = [
    'RUNTIME_START_FORMAT', 'RUNTIME_START_KINDS',
    'runtime_start_contract', 'runtime_start_contract_schema',
    'runtime_start_identity_schema', 'run_start_response_schema',
    'project_runtime_start',
]
