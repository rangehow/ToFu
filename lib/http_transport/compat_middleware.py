"""Narrow HTTP compatibility adapters and static cache policy for Quart.

Static MIME and Cache-Control policy lives in pure Rust
(`tofu_server_platform::http_transport::http_policy::static_cache_headers_policy`).
"""
from __future__ import annotations

import json
import re
from typing import Any

from quart import request

from lib.log import get_logger
from lib.runtime._rust_bridge import call as _rust_call

logger = get_logger('server.lifecycle')
_JSON_STRING_PREFIX = re.compile(br'[ \t\r\n]*"')


async def method_override() -> None:
    """Unwrap proxy-double-encoded JSON bodies."""
    content_type = request.content_type or ''
    if request.method not in ('POST', 'PUT') or 'json' not in content_type:
        return
    raw = await request.get_data()
    if _JSON_STRING_PREFIX.match(raw) is None:
        return
    try:
        data = json.loads(raw.decode('utf-8', errors='replace'))
        if isinstance(data, str):
            corrected_value = json.loads(data)
            corrected = json.dumps(corrected_value).encode('utf-8')
            request.body.clear()
            request.body.set_result(corrected)
            request._cached_json = {False: corrected_value, True: corrected_value}
    except (json.JSONDecodeError, TypeError) as error:
        logger.debug('[method_override] body unwrap skipped: %s', error)


async def add_static_cache_headers(response: Any) -> Any:
    """Apply MIME and cache policy to the explicit offloaded static route."""
    if not request.path.startswith('/static/'):
        return response
    policy = _rust_call('http_transport.static_cache_headers_policy', {
        'path': request.path,
        'status_code': int(response.status_code),
        'query_string': request.query_string.decode('ascii', errors='ignore'),
    })
    if policy['content_type'] is not None:
        response.content_type = policy['content_type']
    if policy['cache_control'] is not None:
        response.headers['Cache-Control'] = policy['cache_control']
    return response


def register_method_override(app: Any) -> bool:
    key = 'tofu_http_method_override_registered'
    if app.extensions.get(key):
        return False
    app.before_request(method_override)
    app.extensions[key] = True
    return True


def register_static_cache_headers(app: Any) -> bool:
    key = 'tofu_static_cache_headers_registered'
    if app.extensions.get(key):
        return False
    app.after_request(add_static_cache_headers)
    app.extensions[key] = True
    return True


__all__ = [
    'add_static_cache_headers', 'method_override',
    'register_method_override', 'register_static_cache_headers',
]
