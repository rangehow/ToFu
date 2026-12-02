"""npm vertical — npm registry package metadata (Rust parser & formatter)."""

import json
import re
from importlib import import_module

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.search.vertical.base import _FETCH_FAILED, logger

base = import_module('tofu_search.search.vertical.base')

TYPE = 'npm'
DOMAIN = 'code'

_DETECT_RE = re.compile(
    r'^(?:npm[:\s]+(?:install\s+|i\s+|info\s+)?|npx\s+)([a-zA-Z@][a-zA-Z0-9._@/-]*)',
    re.IGNORECASE,
)


def detect(q):
    """Detect an explicit npm intent ('npm X', 'npm:X', 'npm install X', 'npx X')."""
    m = _DETECT_RE.match(q)
    if m:
        return (TYPE, m.group(1), {})
    return None


def _clean_repo_url(repo_url):
    clean = repo_url.replace('git+', '').replace('git://', 'https://')
    return clean[:-4] if clean.endswith('.git') else clean


def search(identifier, params):
    """Look up an npm package on the registry."""
    try:
        data = base._fetch_json(
            f'https://registry.npmjs.org/{identifier}',
            timeout=8,
            label='npm',
        )
        if data is _FETCH_FAILED:
            return None
        return _rb.call(
            'parse-vertical',
            {
                'kind': 'npm',
                'identifier': str(identifier),
                'body': json.dumps(data, ensure_ascii=False),
            },
        )
    except Exception as e:
        logger.warning('[Vertical] npm lookup failed for %s: %s', identifier, e)
        return None
