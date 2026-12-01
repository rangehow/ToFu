"""IP vertical — IP geolocation / org lookup via ipinfo.io (Rust formatter)."""

import ipaddress
import json
from importlib import import_module

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.search.vertical.base import _FETCH_FAILED, logger

base = import_module('tofu_search.search.vertical.base')

TYPE = 'ip'
DOMAIN = 'network'


def detect(q):
    """Detect a bare IPv4 or IPv6 address as the whole query."""
    try:
        ipaddress.ip_address(q)
    except ValueError:
        return None
    return (TYPE, q, {})


def search(identifier, params):
    """Look up IP address information via ipinfo.io."""
    try:
        d = base._fetch_json(f'https://ipinfo.io/{identifier}/json', label='IP')
        if d is _FETCH_FAILED:
            return None
        return _rb.call(
            'parse-vertical',
            {
                'kind': 'ipinfo',
                'identifier': str(identifier),
                'body': json.dumps(d, ensure_ascii=False),
            },
        )
    except Exception as e:
        logger.warning('[Vertical] IP lookup failed for %s: %s', identifier, e)
        return None
