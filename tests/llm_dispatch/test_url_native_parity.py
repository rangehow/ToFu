"""Single-path Rust URL locality & normalization helpers match CPython semantics."""
from __future__ import annotations

import ipaddress
import random
from urllib.parse import urlparse

import pytest

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.llm_dispatch.discovery import _url

pytestmark = pytest.mark.unit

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


def _cpython_hostname(url: str) -> str | None:
    try:
        return urlparse(url).hostname
    except ValueError:
        return None


def _cpython_is_local(url: str, extra_cidrs: tuple = ()) -> bool:
    host = (_cpython_hostname(url) or '').lower()
    if not host:
        return False
    if host == 'localhost' or host.endswith(('.local', '.internal', '.lan', '.intranet')):
        return True
    try:
        addr = ipaddress.ip_address(host)
    except ValueError:
        return False
    if addr.is_private or addr.is_loopback or addr.is_link_local:
        return True
    return any(addr in net for net in extra_cidrs)


def _cpython_is_raw_ip(url: str) -> bool:
    host = (_cpython_hostname(url) or '').lower()
    if not host:
        return False
    try:
        ipaddress.ip_address(host)
        return True
    except ValueError:
        return False


def test_address_classification_matches_cpython():
    for value in IPS:
        addr = ipaddress.ip_address(value)
        expected = addr.is_private or addr.is_loopback or addr.is_link_local
        url = f'http://[{value}]' if ':' in value else f'http://{value}'
        assert _url.is_local_endpoint(url) is expected, value
        assert _url.is_raw_ip_host(url) is True, value


@pytest.mark.parametrize('url', URLS)
def test_endpoint_predicates_match_cpython_reference(url):
    expected_local = _cpython_is_local(url)
    expected_raw_ip = _cpython_is_raw_ip(url)
    assert _url.is_local_endpoint(url) is expected_local, url
    assert _url.is_raw_ip_host(url) is expected_raw_ip, url
    assert _url.should_bypass_proxy(url) is (expected_local or expected_raw_ip), url


def test_private_cidr_environment_honors_tofu_local_cidrs(monkeypatch):
    monkeypatch.setenv('TOFU_LOCAL_CIDRS', '33.0.0.0/8, 2606:4700:4700::/48, nope')
    monkeypatch.setattr(_url, '_LOCAL_CIDRS_CACHE', None)
    try:
        assert _url.is_local_endpoint('http://33.1.2.3') is True
        assert _url.should_bypass_proxy('http://33.1.2.3') is True
        assert _url.is_local_endpoint('http://32.255.255.255') is False
        assert _url.is_local_endpoint('http://[2606:4700:4700::1111]') is True
        assert _url.should_bypass_proxy('http://[2606:4700:4700::1111]') is True
        assert _url.is_local_endpoint('http://[2001:4860:4860::8888]') is False
    finally:
        monkeypatch.setattr(_url, '_LOCAL_CIDRS_CACHE', None)


@pytest.mark.parametrize('raw,expected', [
    ('https://api.example.com/v1/chat/completions/', 'https://api.example.com/v1'),
    ('https://api.example.com/v1/responses', 'https://api.example.com/v1'),
    ('https://api.example.com/v1/messages/', 'https://api.example.com/v1'),
    ('http://localhost:8080/v1/  ', 'http://localhost:8080/v1'),
    ('', ''),
])
def test_normalize_base_url_strips_chat_suffixes(raw, expected):
    assert _url.normalize_base_url(raw) == expected


def test_rust_hostname_matches_urlparse_for_non_raising_forms():
    rng = random.Random(23)
    alphabet = 'abcXYZ019 :/[]@?#.-'
    for _ in range(300):
        url = ''.join(rng.choice(alphabet) for _ in range(rng.randrange(0, 45)))
        try:
            expected = urlparse(url).hostname
        except ValueError:
            continue
        assert _bridge.call('url_hostname', {'url': url}) == expected, url
