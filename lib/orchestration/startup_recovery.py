"""Process-start recovery for durable orchestration run headers (Rust-backed)."""

from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass

from lib.orchestration._rust_bridge import call as _rust_call
from lib.storage.client import StorageClient


@dataclass(frozen=True)
class BootRetirement:
    retired: int
    candidates: tuple


def _validate_candidates(value) -> tuple:
    validated = _rust_call('recovery.validate_boot_retirement', {'result': {'retired': 0, 'candidates': value}})
    return tuple(validated['candidates'])


def retire_interrupted_orchestration_runs_detailed(
    *, error: dict | str, client: Callable[..., StorageClient] | None = None,
) -> BootRetirement:
    if client is None:
        from lib.storage import get_storage_client
        client = get_storage_client
    result = client(write=True).maintenance('orchestration.run.retire_interrupted_all', {'error': error})
    validated = _rust_call('recovery.validate_boot_retirement', {'result': result})
    return BootRetirement(retired=int(validated['retired']), candidates=tuple(validated['candidates']))


def retire_interrupted_orchestration_runs(
    *, error: dict | str, client: Callable[..., StorageClient] | None = None,
) -> int:
    return retire_interrupted_orchestration_runs_detailed(error=error, client=client).retired


__all__ = ['BootRetirement', 'retire_interrupted_orchestration_runs', 'retire_interrupted_orchestration_runs_detailed']
