"""DOI vertical — CrossRef lookup (Rust JSON parser & markdown formatter)."""

import json
import re
from importlib import import_module

from tofu_search._rust_bridge import bridge as _rb
from tofu_search.search.vertical.base import _FETCH_FAILED, _HEADERS, logger

base = import_module('tofu_search.search.vertical.base')

TYPE = 'doi'
DOMAIN = 'academic'

_DOI_RE = re.compile(r'(?:doi[:\s]+)?(10\.\d{4,}/\S+)', re.IGNORECASE)


def strip_doi(doi):
    """Trim trailing sentence punctuation a DOI shouldn't end with."""
    return doi.rstrip('.,;:)>]\'"')


def detect(q):
    """Detect a DOI anywhere in the query."""
    m = _DOI_RE.search(q)
    if m:
        return (TYPE, strip_doi(m.group(1)), {})
    return None


def _openalex_doi_fallback(identifier):
    """Fallback DOI lookup via the keyless OpenAlex Works API."""
    from tofu_search._native_kernels import format_openalex_work

    try:
        resp = base.http_get(
            f'https://api.openalex.org/works/https://doi.org/{identifier}',
            headers={
                'User-Agent': 'TofuSearch/0.12 (+https://github.com/tofu-search)',
                'Accept': 'application/json',
            },
            timeout=base._TIMEOUT,
        )
        if not resp.ok:
            return None
        content = format_openalex_work(resp.text)
        if not content:
            return None
        return {
            'domain': DOMAIN,
            'type': TYPE,
            'identifier': identifier,
            'content': content,
            'source': 'OpenAlex',
        }
    except Exception as e:
        logger.debug('[Vertical] OpenAlex DOI fallback failed for %s: %s', identifier, e)
        return None


def search(identifier, params):
    """Look up a DOI via CrossRef (with OpenAlex fallback)."""
    try:
        data = base._fetch_json(
            f'https://api.crossref.org/works/{identifier}',
            headers={**_HEADERS, 'Accept': 'application/json'},
            label='DOI',
        )
        if data is _FETCH_FAILED:
            return _openalex_doi_fallback(identifier)
        return _rb.call(
            'parse-vertical',
            {
                'kind': 'crossref',
                'identifier': str(identifier),
                'body': json.dumps(data, ensure_ascii=False),
            },
        )
    except Exception as e:
        logger.warning('[Vertical] DOI lookup failed for %s: %s', identifier, e)
        return _openalex_doi_fallback(identifier)
