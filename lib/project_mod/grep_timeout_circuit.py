"""Owner-scoped cooldown for directory grep scans proven too slow.

Single-path pure-Rust implementation backed by ``packages/tofu-project``
via ``lib.project_mod._rust_bridge`` (zero Python fallback).
"""

from __future__ import annotations

from dataclasses import dataclass
import os
import time

from lib.project_mod import _rust_bridge

_DEFAULT_COOLDOWN_SECONDS = 300.0
_MAX_COOLDOWN_SECONDS = 900.0
_DEFAULT_ENTRY_CAPACITY = 256
_MAX_ENTRY_CAPACITY = 1024


@dataclass(frozen=True)
class CircuitDecision:
    """Evidence returned for one fast rejection."""

    remaining_seconds: float
    rejection_count: int

    @property
    def should_log(self) -> bool:
        """Log first/power-of-two rejections without unbounded log growth."""
        count = self.rejection_count
        return count == 1 or count & (count - 1) == 0


def _env_float(name: str, default: float, maximum: float) -> float:
    try:
        value = float(os.environ.get(name, '') or default)
    except (TypeError, ValueError):
        return default
    return max(0.0, min(maximum, value))


def _env_int(name: str, default: int, maximum: int) -> int:
    try:
        value = int(os.environ.get(name, '') or default)
    except (TypeError, ValueError):
        return default
    return max(1, min(maximum, value))


def cooldown_seconds() -> float:
    """Configured cooldown; zero is the explicit circuit kill switch."""
    return _env_float(
        'TOFU_GREP_TIMEOUT_COOLDOWN_S',
        _DEFAULT_COOLDOWN_SECONDS,
        _MAX_COOLDOWN_SECONDS,
    )


def entry_capacity() -> int:
    """Process-wide retained-state capacity with a non-bypassable ceiling."""
    return _env_int(
        'TOFU_GREP_TIMEOUT_CIRCUIT_ENTRIES',
        _DEFAULT_ENTRY_CAPACITY,
        _MAX_ENTRY_CAPACITY,
    )


def _norm_owner(owner_user_id) -> str | None:
    if owner_user_id is None:
        return None
    text = str(owner_user_id)
    return None if text.strip() == '' else text


def _norm_target(target: str) -> str:
    return os.path.normcase(os.path.abspath(target))


def check(owner_user_id, target: str, include: str | None = None,
          *, now: float | None = None) -> CircuitDecision | None:
    """Return cooldown evidence for an equivalent live scan, else None."""
    owner = _norm_owner(owner_user_id)
    cooldown = cooldown_seconds()
    if owner is None or cooldown <= 0:
        return None
    observed_at = time.monotonic() if now is None else float(now)
    res = _rust_bridge.call('grep_circuit_check', {
        'owner': owner,
        'target': _norm_target(target),
        'include': include,
        'now': observed_at,
        'cooldown_s': cooldown,
        'capacity': entry_capacity(),
    })
    if res is None:
        return None
    return CircuitDecision(
        remaining_seconds=float(res['remaining_seconds']),
        rejection_count=int(res['rejection_count']),
    )


def record_timeout(owner_user_id, target: str, include: str | None = None,
                   *, now: float | None = None) -> None:
    """Open or extend the bounded cooldown after a real backend timeout."""
    owner = _norm_owner(owner_user_id)
    cooldown = cooldown_seconds()
    if owner is None or cooldown <= 0:
        return
    observed_at = time.monotonic() if now is None else float(now)
    _rust_bridge.call('grep_circuit_record_timeout', {
        'owner': owner,
        'target': _norm_target(target),
        'include': include,
        'now': observed_at,
        'cooldown_s': cooldown,
        'capacity': entry_capacity(),
    })


def record_success(owner_user_id, target: str, include: str | None = None) -> None:
    """Clear old slow-root evidence after an equivalent search succeeds."""
    owner = _norm_owner(owner_user_id)
    if owner is None:
        return
    _rust_bridge.call('grep_circuit_record_success', {
        'owner': owner,
        'target': _norm_target(target),
        'include': include,
    })


def snapshot(*, now: float | None = None) -> dict[str, int | float]:
    """Return content-free resource evidence for tests and diagnostics."""
    observed_at = time.monotonic() if now is None else float(now)
    return _rust_bridge.call('grep_circuit_snapshot', {
        'now': observed_at,
        'cooldown_s': cooldown_seconds(),
        'capacity': entry_capacity(),
    })


def _reset_for_tests() -> None:
    _rust_bridge.call('grep_circuit_reset')
