"""Pure private worker entry witnesses shared by application and SQL storage.

Witness validation executes in pure Rust (`packages/tofu-storage-ops`).
"""

from collections.abc import Mapping

from lib.storage._ops_rust_bridge import call as _ops_call
from lib.storage.errors import StorageError
from lib.storage.generated_worker_job_contract import (
    WORKER_EXECUTION_CONFIG_KEY,
    WORKER_EXECUTION_PROCESS_FIELDS,
    WORKER_EXECUTION_WITNESS_FORMAT,
)


def _map_storage_error(error_type, message, code, detail):
    del detail
    if error_type == 'StorageError':
        return StorageError(code or 'database_protocol_error', message)
    return None


def execution_witness(process, claim):
    if not isinstance(claim, Mapping):
        raise StorageError('database_protocol_error', 'Worker entry requires its exact claim')
    if process is not None and not isinstance(process, Mapping):
        raise StorageError('database_protocol_error', 'Invalid worker process identity')
    try:
        return _ops_call(
            'storage.worker_execution.witness',
            {
                'claim': dict(claim),
                'process': None if process is None else dict(process),
                'format': WORKER_EXECUTION_WITNESS_FORMAT,
                'process_fields': sorted(WORKER_EXECUTION_PROCESS_FIELDS),
            },
            error_mapper=_map_storage_error,
        )
    except (TypeError, ValueError) as exc:
        raise StorageError('database_protocol_error', 'Invalid worker process identity') from exc


__all__ = ['execution_witness', 'WORKER_EXECUTION_CONFIG_KEY']
