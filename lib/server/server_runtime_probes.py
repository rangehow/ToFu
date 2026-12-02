"""Cheap host-pressure probes used by the event-loop watchdog."""

from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import Any

from lib.observability import record_runtime_probe_failure
from lib.runtime._rust_bridge import call as _rust_call


def _read_loadavg() -> str:
    with open('/proc/loadavg', encoding='ascii') as handle:
        return handle.read().split()[0]


def _read_cgroup_pressure() -> Mapping[str, Any] | None:
    from lib.cgroup_guard import pressure

    return pressure()


def stall_pressure_context(
    *, loadavg_reader: Callable[[], str] | None = None,
    pressure_reader: Callable[[], Mapping[str, Any] | None] | None = None,
) -> str:
    """Return a compact, non-raising host-pressure snapshot."""
    load1, raw_pct, effective_pct = None, None, None
    try:
        load1 = (loadavg_reader or _read_loadavg)() or None
    except Exception:
        record_runtime_probe_failure('loadavg')

    try:
        reading = (pressure_reader or _read_cgroup_pressure)()
        if reading:
            raw_pct = float(reading['pct'])
            eff = reading.get('effective_pct')
            effective_pct = None if eff is None else float(eff)
    except Exception:
        record_runtime_probe_failure('cgroup_memory')

    return _rust_call('server.misc.format_stall_pressure', {
        'load1': load1, 'pct': raw_pct, 'effective_pct': effective_pct,
    })


__all__ = ['stall_pressure_context']
