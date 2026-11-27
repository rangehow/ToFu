"""Frozen cross-implementation operator-ban vector corpus.

The JSON fixture is language-neutral and is the audited 29-case corpus for the
current canonical matcher and its generated search-package mirror. These are
input/decision vectors, not proof of browser or DNR enforcement: no URL here is
fetched, no socket is opened, and no browser is launched.

The corpus is frozen by count, unique IDs, exact entry/URL/base/outcome tuples,
and the source-file SHA-256. If a case fails, do not edit its expected value to
make the product green. First establish whether the canonical contract changed
(with authority and evidence) or whether the implementation regressed; update
the corpus only with that distinction recorded.
"""
from __future__ import annotations

import hashlib
import json
from pathlib import Path
from urllib.parse import urljoin

import pytest

from lib.search.url_blocklist import blocked_url as host_blocked_url
from tofu_search.generated_url_blocklist import blocked_url as package_blocked_url

pytestmark = pytest.mark.unit

VECTORS_PATH = (
    Path(__file__).resolve().parents[1]
    / 'fixtures'
    / 'skip_domains_browser_vectors.json'
)
VECTORS = json.loads(VECTORS_PATH.read_text(encoding='utf-8'))['vectors']

EXPECTED_VECTOR_COUNT = 29
EXPECTED_SOURCE_SHA256 = 'acf8aa8c6a6c4ae18742c08f51d89cf5130c782f0417fb2a735fcf1a3a6547b8'

# Audited decisions. A mismatch is a corpus change or a product regression, not
# a license to relax the assertion.
FROZEN_VECTORS = {
    'exact_host': ('example.test', 'https://example.test/page', None, True),
    'label_subdomain': ('example.test', 'http://a.b.example.test:8080/page', None, True),
    'suffix_without_label': ('example.test', 'https://notexample.test/page', None, False),
    'host_is_not_a_suffix': ('example.test', 'https://example.test.evil.test/page', None, False),
    'case_and_trailing_dot': ('EXAMPLE.TEST/private/', 'https://Example.Test./PRIVATE-more?q=1#fragment', None, False),
    'path_prefix_not_segment': ('example.test/private', 'https://example.test/private-mirror/file', None, True),
    'path_prefix_negative': ('example.test/private', 'https://example.test/public/private', None, False),
    'one_segment': ('example.test/*/secret', 'https://example.test/owner/secret/more', None, True),
    'one_segment_not_zero': ('example.test/*/secret', 'https://example.test/secret', None, False),
    'one_segment_not_two': ('example.test/*/secret', 'https://example.test/a/b/secret', None, False),
    'globstar_zero_segments': ('example.test/**/secret', 'https://example.test/secret', None, True),
    'globstar_many_segments': ('example.test/**/secret', 'https://example.test/a/b/secret/more', None, True),
    'star_within_segment': ('example.test/*secret*', 'https://example.test/my-secret-copy/file', None, True),
    'star_does_not_cross_slash': ('example.test/a*secret', 'https://example.test/a/b/secret', None, False),
    'regex_punctuation_is_literal': ('example.test/a.b*', 'https://example.test/axb', None, False),
    'wildcard_host': ('*/**/secret', 'https://other.test/a/secret', None, True),
    'bare_wildcard_ignored': ('*', 'https://other.test/a', None, False),
    'entry_scheme_is_ignored': ('https://example.test/private', 'http://example.test/private?token=x#fragment', None, True),
    'credential_in_url': ('example.test/private', 'https://user:pass@example.test/private', None, True),
    'explicit_port_matches': ('example.test:8080', 'http://example.test:8080/page', None, True),
    'wrong_port': ('example.test:8080', 'http://example.test:8081/page', None, False),
    'missing_port': ('example.test:443', 'https://example.test/page', None, True),
    'unicode_literal': ('bücher.example/straße', 'https://bücher.example/straße', None, True),
    'idna_and_percent_encoded_literal': ('xn--bcher-kva.example/stra%C3%9Fe', 'https://xn--bcher-kva.example/stra%C3%9Fe', None, True),
    'encoded_slash_conservative': ('example.test/private/path', 'https://example.test/private%2Fpath', None, True),
    'non_http_scheme': ('example.test', 'ftp://example.test/private', None, False),
    'relative_redirect_cross_host': ('localhost', '//localhost:8080/blocked', 'http://127.0.0.1:8080/start', True),
    'relative_redirect_same_host': ('localhost/blocked', '/blocked', 'http://localhost:8080/start', True),
    'relative_redirect_allowed_host': ('localhost', '/blocked', 'http://127.0.0.1:8080/start', False),
}


def _vector_url(vector):
    return urljoin(vector['base'], vector['url']) if 'base' in vector else vector['url']


def _expected_entry(vector):
    # An indeterminate refusal is a safe refusal but is not the exact matching
    # entry for a documented positive vector, and must not mask drift.
    return vector['entry'] if vector['blocked'] else None


def test_vector_corpus_is_frozen():
    assert EXPECTED_VECTOR_COUNT == 29
    assert len(VECTORS) == EXPECTED_VECTOR_COUNT
    ids = [vector['id'] for vector in VECTORS]
    assert len(ids) == len(set(ids)) == EXPECTED_VECTOR_COUNT
    assert set(ids) == set(FROZEN_VECTORS)
    assert hashlib.sha256(VECTORS_PATH.read_bytes()).hexdigest() == EXPECTED_SOURCE_SHA256
    for vector in VECTORS:
        assert isinstance(vector['blocked'], bool)
        assert vector['entry'] and vector['url']
        assert (vector['entry'], vector['url'], vector.get('base'), vector['blocked']) == (
            FROZEN_VECTORS[vector['id']])


@pytest.mark.parametrize('vector', VECTORS, ids=lambda vector: vector['id'])
def test_canonical_and_packaged_mirror_match_frozen_expectation(vector):
    """The host authority and its generated package copy must agree exactly."""
    expected = _expected_entry(vector)
    entries = [vector['entry']]
    url = _vector_url(vector)
    assert host_blocked_url(url, entries) == expected
    assert package_blocked_url(url, entries) == expected


def test_vector_parity_does_not_confuse_indeterminate_with_a_match():
    vector = {'entry': 'example.test/private', 'blocked': True}
    for host, package in (('example.test/private', 'indeterminate URL policy: invalid'),
                          ('indeterminate URL policy: invalid', 'example.test/private')):
        with pytest.raises(AssertionError):
            assert host == _expected_entry(vector)
            assert package == _expected_entry(vector)
