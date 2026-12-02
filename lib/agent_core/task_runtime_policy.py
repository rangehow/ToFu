"""Launch-derived residency policy for in-process task replay (Rust-backed)."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
import os

from lib.agent_core import _rust_bridge
from runtime_guards import resolve_resource_budget

_MIB = 1024 * 1024


@dataclass(frozen=True, slots=True)
class TaskRuntimeRetentionBudget:
    """Finite registry and per-task replay residency envelope."""

    task_capacity: int
    event_capacity: int
    replay_byte_capacity: int
    event_max_bytes: int

    @property
    def replay_hard_capacity(self) -> int:
        """Maximum bytes one task can retain, including one large event."""
        return max(self.replay_byte_capacity, self.event_max_bytes)


def resolve_task_runtime_retention_budget(
    environment: Mapping[str, str] | None = None,
) -> TaskRuntimeRetentionBudget:
    """Resolve task replay limits from the existing launch-time profile via Rust."""
    env = os.environ if environment is None else environment
    registry_capacity = resolve_resource_budget(
        'TOFU_BROWSER_CLIENT_REGISTRY_CAPACITY', env, minimum=16, maximum=4_096
    )
    active_task_capacity = resolve_resource_budget(
        'TOFU_MAX_INFLIGHT_TASKS', env, minimum=1, maximum=256
    )
    raw = _rust_bridge.call(
        'task_runtime_retention_budget',
        {
            'registry_capacity': registry_capacity,
            'active_task_capacity': active_task_capacity,
            'task_cap_env': env.get('TOFU_TASK_RUNTIME_TASK_CAPACITY'),
            'event_cap_env': env.get('TOFU_TASK_RUNTIME_EVENT_CAPACITY'),
            'replay_mib_env': env.get('TOFU_TASK_RUNTIME_REPLAY_MAX_MIB'),
            'event_max_mib_env': env.get('TOFU_TASK_RUNTIME_EVENT_MAX_MIB'),
        },
        sanitize=True,
        nonjson_as_null=True,
    )
    return TaskRuntimeRetentionBudget(
        task_capacity=int(raw['task_capacity']),
        event_capacity=int(raw['event_capacity']),
        replay_byte_capacity=int(raw['replay_byte_capacity']),
        event_max_bytes=int(raw['event_max_bytes']),
    )


def resolve_chat_task_terminal_ttl_seconds(
    environment: Mapping[str, str] | None = None,
) -> int:
    """Resolve the hot chat terminal-record lifetime from launch policy."""
    env = os.environ if environment is None else environment
    return resolve_resource_budget(
        'TOFU_CHAT_TASK_TERMINAL_TTL_SECONDS', env, minimum=60, maximum=86_400
    )


__all__ = [
    'TaskRuntimeRetentionBudget',
    'resolve_chat_task_terminal_ttl_seconds',
    'resolve_task_runtime_retention_budget',
]
