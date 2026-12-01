"""Executable parity between api_v1 public metadata and the Python route gate.

The contract's `x-tofu-route.public` is generated from the same static
allowlist the Python auth middleware consults. This test is the drift guard:
adding a route to `_PUBLIC_EXACT` without regenerating the contract, or
changing a contract public flag without the runtime policy, fails here.
"""
from __future__ import annotations

import pytest

from routes.api_v1.auth import _is_bridge_path, _PUBLIC_EXACT
from scripts.gen_api_endpoint_index import _runtime_public
from scripts.gen_api_v1_contract import load_contract

pytestmark = pytest.mark.unit

_METHODS = ('get', 'put', 'post', 'delete', 'options', 'head', 'patch', 'trace')


def _operations(document):
    for path, item in document.get('paths', {}).items():
        for method, operation in item.items():
            if method in _METHODS:
                yield path, method, operation


def test_published_public_flags_match_python_static_policy():
    contract = load_contract()
    mismatches = []
    for path, method, operation in _operations(contract):
        route = operation['x-tofu-route']
        expected = _runtime_public(path)
        actual = route.get('public')
        if actual is not expected:
            mismatches.append(
                f'{method.upper()} {path}: contract public={actual!r}, python={expected!r}')
    assert not mismatches, '\n'.join(mismatches)


def test_unpublished_public_flags_match_python_static_policy():
    contract = load_contract()
    mismatches = []
    for route in contract.get('x-tofu-unpublished-routes', []):
        expected = _runtime_public(route['rule'])
        actual = route.get('public')
        if actual is not expected:
            mismatches.append(
                f'{route["method"]} {route["rule"]}: contract public={actual!r}, '
                f'python={expected!r}')
    assert not mismatches, '\n'.join(mismatches)


def test_bridge_access_metadata_matches_python_bridge_paths():
    contract = load_contract()
    mismatches = []
    for path, method, operation in _operations(contract):
        route = operation['x-tofu-route']
        expected = _is_bridge_path(route['rule'])
        actual = bool(route.get('bridge'))
        if actual is not expected:
            mismatches.append(
                f'{method.upper()} {path}: contract bridge={actual!r}, python={expected!r}')
    assert not mismatches, '\n'.join(mismatches)


def test_every_python_public_html_path_is_public_or_unpublished():
    contract = load_contract()
    published = {
        path
        for path, method, operation in _operations(contract)
        if operation['x-tofu-route'].get('public') is True
    }
    # HTML and docs paths in _PUBLIC_EXACT are served by Python's auth
    # middleware before any published API operation. If one is present in the
    # contract, it must carry public: true; absent paths are outside the API
    # surface and are checked by the auth middleware itself.
    html_paths = [path for path in _PUBLIC_EXACT if not path.startswith('/api/')]
    for path in html_paths:
        if path in contract.get('paths', {}):
            assert path in published, path
