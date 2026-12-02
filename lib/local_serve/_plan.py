"""lib/local_serve/_plan.py — Deterministic engine selection and launch policy (Rust-backed)."""

from __future__ import annotations

from lib.runtime._rust_bridge import call as _rust_call

__all__ = ['ENGINE_SPECS', 'MANAGED_PORT_BASE', 'plan_launch']

_CONSTANTS = _rust_call('local_serve.plan_constants')
MANAGED_PORT_BASE: int = _CONSTANTS['MANAGED_PORT_BASE']
ENGINE_SPECS: dict = _CONSTANTS['ENGINE_SPECS']


def plan_launch(inspection: dict, hardware: dict, *,
                engine: str | None = None,
                port: int = MANAGED_PORT_BASE) -> dict:
    """Build one deterministic launch plan via the pure-Rust engine; never raises."""
    return _rust_call('local_serve.plan_launch', {
        'inspection': inspection,
        'hardware': hardware,
        'engine': engine,
        'port': port,
    })
