"""Push file-segment and idle worker reuse hints and per-socket event bound (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
import os

from lib.agent_core import _rust_bridge
from runtime_guards import resolve_resource_budget


@dataclass(frozen=True, slots=True)
class PushBudget:
    spool_segment_bytes: int
    worker_reuse_target: int


def resolve_push_budget(environment: Mapping[str, str] | None = None) -> PushBudget:
    env = os.environ if environment is None else environment
    registry = resolve_resource_budget(
        'TOFU_BROWSER_CLIENT_REGISTRY_CAPACITY', env, minimum=16, maximum=4096
    )
    workers = resolve_resource_budget('TOFU_SYNC_WORKERS', env, minimum=1, maximum=512)
    raw = _rust_bridge.call(
        'push_resolve_budget',
        {'registry_capacity': registry, 'sync_workers': workers},
    )
    return PushBudget(
        spool_segment_bytes=int(raw['spool_segment_bytes']),
        worker_reuse_target=int(raw['worker_reuse_target']),
    )


def resolve_push_event_queue_capacity(
    environment: Mapping[str, str] | None = None,
) -> int:
    """Return the bound for one socket's reconstructible event backlog via Rust."""
    env = os.environ if environment is None else environment
    raw_override = env.get('TOFU_PUSH_EVENT_QUEUE_CAPACITY')
    return int(
        _rust_bridge.call(
            'push_resolve_queue_capacity',
            {'raw_override': None if raw_override is None else str(raw_override)},
        )
    )
