"""PyPI vertical — Python package metadata (Rust parser & formatter)."""

import json
import re
from importlib import import_module

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.search.vertical.base import _FETCH_FAILED, logger

base = import_module('tofu_search.search.vertical.base')

TYPE = 'pypi'
DOMAIN = 'code'

_DETECT_RE = re.compile(
    r'^(?:pypi[:\s]+|pip\s+install\s+)([a-zA-Z][a-zA-Z0-9._-]*)',
    re.IGNORECASE,
)


def detect(q):
    """Detect an explicit PyPI intent ('pypi X' / 'pip install X')."""
    m = _DETECT_RE.match(q)
    if m:
        return (TYPE, m.group(1).lower(), {})
    return None


def search(identifier, params):
    """Look up a Python package on PyPI."""
    try:
        data = base._fetch_json(f'https://pypi.org/pypi/{identifier}/json', label='PyPI')
        if data is _FETCH_FAILED:
            return None
        return _rb.call(
            'parse-vertical',
            {
                'kind': 'pypi',
                'identifier': str(identifier),
                'body': json.dumps(data, ensure_ascii=False),
            },
        )
    except Exception as e:
        logger.warning('[Vertical] PyPI lookup failed for %s: %s', identifier, e)
        return None
