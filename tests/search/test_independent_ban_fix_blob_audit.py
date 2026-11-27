"""Independent read-only audit of immutable trailing-slash fix blob.

The fixed matcher bytes are extracted from git object
1625cf53c86508a9f8eeddcdb7e3e87c9ed822a6 into an isolated Python namespace.
All requests use an in-memory transport; sockets and DNS are forbidden. This
does not switch the current checkout, merge canonical, edit production files,
or use real blocked domains, credentials, Chrome or production settings.
"""
from __future__ import annotations

import json
import socket
import subprocess
import sys
from pathlib import Path

import pytest
import requests

pytestmark = pytest.mark.unit

FIX_BLOB = '1625cf53c86508a9f8eeddcdb7e3e87c9ed822a6'
OLD_PIN = '9d7687896917306446133ab0c0bfd5d6a3703351'


# Same 26 independent vectors plus three cross-hop redirects as the old-pin
# audit, with the first trailing-slash expectation retained from the contract.
CASES = [
    ('IDNA_unicode_to_ascii', 'münich.example.test/private',
     'https://xn--mnich-kva.example.test/priv%61te/doc', 'block'),
    ('IDNA_ascii_to_unicode', 'xn--mnich-kva.example.test/private',
     'https://münich.example.test/private/doc', 'block'),
    ('IDNA_fullwidth_dot', '例子.测试/私密',
     'https://xn--fsqu00a.xn--0zwm56d/私密/数据.json', 'block'),
    ('default_port_443', 'ports.example.test:443/private',
     'https://ports.example.test/private/doc', 'block'),
    ('default_port_80', 'ports.example.test:80/private',
     'http://ports.example.test/private/doc', 'block'),
    ('mixed_default_port_negative', 'ports.example.test:443/private',
     'http://ports.example.test/private/doc', 'allow'),
    ('ipv6_zero_compression', '[2001:db8::1]:443/private',
     'https://[2001:0db8:0000:0000:0000:0000:0000:0001]/private/doc', 'block'),
    ('ipv6_negative_neighbour', '[2001:db8::1]/private',
     'https://[2001:db8::2]/private/doc', 'allow'),
    ('encoded_slash_and_double_encoding', 'encoding.example.test/private/path',
     'https://encoding.example.test/private%252fpath/doc', 'block'),
    ('encoded_dot_segment', 'dots.example.test/private',
     'https://dots.example.test/public/%2e%2e/private/doc', 'block'),
    ('raw_dot_segment', 'dots2.example.test/private',
     'https://dots2.example.test/public/../private/doc', 'block'),
    ('backslash_path_ambiguity', 'slash.example.test/private',
     'https://slash.example.test/public\\..\\private/doc', 'block'),
    ('subdomain_positive', 'boundary.example.test/private',
     'https://api.boundary.example.test/private/doc', 'block'),
    ('subdomain_negative_suffix', 'boundary.example.test/private',
     'https://boundary.example.test.evil.invalid/private/doc', 'allow'),
    ('subdomain_negative_prefix', 'boundary.example.test/private',
     'https://notboundary.example.test/private/doc', 'allow'),
    ('prefix_string_legitimate', 'prefix.example.test/private',
     'https://prefix.example.test/public/doc', 'allow'),
    ('prefix_boundary_explicit', 'prefix.example.test/private/',
     'https://prefix.example.test/privateness/doc', 'allow'),
    ('prefix_glob_one_segment', 'glob.example.test/*/private',
     'https://glob.example.test/owner/private/doc', 'block'),
    ('prefix_glob_one_segment_negative', 'glob.example.test/*/private',
     'https://glob.example.test/owner/mid/private/doc', 'allow'),
    ('prefix_glob_recursive', 'glob.example.test/**/private',
     'https://glob.example.test/a/b/private/doc', 'block'),
    ('query_fragment_negative', 'query.example.test/private',
     'https://query.example.test/public?q=/private#/private', 'allow'),
    ('case_and_query_positive', 'query.example.test/private',
     'https://query.example.test/PRIVATE-notes?q=x#y', 'block'),
    ('invalid_utf8_fail_closed', 'indeterminate.example.test/private',
     'https://indeterminate.example.test/%FF/private', 'block_indeterminate'),
    ('ambiguous_decimal_ipv4_fail_closed', 'indeterminate.example.test/private',
     'https://2130706433/private', 'block_indeterminate'),
    ('encoded_control_url_fail_closed', 'indeterminate.example.test/private',
     'https://indeterminate.example.test/%00/private', 'block_indeterminate'),
    ('non_http_policy_inert', 'indeterminate.example.test/private',
     'https://other.invalid/public/doc', 'allow'),
]

REDIRECT_CASES = [
    ('redirect_scheme_relative_idna', 'münich.example.test/private',
     'https://redirect.example.test/start', '//xn--mnich-kva.example.test/private/doc'),
    ('redirect_encoded_prefix', 'redirect.example.test/private',
     'https://redirect.example.test/start', '/%70rivate/doc'),
    ('redirect_ipv6_equivalent', '[2001:db8::1]/private',
     'https://[2001:db8::1]/start',
     'https://[2001:0db8:0:0:0:0:0:1]/private/doc'),
]

# Owner's fix must keep discriminating scoped entries and must not weaken
# true target blocking. These are deliberately new synthesized checks.
SCOPE_CASES = [
    ('trailing_slash_sibling_allowed', 'scope.example.test/private/',
     'https://scope.example.test/private-more/doc', 'allow'),
    ('trailing_slash_sibling_allowed_2', 'scope.example.test/private/',
     'https://scope.example.test/privateness/doc', 'allow'),
    ('trailing_slash_exact_without_child_refused', 'scope.example.test/private/',
     'https://scope.example.test/private', 'allow'),
    ('trailing_slash_exact_slash_refused', 'scope.example.test/private/',
     'https://scope.example.test/private/', 'block'),
    ('trailing_slash_child_refused', 'scope.example.test/private/',
     'https://scope.example.test/private/secret.json', 'block'),
    ('trailing_slash_nested_refused', 'scope.example.test/private/',
     'https://scope.example.test/private/a/b/secret.json', 'block'),
    ('no_slash_prefix_still_refused', 'scope.example.test/private',
     'https://scope.example.test/private-more/doc', 'block'),
    ('glob_trailing_sibling_allowed', 'scope.example.test/*/private/',
     'https://scope.example.test/owner/private-more/doc', 'allow'),
    ('glob_trailing_child_refused', 'scope.example.test/*/private/',
     'https://scope.example.test/owner/private/secret.json', 'block'),
    ('encoded_slash_child_refused', 'scope.example.test/private/',
     'https://scope.example.test/private%2fsecret.json', 'block'),
    ('double_encoded_slash_child_refused', 'scope.example.test/private/',
     'https://scope.example.test/private%252fsecret.json', 'block'),
    ('dot_segment_child_refused', 'scope.example.test/private/',
     'https://scope.example.test/public/../private/secret.json', 'block'),
    ('idna_trailing_child_refused', '例子.测试/私密/',
     'https://xn--fsqu00a.xn--0zwm56d/私密/数据.json', 'block'),
    ('port_trailing_child_refused', 'ports.example.test:443/private/',
     'https://ports.example.test/private/doc', 'block'),
    ('ipv6_trailing_child_refused', '[2001:db8::1]/private/',
     'https://[2001:0db8:0:0:0:0:0:1]/private/doc', 'block'),
]


def _fixed_module_bytes():
    """Read the fixed immutable matcher blob without checking out a tree."""
    root = subprocess.run(['git', 'rev-parse', '--show-toplevel'],
                          check=True, capture_output=True, text=True).stdout.strip()
    source = subprocess.run(
        ['git', 'show', f'{FIX_BLOB}:lib/search/url_blocklist.py'],
        cwd=root, check=True, capture_output=True).stdout
    generated = subprocess.run(
        ['git', 'show',
         f'{FIX_BLOB}:packages/tofu-search/tofu_search/generated_url_blocklist.py'],
        cwd=root, check=True, capture_output=True).stdout
    generated_body = generated.split(b'import ipaddress', 1)[1]
    assert b'import ipaddress' in source
    assert generated_body == source.split(b'import ipaddress', 1)[1]
    return source


def _load_fixed_matcher():
    import types
    source = _fixed_module_bytes()
    module = types.ModuleType('independent_fixed_url_blocklist')
    module.__file__ = f'git:{FIX_BLOB}:lib/search/url_blocklist.py'
    exec(compile(source, module.__file__, 'exec'), module.__dict__)
    return module


def _response(request, *, status=200, location=None, body=None):
    if body is None:
        body = b'' if status == 302 else b'{"body":"synthetic allowed"}'
    response = requests.Response()
    response.status_code = status
    response.url = request.url
    response.request = request
    response.headers['Content-Type'] = 'application/json'
    if location is not None:
        response.headers['Location'] = location
    response._content = body
    response._content_consumed = True
    return response


def test_fixed_blob_independent_matrix_and_scope(monkeypatch, tmp_path):
    def no_net(*_a, **_k):
        raise AssertionError('this audit must not use a socket or DNS')
    monkeypatch.setattr(socket.socket, 'connect', no_net)
    monkeypatch.setattr(socket.socket, 'connect_ex', no_net)
    monkeypatch.setattr(socket, 'getaddrinfo', no_net)

    fixed = _load_fixed_matcher()
    from tofu_search.config import SearchConfig, bind_call_config
    from tofu_search.fetch import core, utils
    from tofu_search.generated_url_blocklist import blocked_url as checkout_blocked_url

    # Force the real guarded Requests path to use the immutable blob matcher.
    monkeypatch.setattr(utils, 'blocked_url', fixed.blocked_url)
    monkeypatch.setattr(core, 'blocked_url', fixed.blocked_url)
    monkeypatch.setattr(core, '_get_reader', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_authenticated_fetch', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_browser_fetch', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_try_playwright_fallback', lambda *_a, **_k: None)
    monkeypatch.setattr(core, '_should_fetch', lambda url, diag=None: True)

    seen = []
    def transport(_adapter, _wire_send, request, **_kwargs):
        seen.append(request.url)
        return _response(request)

    def decide(entry, url):
        prepared = requests.Request('GET', url).prepare().url
        raw_match = fixed.blocked_url(url, [entry])
        prepared_match = fixed.blocked_url(prepared, [entry])
        cfg = SearchConfig(requests_transport=transport,
                           skip_domains={entry}, block_private_addresses=False,
                           proxy_url='', proxy_dual_attempt=False)
        with bind_call_config(cfg):
            before = len(seen)
            diag = {}
            body = core.fetch_page_content(url, max_chars=0, diag=diag)
        return {
            'entry': entry, 'raw': url, 'prepared': prepared,
            'rawBlocked': raw_match is not None,
            'preparedBlocked': prepared_match is not None,
            'fetchDecision': 'admitted' if body is not None else 'refused',
            'reason': diag.get('reason', ''),
            'transport': list(seen[before:]),
        }

    def check(case_id, entry, url, target, result):
        if target == 'allow':
            assert result['fetchDecision'] == 'admitted', (case_id, result)
            assert len(result['transport']) == 1, (case_id, result)
            assert result['rawBlocked'] is False, (case_id, result)
        else:
            assert result['fetchDecision'] == 'refused', (case_id, result)
            assert result['transport'] == [], (case_id, result)
            assert result['rawBlocked'] is True, (case_id, result)
            assert result['preparedBlocked'] is True, (case_id, result)

    results = []
    for case_id, entry, url, target in CASES + SCOPE_CASES:
        result = decide(entry, url)
        check(case_id, entry, url, target, result)
        results.append({'case': case_id, 'expected': target, **result})

    redirects = []
    for case_id, entry, start, location in REDIRECT_CASES:
        hops = []
        def redirect_transport(_adapter, _wire_send, request, **_kwargs):
            hops.append(request.url)
            if request.url == start:
                return _response(request, status=302, location=location)
            return _response(request)
        cfg = SearchConfig(requests_transport=redirect_transport,
                           skip_domains={entry}, block_private_addresses=False,
                           proxy_url='', proxy_dual_attempt=False)
        with bind_call_config(cfg):
            diag = {}
            body = core.fetch_page_content(start, max_chars=0, diag=diag)
        assert body is None and diag.get('reason', '').startswith('skip_domain')
        assert hops == [start], (case_id, hops)
        redirects.append({'case': case_id, 'hops': hops,
                          'reason': diag.get('reason')})

    scope = fixed.same_blocklist_entry('scope.example.test/private/',
                                      'scope.example.test/private')
    assert scope is False
    valid = all(fixed.valid_blocklist_entry(entry)
                for _id, entry, _url, _target in SCOPE_CASES)

    # The current checkout's old generated matcher remains evidence that old
    # and new blobs are not conflated.
    assert checkout_blocked_url(
        'https://scope.example.test/privateness/doc',
        ['scope.example.test/private/']) is not None
    assert fixed.blocked_url(
        'https://scope.example.test/privateness/doc',
        ['scope.example.test/private/']) is None

    report = {
        'oldPin': OLD_PIN,
        'fixBlob': FIX_BLOB,
        'fixedAuthorityBlobsMatch': True,
        'direct29Vectors': len(CASES),
        'scopeVectors': len(SCOPE_CASES),
        'redirectVectors': len(REDIRECT_CASES),
        'realFetchEntryDecisions': len(CASES) + len(SCOPE_CASES) + len(REDIRECT_CASES),
        'sameBlocklistEntryDistinguishesTrailingSlash': scope is False,
        'allScopeEntriesValid': valid,
        'results': results,
        'redirects': redirects,
        'network': 'socket and DNS patched to refuse; in-memory transport only',
    }
    out = tmp_path / 'independent_fix_blob_audit.json'
    out.write_text(json.dumps(report, ensure_ascii=False, indent=2), encoding='utf-8')
    assert out.is_file()
