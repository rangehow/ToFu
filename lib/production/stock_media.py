"""Bounded stock-media provider port with a Pexels implementation (Rust-backed)."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger(__name__)

__all__ = ['resolve_stock_media']

_MAX_SEARCH_RESPONSE_BYTES = 2 * 1024 * 1024


def _trusted_media_url(value) -> str:
    return _rust_call('production.stock_media.trusted_media_url', {'url': value}, sanitize=True)


def _download(url: str, *, maximum: int, meta_req: dict) -> tuple[bytes, dict]:
    from lib.http_transport.client import http_stream

    chunks: list[bytes] = []
    total = 0
    with http_stream('GET', _trusted_media_url(url), timeout=30) as response:
        response.raise_for_status()
        meta = _rust_call('production.stock_media.validate_download_headers', {
            **meta_req,
            'content_type': response.headers.get('content-type') or '',
            'content_length': response.headers.get('content-length') or 0,
        }, sanitize=True)
        for chunk in response.iter_content(chunk_size=256 * 1024):
            if not chunk:
                continue
            total += len(chunk)
            if total > maximum:
                raise ValueError(f'stock media exceeds {maximum} bytes')
            chunks.append(chunk)
    if not chunks:
        raise ValueError('stock provider returned an empty file')
    return b''.join(chunks), meta


def resolve_stock_media(request: dict, *, orientation: str = 'portrait') -> dict:
    key = str(os.environ.get('PEXELS_API_KEY') or '').strip()
    plan = _rust_call('production.stock_media.prepare_search', {
        'has_key': bool(key), 'request': request, 'orientation': orientation,
    }, sanitize=True)
    if not plan['ok']:
        return plan
    search_kind = plan['search_kind']
    try:
        from lib.http_transport.client import http_get
        response = http_get(plan['endpoint'], headers={'Authorization': key},
                            timeout=20, params=plan['params'])
        response.raise_for_status()
        raw_payload = response.content
        raw_text = (raw_payload.decode('utf-8', 'replace')
                    if len(raw_payload) <= _MAX_SEARCH_RESPONSE_BYTES else '')
        parsed = _rust_call('production.stock_media.parse_search', {
            'search_kind': search_kind, 'raw_len': len(raw_payload), 'raw_text': raw_text,
        })
        data, meta = _download(parsed['remote_url'], maximum=plan['maximum'], meta_req={
            'maximum': plan['maximum'], 'expected_prefix': plan['expected_prefix'],
            'search_kind': search_kind, 'requested_kind': plan['requested_kind'],
            'query': plan['query'], 'page_url': parsed['page_url'],
            'creator': parsed['creator'], 'creator_url': parsed['creator_url'],
        })
        meta['data'] = data
        return meta
    except Exception as exc:
        logger.warning('[StockMedia] Pexels %s query failed: %s', search_kind, exc)
        return {'ok': False, 'reason': f'Pexels {search_kind} retrieval failed: {exc}'}
