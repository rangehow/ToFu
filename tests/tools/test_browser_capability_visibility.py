"""Browser tool visibility follows the registry's retention boundary, not its
15 s route window.

A missed poll must not add/remove the whole family (about 3.7k schema tokens):
that changed the provider ``tools`` array and re-billed the prompt prefix after
it, with no capability change. Route health stays the registry's 15 s window —
visibility never grants a route.
"""
from __future__ import annotations

import hashlib
import json
from types import SimpleNamespace

import pytest

from lib.browser import availability, queue
from lib.browser.queue import _registry
from lib.tools.registry import ToolContext, assemble_tool_list

pytestmark = pytest.mark.unit

NOW = 1_800_000_000.0


@pytest.fixture
def registry(monkeypatch):
    """One owner-scoped device whose last poll the test moves in time."""
    clients = {'device-1': {'client_id': 'device-1', 'last_poll': NOW,
                            'first_seen': NOW, 'poll_count': 1,
                            'owner_user_id': '7'}}
    monkeypatch.setattr(_registry, 'time', SimpleNamespace(
        time=lambda: NOW, monotonic=lambda: NOW))
    monkeypatch.setattr(_registry, '_clients', clients)

    def poll_age(seconds):
        clients['device-1']['last_poll'] = NOW - seconds

    return poll_age


def _surface_names():
    """The assembled tool surface for one owner, independent of storage."""
    ctx = ToolContext(
        cfg={'_storageFreeRuntime': True}, task_id='surface-test',
        project_path='', project_enabled=False, search_mode='off',
        search_enabled=False, fetch_enabled=False, code_exec_enabled=False,
        browser_enabled=True, desktop_enabled=False, owner_user_id=7)
    tools, _ = assemble_tool_list(ctx)
    return [(tool.get('function') or {}).get('name') for tool in tools]


def _sha(names):
    return hashlib.sha256(json.dumps(names).encode()).hexdigest()


def test_one_missed_poll_cannot_add_or_remove_the_browser_family(registry):
    registry(0)
    live = _surface_names()
    registry(16)          # past the 15 s route window, inside registry retention
    missed = _surface_names()
    registry(299)
    oldest_retained = _surface_names()

    assert 'browser_navigate' in live
    assert _sha(live) == _sha(missed) == _sha(oldest_retained)
    # The boundary is the registry's existing reclamation point, not a new knob.
    registry(_registry.CLIENT_RETENTION_S + 1)
    reclaimed = _surface_names()
    assert 'browser_navigate' not in reclaimed
    assert _sha(reclaimed) != _sha(live)


def test_route_health_keeps_its_own_15s_semantics(registry):
    registry(10)
    assert availability.browser_extension_availability(7)['available'] is True
    assert availability.browser_capability_available(7) is True

    registry(20)
    # Visibility (next Turn's surface) holds; a command cannot be placed now.
    assert availability.browser_capability_available(7) is True
    assert availability.browser_extension_availability(7)['available'] is False
    assert availability.browser_extension_availability(7)['reason_code'] == (
        'browser_extension_disconnected')
    assert queue.get_connected_clients(owner_user_id='7') == []
    assert queue.wait_for_connected_clients(owner_user_id='7', timeout=0) == []

    registry(_registry.CLIENT_RETENTION_S + 1)
    assert availability.browser_capability_available(7) is False


def test_stable_surface_keeps_the_capability_usable_while_live(registry):
    registry(5)
    names = _surface_names()
    assert 'browser_navigate' in names
    clients = queue.get_connected_clients(owner_user_id='7')
    assert [row['client_id'] for row in clients] == ['device-1']
    assert queue.is_extension_connected('device-1', owner_user_id='7') is True


def test_ownerless_and_foreign_devices_stay_invisible(registry):
    assert availability.browser_capability_available(0) is False
    assert availability.browser_capability_available(8) is False
    registry(_registry.CLIENT_RETENTION_S + 1)
    assert 'browser_navigate' not in _surface_names()