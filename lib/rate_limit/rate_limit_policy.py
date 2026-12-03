"""Launch-probed resident budgets for process-local rate-limit state (pure-Rust backed)."""

from __future__ import annotations

from lib.server_boot._tail_bridge import call as _tail_call
from runtime_guards import resolve_resource_budget

RATE_LIMIT_MEMORY_BUCKET_HARD_CAPACITY = 16_384
RATE_LIMIT_MEMORY_EVENT_HARD_CAPACITY = 1_048_576
RATE_LIMIT_MEMORY_EVENTS_PER_BUCKET_BUDGET = 128


def rate_limit_memory_bucket_capacity() -> int:
    return resolve_resource_budget('TOFU_RATE_LIMIT_MEMORY_BUCKET_CAPACITY', minimum=64, maximum=RATE_LIMIT_MEMORY_BUCKET_HARD_CAPACITY)


def rate_limit_memory_event_capacity(bucket_capacity: int | None = None) -> int:
    resolved = rate_limit_memory_bucket_capacity() if bucket_capacity is None else int(bucket_capacity)
    return int(_tail_call('rate_limit.event_capacity', {'bucket_capacity': resolved}))


__all__ = [
    'RATE_LIMIT_MEMORY_BUCKET_HARD_CAPACITY', 'RATE_LIMIT_MEMORY_EVENT_HARD_CAPACITY',
    'RATE_LIMIT_MEMORY_EVENTS_PER_BUCKET_BUDGET',
    'rate_limit_memory_bucket_capacity', 'rate_limit_memory_event_capacity',
]
