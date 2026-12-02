"""Compatibility exports for the neutral storage failure contract.

The single definition is :mod:`lib.storage_contracts.errors`; this historical
execution path re-exports the same objects for its existing callers.
"""

from lib.storage_contracts.errors import (
    COMMAND_ID_REUSED_MESSAGE,
    ERROR_CODES,
    TRANSIENT_STORAGE_CODES,
    ProjectionRebaseRequired,
    StorageError,
    describe_storage_failure,
    http_status_for_storage_error,
    is_command_id_reuse,
    is_resource_bound_refusal,
    is_transient_storage_error,
)

__all__ = [
    'COMMAND_ID_REUSED_MESSAGE', 'ERROR_CODES', 'StorageError', 'ProjectionRebaseRequired',
    'describe_storage_failure', 'TRANSIENT_STORAGE_CODES', 'is_command_id_reuse',
    'is_resource_bound_refusal', 'is_transient_storage_error', 'http_status_for_storage_error',
]
