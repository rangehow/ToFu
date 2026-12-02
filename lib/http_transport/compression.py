"""Quart-native response compression middleware.

Quality-tier selection and eligibility/cache negotiation live in pure Rust
(`tofu_server_platform::http_transport::http_policy`).
"""
from __future__ import annotations

import asyncio
import gzip
import logging
from typing import Any

from quart import request
from runtime_guards import resolve_deployment_mode

from lib.runtime._rust_bridge import call as _rust_call
from lib.ttl_cache import TTLCache

try:
    import brotli
except ImportError as exc:  # optional dependency; gzip remains available
    brotli = None
    logging.getLogger('server.lifecycle').info('[Compress] brotli unavailable (%s) — gzip only', exc)

COMPRESS_MIMETYPES = frozenset({
    'text/html', 'text/css', 'text/javascript', 'application/javascript', 'application/json',
})
COMPRESS_MIN_SIZE = 256
COMPRESS_CACHE = TTLCache(ttl=6 * 3600, max_size=48)
COMPRESS_CACHE_MAX_BYTES = 8 * 1024 * 1024
BR_QUALITY_CACHED, BR_QUALITY_LIVE, BR_QUALITY_PERSONAL_LARGE = 9, 4, 2
GZIP_LEVEL_CACHED, GZIP_LEVEL_LIVE, GZIP_LEVEL_PERSONAL_LARGE = 6, 6, 1
LARGE_DYNAMIC_RESPONSE_BYTES = 1024 * 1024


def compression_quality(encoding: str, data_bytes: int, *, cached: bool, deployment_mode: str) -> int:
    return int(_rust_call('http_transport.compression_quality', {
        'encoding': encoding, 'data_bytes': int(data_bytes),
        'cached': bool(cached), 'deployment_mode': deployment_mode,
    })['quality'])


def compress_bytes(data: bytes, encoding: str, quality: int) -> bytes:
    if encoding == 'br' and brotli is not None:
        return brotli.compress(data, quality=quality)
    return gzip.compress(data, quality)


async def compress_response(response: Any) -> Any:
    header_payload = {
        'content_type': response.content_type or '',
        'content_encoding': response.content_encoding or '',
        'status_code': int(response.status_code),
        'has_content_range': 'Content-Range' in response.headers,
        'accept_encoding': request.headers.get('Accept-Encoding', ''),
        'brotli_available': brotli is not None,
    }
    if not _rust_call('http_transport.negotiate_compression', header_payload).get('compress'):
        return response
    data = await response.get_data()
    plan = _rust_call('http_transport.negotiate_compression', {
        **header_payload, 'data_len': len(data), 'etag': response.headers.get('ETag', ''),
        'path': request.path, 'deployment_mode': resolve_deployment_mode(),
    })
    if not plan.get('compress'):
        return response
    encoding = str(plan['encoding'])
    cache_key = tuple(plan['cache_key']) if plan.get('cache_key') else None
    compressed = COMPRESS_CACHE.get(cache_key) if cache_key else None
    if compressed is None:
        compressed = await asyncio.get_running_loop().run_in_executor(
            None, compress_bytes, data, encoding, int(plan['quality']))
        if cache_key:
            COMPRESS_CACHE.set(cache_key, compressed)
    if len(compressed) >= len(data):
        return response
    response.set_data(compressed)
    response.headers['Content-Encoding'] = encoding
    response.headers['Content-Length'] = len(compressed)
    response.headers.pop('Vary', None)
    response.headers['Vary'] = 'Accept-Encoding'
    return response


def register_http_compression(app: Any) -> bool:
    key = 'tofu_http_compression_registered'
    if app.extensions.get(key):
        return False
    app.after_request(compress_response)
    app.extensions[key] = True
    return True


__all__ = [
    'BR_QUALITY_CACHED', 'BR_QUALITY_LIVE', 'BR_QUALITY_PERSONAL_LARGE',
    'COMPRESS_CACHE', 'COMPRESS_CACHE_MAX_BYTES', 'COMPRESS_MIMETYPES',
    'COMPRESS_MIN_SIZE', 'GZIP_LEVEL_CACHED', 'GZIP_LEVEL_LIVE',
    'GZIP_LEVEL_PERSONAL_LARGE', 'LARGE_DYNAMIC_RESPONSE_BYTES',
    'brotli', 'compress_bytes', 'compress_response', 'compression_quality',
    'register_http_compression',
]
