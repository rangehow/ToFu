"""Explicit-only failing specification of the current fetch-cache behavior.

Not collected by the default suite: the filename has no ``test_`` prefix. Every
case here is a security expectation against the real MCP/host entry point, real
``fetch/core.py`` pipeline and real isolated ``_FetchCache`` instance. The
current URL-only cache is expected to fail these cases; they must stay red until
the owning fix lands, never be rewritten as green assertions of the leak.

Run explicitly (expected: 18 failed):

    PYTHONPATH="$PWD:$PWD/packages/tofu-search" .venv/bin/python3 -m pytest \
      -q -s -p no:cacheprovider tests/search/fetch_owner_scope_current_behavior_spec.py

The synthetic markers are A-only/B-only ids and device labels; no real
credential, user data, DNS or network is used. The shared fixture is
``fetch_owner_scope_rig.py``.
"""
from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))
from fetch_owner_scope_rig import rig  # noqa: E402

pytestmark = pytest.mark.unit


@pytest.mark.parametrize('route', ['auth', 'browser', 'reader'])
@pytest.mark.parametrize('b_authenticated', [True, False], ids=['B-authenticated', 'B-anonymous'])
def test_positive_tool_preview_is_partitioned_by_owner_and_auth(rig, route, b_authenticated):
    state, call, _search = rig
    state.route = route
    if not b_authenticated:
        del state.authorized['B']
    first = call('A')
    repeated = call('A')
    other = call('B')
    assert first['A'] and first['cache_hits'] == 0
    assert repeated['A'] and repeated['cache_hits'] == 1
    assert not other['A'] and other['cache_hits'] == 0
    if b_authenticated:
        assert other['B'] and other['reason'] == 'success'
        assert other[{'auth': 'auth_request', 'browser': 'browser_request',
                      'reader': 'reader_request'}[route]] == 1
    else:
        assert not other['B'] and other['reason'] == 'http_403' and other['anonymous_request'] == 1


def test_anonymous_public_preview_does_not_mask_later_authentication(rig):
    state, call, _search = rig
    del state.authorized['A']
    state.anonymous = 'public'
    first = call('A')
    other = call('B')
    assert first['public'] and first['anonymous_request'] == 1
    assert other['B'] and not other['public'] and other['cache_hits'] == 0 and other['auth_request'] == 1


@pytest.mark.parametrize('route', ['auth', 'browser', 'reader'])
def test_rotated_credential_must_not_reuse_old_private_view(rig, route):
    state, call, _search = rig
    state.route = route
    first = call('A')
    state.authorized['A'] = 'v2'
    rotated = call('A')
    assert first['v1'] and rotated['v2'] and not rotated['v1']
    assert rotated['cache_hits'] == 0 and rotated['auth_request'] == 1


@pytest.mark.parametrize('route', ['auth', 'browser', 'reader'])
def test_revoked_credential_does_not_leave_a_private_preview(rig, route):
    state, call, _search = rig
    state.route = route
    first = call('A')
    del state.authorized['A']
    revoked = call('A')
    assert first['A'] and not revoked['A']
    assert revoked['cache_hits'] == 0 and revoked['reason'] == 'http_403' and revoked['anonymous_request'] == 1


@pytest.mark.parametrize('route', ['auth', 'browser', 'reader'])
def test_search_candidate_positive_limit_reuses_other_owner_preview(rig, route):
    state, call, search = rig
    state.route = route
    first = call('A')
    other = search('B')
    assert first['A']
    assert not other['A'] and other['B'] and other['cache_hits'] == 0
    assert other[{'auth': 'auth_request', 'browser': 'browser_request',
                  'reader': 'reader_request'}[route]] == 1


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
