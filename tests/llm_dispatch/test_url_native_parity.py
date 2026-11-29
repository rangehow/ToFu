"""Native URL locality helpers match the Python oracle and CPython ipaddress."""
from __future__ import annotations

import ipaddress
import random
from urllib.parse import urlparse

import pytest

from lib.llm_dispatch.discovery import _url
from lib.model_routing import serving_locality

pytestmark = [
    pytest.mark.unit,
    pytest.mark.skipif(_url._native is None,
                       reason='native llm-dispatch extension absent'),
]

IPS = [
    '10.0.0.1', '172.15.255.255', '172.16.0.1', '172.31.255.255',
    '172.32.0.1', '192.168.1.1', '169.254.1.1', '127.0.0.1', '127.255.255.255',
    '100.64.0.1', '100.127.255.255', '0.0.0.0', '0.1.2.3', '192.0.0.9',
    '192.0.0.10', '192.0.2.1', '198.18.0.1', '198.19.255.255', '198.51.100.1',
    '203.0.113.1', '224.0.0.1', '240.0.0.1', '255.255.255.255', '8.8.8.8',
    '::', '::1', '::2', 'fc00::1', 'fdff::1', 'fe80::1', 'febf::1',
    'fec0::1', '2001:db8::1', '2001:2::1', '2001:10::1', '100::1',
    '::ffff:127.0.0.1', '::ffff:10.0.0.1', '::ffff:8.8.8.8',
    '64:ff9b::1.2.3.4',
]

URLS = [
    '', 'http://localhost:8080', 'http://LOCALHOST', 'http://localhost.',
    'http://box.local', 'http://box.internal', 'http://box.lan',
    'http://box.intranet', 'http://example.com', 'http://example.com:443/v1',
    'http://user:pass@localhost:80/a', '//localhost:80', 'localhost:8080',
    'http:///path', 'http://', 'http://[::1]:8080', 'http://[fe80::1]',
    'http://127.0.0.1:bad', 'http://100.64.0.1', 'http://33.1.2.3',
    'http://.host', 'http://host.', ' http://localhost:80 ',
    'http://localhost\n:80', 'mailto:user@localhost',
]


def test_address_classification_matches_cpython():
    for value in IPS:
        addr = ipaddress.ip_address(value)
        expected = addr.is_private or addr.is_loopback or addr.is_link_local
        url = f'http://[{value}]' if ':' in value else f'http://{value}'
        assert _url.is_local_endpoint(url) is expected, value
        assert _url._python_is_local_endpoint(url) is expected, value


@pytest.mark.parametrize('url', URLS)
def test_endpoint_predicates_match_python(url):
    for name in ('is_local_endpoint', 'is_raw_ip_host', 'should_bypass_proxy'):
        native = getattr(_url, name)(url)
        oracle = getattr(_url, f'_python_{name}')(url)
        assert native is oracle, (name, url)


def test_private_cidr_environment_matches_python(monkeypatch):
    monkeypatch.setenv('TOFU_LOCAL_CIDRS', '33.0.0.0/8, 2001:db8:1::/48, nope')
    monkeypatch.setattr(_url, '_LOCAL_CIDRS_CACHE', None)
    try:
        for url in ('http://33.1.2.3', 'http://32.255.255.255',
                    'http://[2001:db8:1::5]', 'http://[2001:db8:2::5]'):
            assert (_url.is_local_endpoint(url)
                    == _url._python_is_local_endpoint(url)), url
            assert (_url.should_bypass_proxy(url)
                    == _url._python_should_bypass_proxy(url)), url
    finally:
        monkeypatch.setattr(_url, '_LOCAL_CIDRS_CACHE', None)


@pytest.mark.parametrize('url', URLS)
def test_normalize_base_url_matches_python(url):
    assert _url.normalize_base_url(url) == _url._python_normalize_base_url(url)


def test_random_ascii_urls_match_python():
    rng = random.Random(17)
    alphabet = 'abcXYZ019 :/[]@?#. _-\\'
    for _ in range(2000):
        url = ''.join(rng.choice(alphabet) for _ in range(rng.randrange(0, 45)))
        for name in ('is_local_endpoint', 'is_raw_ip_host', 'should_bypass_proxy'):
            assert (getattr(_url, name)(url)
                    == getattr(_url, f'_python_{name}')(url)), (name, url)
        assert (_url.normalize_base_url(url)
                == _url._python_normalize_base_url(url)), url


def test_native_hostname_matches_urlparse_for_non_raising_forms():
    rng = random.Random(23)
    alphabet = 'abcXYZ019 :/[]@?#.-'
    for _ in range(2000):
        url = ''.join(rng.choice(alphabet) for _ in range(rng.randrange(0, 45)))
        try:
            expected = urlparse(url).hostname
        except ValueError:
            continue
        assert _url._native.hostname(url) == expected, url


@pytest.mark.parametrize('url', URLS + [f'http://{value}' for value in IPS])
@pytest.mark.parametrize('protocol,credential,brand', [
    ('', '', ''), ('local', '', ''), ('', 'local_identity', ''),
    ('', '', 'local'), ('', 'oauth', ''), ('', 'subscription', ''),
    ('', '', 'openai'), ('', '', ''),
])
def test_serving_locality_matches_python(url, protocol, credential, brand):
    native = serving_locality.is_local_inference(
        protocol=protocol, credential_kind=credential,
        brand=brand, base_url=url)
    oracle = serving_locality._python_is_local_inference(
        protocol=protocol, credential_kind=credential,
        brand=brand, base_url=url)
    assert native is oracle
