"""Minimal transferable red tests for the fetch-cache owner.

Explicit-only: no ``test_`` filename prefix, so the default suite ignores it.
Requires the adjacent ``fetch_owner_scope_rig.py`` fixture module. Each case is
a security expectation against the real MCP/host entry point and real isolated
cache; the current product is expected to fail. Do not invert these assertions
into a green description of the leak.

Run explicitly (expected: 7 failed):

    PYTHONPATH="$PWD:$PWD/packages/tofu-search" .venv/bin/python3 -m pytest \
      -q -s -p no:cacheprovider tests/search/fetch_owner_scope_minimal_spec.py
"""
from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))
from fetch_owner_scope_rig import rig  # noqa: E402

pytestmark = pytest.mark.unit


def test_cross_owner_positive_mcp_preview(rig):
    state, call, _search = rig
    state.route = 'auth'
    first = call('A')
    other = call('B')
    assert first['A'] and not other['A'] and other['cache_hits'] == 0
    assert other['B'] and other['auth_request'] == 1


def test_cross_owner_search_candidate_preview(rig):
    state, call, search = rig
    state.route = 'auth'
    first = call('A')
    other = search('B')
    assert first['A'] and not other['A'] and other['cache_hits'] == 0
    assert other['B'] and other['auth_request'] == 1


def test_device_change_does_not_reuse_other_browser_session(rig):
    state, call, _search = rig
    state.route = 'browser'
    state.device_versions[('A', 'device-A2')] = 'v2'
    first = call('A', device='device-A1')
    changed = call('A', device='device-A2')
    assert first['v1'] and changed['v2'] and changed['cache_hits'] == 0
    assert changed['browser_request'] == 1


def test_delegated_browser_denial_does_not_reuse_owner_preview(rig):
    from lib.search.browser_scope import owner_browser_refusal

    state, call, _search = rig
    state.route = 'browser'
    first = call('A')
    refusal = owner_browser_refusal({'_parentTaskId': 'synthetic-parent'})
    assert refusal == 'delegated_subagent'
    denied = call('A', refusal=refusal)
    assert first['A'] and not denied['A'] and denied['cache_hits'] == 0
    assert denied['browser_request'] == 0


@pytest.mark.parametrize('route', ['auth', 'browser', 'reader'])
def test_rotated_or_revoked_credential_does_not_reuse_private_view(rig, route):
    state, call, _search = rig
    state.route = route
    first = call('A')
    state.authorized['A'] = 'v2'
    rotated = call('A')
    assert first['v1'] and rotated['v2'] and not rotated['v1']
    assert rotated['cache_hits'] == 0
    del state.authorized['A']
    revoked = call('A')
    assert revoked['cache_hits'] == 0 and revoked['reason'] == 'http_403'
