"""CVE vertical — NVD (NIST) lookup (Rust JSON parser & markdown formatter)."""

import json
import re
from importlib import import_module

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.search.vertical.base import _FETCH_FAILED, logger

base = import_module('tofu_search.search.vertical.base')

TYPE = 'cve'
DOMAIN = 'security'


def detect(q):
    """Detect a CVE id anywhere in the query."""
    m = re.search(r'(CVE-\d{4}-\d{4,7})', q, re.IGNORECASE)
    if m:
        return (TYPE, m.group(1).upper(), {})
    return None


def search(identifier, params):
    """Query NVD (NIST) for CVE details."""
    try:
        data = base._fetch_json(
            'https://services.nvd.nist.gov/rest/json/cves/2.0',
            params={'cveId': identifier},
            label='CVE',
        )
        if data is _FETCH_FAILED:
            return None
        return _rb.call(
            'parse-vertical',
            {
                'kind': 'cve',
                'identifier': str(identifier),
                'body': json.dumps(data, ensure_ascii=False),
            },
        )
    except Exception as e:
        logger.warning('[Vertical] CVE lookup failed for %s: %s', identifier, e)
        return None
