"""Typed resource declarations and owned-release protocol; no runtime imports."""
from __future__ import annotations

from dataclasses import dataclass, field
from functools import lru_cache
import json
from pathlib import Path
import threading
from typing import Callable

from lib.server_boot._tail_bridge import call as _tail_call


@lru_cache(maxsize=1)
def catalog_document() -> dict:
    return json.loads((Path(__file__).resolve().parents[2] / 'contracts/resource_policy_v1.json').read_text())


@dataclass(frozen=True)
class ResourceSample:
    capacity: int
    used: int = 0
    waiting: int = 0
    completed: int = 0
    errors: int = 0
    blocked: int = 0
    pressure: bool = False
    ceiling: int | None = None


@dataclass(frozen=True)
class ResourceOwner:
    owner_user_id: int
    task_id: str

    def __post_init__(self):
        _tail_call('resource_control.validate_owner', {
            'owner_user_id': self.owner_user_id, 'task_id': self.task_id,
        }, sanitize=True, strict=False)


@dataclass
class ResourcePort:
    read: Callable[[], ResourceSample]
    resize: Callable[[int], None]
    minimum: int
    maximum: int
    acquire: Callable | None = None
    automatic: bool = True


@dataclass(frozen=True)
class ResourcePlan:
    revision: int
    changes: tuple[tuple[str, int], ...]
    reason: str
    controller_id: str


class ResourceLease:
    def __init__(self, resource_id: str, owner: ResourceOwner, release: Callable):
        self.resource_id, self.owner, self._release = resource_id, owner, release
        self._lock, self._released = threading.Lock(), False

    def release(self):
        with self._lock:
            if self._released:
                return False
            result = self._release()
            self._released = True
            return result

    def __enter__(self):
        return self

    def __exit__(self, *_exc):
        self.release()


@dataclass
class ResourceState:
    port: ResourcePort
    desired: int
    effective: int
    reason: str = 'launch'
    status: str = 'applied'
    last_change: float = float('-inf')
    backoff_until: float = 0
    healthy_samples: int = 0
    previous_sample: ResourceSample | None = None
    previous_time: float = 0
    completion_rate: float = 0
    trial: tuple[int, float, int, float] | None = None
    sample: ResourceSample = field(default_factory=lambda: ResourceSample(0))
