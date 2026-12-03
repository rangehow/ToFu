"""The loop watchdog's helpers come from their owners, never from ``__main__``.

Windows desktop 0.19.3 started, then exited 1 with
``AttributeError: module '__main__' has no attribute '_fault_dump_limits'``
while Hypercorn ran the Quart startup, so the node never answered and the
desktop link stayed unreachable. Cause: ``desktop/launcher.py:783`` runs
``runpy.run_module('server', run_name='__main__')``, which executes ``server.py``
in a throwaway globals dict, so ``sys.modules['__main__']`` stays bound to the
launcher while ``server.py`` injected ``hooks=sys.modules[__name__]``. The
helpers never lived there — they are defined by
``lib/server/server_fault_watchdog.py`` and ``lib/server_boot/lock.py``.
"""

from __future__ import annotations

import asyncio
import logging
import re
import socket
import sys
import threading
import types
from pathlib import Path

import pytest

from lib.server import server_assembly, server_fault_watchdog
from lib.server.server_loop_watchdog_hooks import (
    HOOK_NAMES,
    provider,
    resolve_loop_watchdog_hooks,
)
from lib.serving_loop_lifecycle import _create_watchdog
from tests.server.test_server_loop_watchdog_lifecycle import _Hooks

pytestmark = pytest.mark.unit


def _launcher_main(monkeypatch) -> types.ModuleType:
    """Bind ``__main__`` to the launcher, as runpy leaves it during launcher boot."""
    launcher = types.ModuleType('__main__')
    launcher.__file__ = 'desktop/launcher.py'
    monkeypatch.setitem(sys.modules, '__main__', launcher)
    return launcher


def _free_port() -> int:
    with socket.socket() as probe:
        probe.bind(('127.0.0.1', 0))
        return probe.getsockname()[1]


def _start_through_composition(hooks, port: int):
    async def exercise():
        watchdog = _create_watchdog(
            asyncio.get_running_loop(),
            threading.Event(),
            host='127.0.0.1',
            port=port,
            hooks=hooks,
            fault_shm_log=None,
            fault_log=None,
            logger=logging.getLogger('test-loop-watchdog-hooks'),
            ready_event=None,
            environ={
                'TOFU_LOOP_STALL_SECS': '30',
                'TOFU_LOOP_HEARTBEAT_SECS': '30',
            },
        )
        try:
            return watchdog
        finally:
            assert await watchdog.stop(timeout=1)

    return asyncio.run(exercise())


def test_launcher_main_namespace_cannot_break_watchdog_arming(monkeypatch):
    """Arming from the composition works even when __main__ is the launcher."""
    _launcher_main(monkeypatch)
    assert not hasattr(sys.modules['__main__'], '_fault_dump_limits')

    watchdog = _start_through_composition(hooks=None, port=_free_port())

    assert watchdog.hooks is provider()
    assert watchdog.active_max_bytes == (
        server_fault_watchdog._fault_dump_limits()['active_bytes'])


def test_explicit_hooks_override_still_wins(monkeypatch):
    """The injection seam keeps working: a complete fake replaces the provider."""
    _launcher_main(monkeypatch)

    watchdog = _start_through_composition(hooks=_Hooks, port=_free_port())

    assert watchdog.hooks is _Hooks
    assert watchdog.active_max_bytes == 1024


def test_provider_serves_exactly_the_helpers_the_watchdog_dereferences():
    served = provider()
    for name in HOOK_NAMES:
        assert callable(getattr(served, name)), name
    assert served._fault_dump_limits is server_fault_watchdog._fault_dump_limits

    source = (
        Path(__file__).resolve().parents[2]
        / 'lib' / 'server' / 'server_loop_watchdog.py'
    ).read_text(encoding='utf-8')
    dereferenced = set(re.findall(r'self\.hooks\.(\w+)', source))
    assert dereferenced
    assert dereferenced - set(HOOK_NAMES) == set()


def test_incomplete_provider_is_rejected_at_the_composition_boundary(monkeypatch):
    """A launcher-shaped namespace fails loudly and names the missing helper."""
    launcher = _launcher_main(monkeypatch)
    with pytest.raises(TypeError) as excinfo:
        resolve_loop_watchdog_hooks(launcher)
    assert '_fault_dump_limits' in str(excinfo.value)


def test_boot_handoff_reaches_the_executing_module_not_a_module_name():
    """The log-aggregate handoff is injected, not resolved by module name.

    ``server.py`` is retired; the Rust server never imports this module. The
    assembly owner still keeps the late-bound callable contract for any
    remaining Python readiness probe, so verify it through ``inject_runtime``
    without requiring a ``server`` module in ``sys.modules``.
    """
    calls: list[str] = []
    server_assembly.inject_runtime(
        boot=lambda _message: None,
        server_log=logging.getLogger('test-boot-handoff'),
        deployment_configuration=None,
        tofu_do_mlock=False,
        project_root=None,
        boot_started_at=0.0,
        start_log_aggregate_runtime_after_recovery=lambda: calls.append('recovered'),
    )

    server_assembly._start_log_aggregate_runtime_after_recovery()

    assert calls == ['recovered']


def test_inject_runtime_refuses_a_non_callable_log_aggregate_hook():
    with pytest.raises(TypeError) as excinfo:
        server_assembly.inject_runtime(
            boot=lambda _message: None,
            server_log=logging.getLogger('test-inject-runtime'),
            deployment_configuration=None,
            tofu_do_mlock=False,
            project_root=None,
            boot_started_at=0.0,
            start_log_aggregate_runtime_after_recovery=None,
        )
    assert 'start_log_aggregate_runtime_after_recovery' in str(excinfo.value)
