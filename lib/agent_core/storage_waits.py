"""Compatibility exports for the neutral storage wait-owner port.

The single definition is :mod:`lib.storage_contracts.waits`; this historical
execution path re-exports the same objects for its existing callers.
"""

from lib.storage_contracts.waits import (
    decline_storage_wait,
    observe_storage_wait,
    storage_wait_owner,
)

__all__ = ['decline_storage_wait', 'observe_storage_wait', 'storage_wait_owner']
