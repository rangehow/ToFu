"""Single provider of the helpers the loop-stall watchdog dereferences.

``LoopWatchdog`` (``lib/server/server_loop_watchdog.py``) receives these pure
helpers through an injected ``hooks`` object so its focused tests can supply
fakes. Production injects THIS provider: the helpers are owned by
``lib/server/server_fault_watchdog.py`` (fault-sink budgets, stall decisions,
frame extraction, listener probes) and ``lib/server_boot/lock.py`` (heartbeat
persistence). No entry-point module owns them.

It must never be resolved as ``sys.modules[__name__]`` from the entry point.
The desktop distribution starts the server as ``desktop/launcher.py`` →
``runpy.run_module('server', run_name='__main__')`` (``desktop/launcher.py:783``),
which runs ``server.py`` in a throwaway globals dict, so ``sys.modules
['__main__']`` stays bound to the launcher. Reading the helpers from there made
``LoopWatchdog.start`` raise ``AttributeError: module '__main__' has no
attribute '_fault_dump_limits'``; Hypercorn aborted the lifespan, the server
process exited 1 and the desktop node never became ready (Windows 0.19.3).
"""

from __future__ import annotations

from types import SimpleNamespace
from typing import Any

from lib.server import server_fault_watchdog as _fault_watchdog
from lib.server_boot.lock import _write_heartbeat


# Every attribute ``LoopWatchdog`` reaches through ``self.hooks``:
# ``tests/server/test_loop_watchdog_hooks_provider.py`` fails when the watchdog
# starts dereferencing one that is not listed here.
HOOK_NAMES = (
    '_extract_loop_top_frame',
    '_fault_dump_limits',
    '_listener_death_decide',
    '_loop_stall_decide',
    '_port_bound',
    '_reset_fault_sink',
    '_stall_pressure_context',
    '_write_heartbeat',
)

_PROVIDER = SimpleNamespace(
    _extract_loop_top_frame=_fault_watchdog._extract_loop_top_frame,
    _fault_dump_limits=_fault_watchdog._fault_dump_limits,
    _listener_death_decide=_fault_watchdog._listener_death_decide,
    _loop_stall_decide=_fault_watchdog._loop_stall_decide,
    _port_bound=_fault_watchdog._port_bound,
    _reset_fault_sink=_fault_watchdog._reset_fault_sink,
    _stall_pressure_context=_fault_watchdog._stall_pressure_context,
    _write_heartbeat=_write_heartbeat,
)


def provider() -> Any:
    """Return the production provider object handed to ``LoopWatchdog``."""
    return _PROVIDER


def resolve_loop_watchdog_hooks(hooks: Any = None) -> Any:
    """Return ``hooks`` when it serves every helper, else the default provider.

    A provider missing a helper used to fail as an ``AttributeError`` inside the
    watchdog, after Hypercorn had committed to startup. Rejecting it here names
    the missing helpers at the composition boundary instead.
    """
    resolved = _PROVIDER if hooks is None else hooks
    missing = [
        name for name in HOOK_NAMES
        if not callable(getattr(resolved, name, None))
    ]
    if missing:
        raise TypeError(
            'loop watchdog hooks %r do not serve %s; use '
            'lib.server.server_loop_watchdog_hooks.provider() or pass a '
            'complete fake' % (resolved, ', '.join(missing)))
    return resolved


__all__ = ['HOOK_NAMES', 'provider', 'resolve_loop_watchdog_hooks']
