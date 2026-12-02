"""Compatibility exports for the neutral storage event-budget policy.

The single definition is :mod:`lib.storage_contracts.event_policy`; this
historical execution path re-exports the same objects for its existing callers.
"""

from lib.storage_contracts.event_policy import (
    STORAGE_EVENT_BATCH_FRAME_HARD_MIB,
    STORAGE_EVENT_BATCH_MAX_EVENTS,
    STORAGE_EVENT_FRAME_HEADROOM_BYTES,
    StorageEventBudget,
    resolve_storage_event_budget,
)

__all__ = [
    'STORAGE_EVENT_BATCH_FRAME_HARD_MIB',
    'STORAGE_EVENT_BATCH_MAX_EVENTS',
    'STORAGE_EVENT_FRAME_HEADROOM_BYTES',
    'StorageEventBudget',
    'resolve_storage_event_budget',
]
