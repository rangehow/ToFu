"""Explicit-only prototype and isolation controls for the fetch-cache owner.

Not collected by the default suite: the filename has no ``test_`` prefix, and
none of these cases is a product contract. The first four cases wrap the real
cache with a **test-only** provenance key to show the expected key shape; the
remaining twelve are the already-isolated ``max_chars=0``/focused-query
controls. They do not import or alter production cache code and must not be
cited as proof that the current product is fixed.

Run explicitly (expected: 16 passed):

    PYTHONPATH="$PWD:$PWD/packages/tofu-search" .venv/bin/python3 -m pytest \
      -q -s -p no:cacheprovider tests/search/fetch_owner_scope_prototype_spec.py
"""
from __future__ import annotations

import sys
from pathlib import Path

import pytest

sys.path.insert(0, str(Path(__file__).parent))
from fetch_owner_scope_rig import (  # noqa: E402
    MARKERS,
    _install_scoped_cache,
    rig,
)

pytestmark = pytest.mark.unit


@pytest.mark.parametrize('route', ['auth', 'browser', 'reader'])
def test_owner_and_credential_scoped_cache_prototype(rig, monkeypatch, route):
    """Prototype only: a provenance-keyed cache, not the product cache."""
    state, call, search = rig
    state.route = route
    _install_scoped_cache(monkeypatch, state)

    first = call('A')
    repeated = call('A')
    search_other = search('B')
    assert first['A'] and first['cache_hits'] == 0
    assert repeated['A'] and repeated['cache_hits'] == 1
    assert not search_other['A'] and search_other['B']
    assert search_other['cache_hits'] == 0
    assert search_other[{'auth': 'auth_request', 'browser': 'browser_request',
                         'reader': 'reader_request'}[route]] == 1
    other = call('B')
    assert other['B'] and other['cache_hits'] == 1

    state.authorized['A'] = 'v2'
    rotated = call('A')
    assert rotated['v2'] and not rotated['v1'] and rotated['cache_hits'] == 0
    assert rotated[{'auth': 'auth_request', 'browser': 'browser_request',
                    'reader': 'reader_request'}[route]] == 1


def test_scoped_cache_prototype_separates_device_and_delegation(rig, monkeypatch):
    """Prototype only: device/session and delegated authority are in the key."""
    from lib.search.browser_scope import owner_browser_refusal

    state, call, _search = rig
    state.route = 'browser'
    state.device_versions[('A', 'device-A2')] = 'v2'
    _install_scoped_cache(monkeypatch, state)

    first = call('A', device='device-A1')
    changed = call('A', device='device-A2')
    assert first['v1'] and changed['v2'] and changed['cache_hits'] == 0
    assert changed['browser_request'] == 1

    refusal = owner_browser_refusal({'_parentTaskId': 'synthetic-parent'})
    assert refusal == 'delegated_subagent'
    denied = call('A', device='device-A1', refusal=refusal)
    assert not denied['A'] and denied['cache_hits'] == 0
    assert denied['browser_request'] == 0


@pytest.mark.parametrize('route', ['auth', 'browser', 'reader'])
@pytest.mark.parametrize('b_authenticated', [True, False], ids=['B-authenticated', 'B-anonymous'])
def test_positive_focused_query_bypasses_shared_cache(rig, route, b_authenticated):
    """Current control: a focused query performs its raw fetch with max_chars=0."""
    state, call, _search = rig
    state.route = route
    if not b_authenticated:
        del state.authorized['B']
    first = call('A', query=MARKERS['A'])
    other = call('B', query=MARKERS['A'])
    assert first['A'] and first['cache_hits'] == 0 and first['cache_puts'] == 0
    assert not other['A'] and other['cache_hits'] == 0 and other['cache_puts'] == 0
    if b_authenticated:
        assert other['B'] and other[{'auth': 'auth_request', 'browser': 'browser_request',
                                     'reader': 'reader_request'}[route]] == 1
    else:
        assert other['reason'] == 'http_403' and other['anonymous_request'] == 1


@pytest.mark.parametrize('route', ['auth', 'browser', 'reader'])
@pytest.mark.parametrize('b_authenticated', [True, False], ids=['B-authenticated', 'B-anonymous'])
def test_host_direct_zero_limit_bypasses_positive_preview(rig, route, b_authenticated):
    """Current control: host direct fetch_url uses max_chars=0."""
    state, call, _search = rig
    state.route = route
    if not b_authenticated:
        del state.authorized['B']
    first = call('A')  # real positive-limit MCP fetch seeds the shared cache
    other = call('B', entry='host')  # real host helper requests max_chars=0
    repeated = call('A', entry='host')
    assert first['A'] and not other['A'] and other['cache_hits'] == 0
    assert repeated['A'] and repeated['cache_hits'] == 0
    if b_authenticated:
        assert other['B'] and other['reason'] == 'extracted_ok'
        assert other[{'auth': 'auth_request', 'browser': 'browser_request', 'reader': 'reader_request'}[route]] == 1
    else:
        assert not other['B'] and other['reason'] == 'fetch_failed:http_403' and other['anonymous_request'] == 1
