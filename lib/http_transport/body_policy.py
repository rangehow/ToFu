"""Finite Quart request-body timeout and route-size policy.

Timeout clamping, cap merging, and per-request body admission live in pure Rust
(`tofu_server_platform::http_transport::http_policy`).
"""
from __future__ import annotations

import logging
import os
from collections.abc import Mapping
from dataclasses import dataclass
from typing import Any

from quart import request
from runtime_guards import resolve_resource_budget

from lib.api_response import api_payload_too_large
from lib.runtime._rust_bridge import call as _rust_call

DEFAULT_ROUTE_BODY_CAPS = (
    ('/api/pdf/parse', None), ('/api/pdf/vlm-parse', None), ('/api/paper/upload', None),
    ('/api/doc/parse', None), ('/api/v4/research/workspace', None),
    ('/api/v1/research/workspace', None), ('/api/v4/knowledge/documents', None),
    ('/api/v1/knowledge/documents', None), ('/api/v4/project/upload', None),
    ('/api/v1/project/upload', None), ('/api/v4/videos/upload', None),
    ('/api/v1/videos/upload', None), ('/api/v4/media/attachments', None),
    ('/api/v1/media/attachments', None), ('/api/images/upload', None),
    ('/api/browser/poll', 32 * 1024 * 1024),
)
DEFAULT_BODY_CAP = 50 * 1024 * 1024
DEFAULT_LONG_UPLOAD_PREFIXES = (
    '/api/v4/knowledge/documents', '/api/v1/knowledge/documents',
    '/api/v4/media/attachments', '/api/v1/media/attachments',
    '/api/v4/videos/upload', '/api/v1/videos/upload', '/api/images/upload',
    '/api/pdf/parse', '/api/pdf/vlm-parse', '/api/doc/parse', '/api/paper/upload',
    '/api/v4/audio/transcribe', '/api/v1/audio/transcribe',
    '/api/v4/project/upload', '/api/v1/project/upload',
)


@dataclass(frozen=True)
class HttpBodyPolicy:
    body_timeout: int
    upload_body_timeout: int
    route_caps: tuple[tuple[str, int | None], ...] = DEFAULT_ROUTE_BODY_CAPS
    default_cap: int = DEFAULT_BODY_CAP
    long_upload_prefixes: tuple[str, ...] = DEFAULT_LONG_UPLOAD_PREFIXES


def bounded_http_timeout_env(
    name: str, default: int, minimum: int = 30, maximum: int = 7200, *,
    environ: Mapping[str, str] | None = None, logger: Any = None,
) -> int:
    env = os.environ if environ is None else environ
    res = _rust_call('http_transport.bounded_http_timeout', {
        'name': name, 'raw': env.get(name, ''),
        'default': int(default), 'minimum': int(minimum), 'maximum': int(maximum),
    })
    if res.get('warning'):
        (logger or logging.getLogger('server')).warning('%s', res['warning'])
    return int(res['value'])


def build_http_body_policy(
    environ: Mapping[str, str] | None = None, *,
    route_caps: tuple[tuple[str, int | None], ...] | None = None,
    default_cap: int = DEFAULT_BODY_CAP,
    long_upload_prefixes: tuple[str, ...] = DEFAULT_LONG_UPLOAD_PREFIXES,
) -> HttpBodyPolicy:
    if route_caps is None:
        browser_poll_mib = resolve_resource_budget(
            'TOFU_BROWSER_POLL_BODY_MAX_MIB', environ, minimum=16, maximum=64)
        merged = _rust_call('http_transport.merge_body_policy_caps', {
            'browser_poll_mib': int(browser_poll_mib),
            'default_route_caps': [[p, c] for p, c in DEFAULT_ROUTE_BODY_CAPS],
        })['route_caps']
        route_caps = tuple((p, c) for p, c in merged)
    body_timeout = bounded_http_timeout_env('TOFU_HTTP_BODY_TIMEOUT', 300, environ=environ)
    upload_timeout = bounded_http_timeout_env(
        'TOFU_HTTP_UPLOAD_BODY_TIMEOUT', 1800, minimum=body_timeout, environ=environ)
    return HttpBodyPolicy(
        body_timeout=body_timeout, upload_body_timeout=upload_timeout,
        route_caps=route_caps, default_cap=default_cap,
        long_upload_prefixes=long_upload_prefixes)


async def enforce_http_body_policy(policy: HttpBodyPolicy):
    body = getattr(request, 'body', None)
    buffered = getattr(body, '_data', None) if body is not None else None
    decision = _rust_call('http_transport.evaluate_body_policy', {
        'method': request.method, 'path': request.path,
        'upload_body_timeout': int(policy.upload_body_timeout),
        'long_upload_prefixes': list(policy.long_upload_prefixes),
        'route_caps': [[p, c] for p, c in policy.route_caps],
        'default_cap': policy.default_cap, 'has_body': body is not None,
        'current_body_cap': getattr(body, '_max_content_length', None) if body is not None else None,
        'buffered_bytes': len(buffered) if buffered is not None else None,
        'content_length': int(request.content_length or 0),
    })
    if decision['set_body_timeout'] is not None:
        request.body_timeout = int(decision['set_body_timeout'])
    if body is not None and decision['set_body_max_content_length'] is not None:
        body._max_content_length = int(decision['set_body_max_content_length'])
    if not decision['reject']:
        return None
    if decision['clear_body'] and body is not None:
        clear_async = getattr(body, 'clear_async', None)
        if clear_async is None:
            body.clear()
        else:
            await clear_async()
    if decision.get('warning'):
        logging.getLogger('server').warning('%s', decision['warning'])
    return api_payload_too_large(int(decision['cap']))


def register_http_body_policy(app: Any, policy: HttpBodyPolicy) -> bool:
    key = 'tofu_http_body_policy_registered'
    if app.extensions.get(key):
        return False

    async def _enforce_http_body_policy():
        return await enforce_http_body_policy(policy)

    from runtime_guards import probe_system_resources
    from lib.http_transport.request_body import memory_hint_bytes
    app.extensions['tofu_http_body_memory_hint'] = memory_hint_bytes(probe_system_resources())
    app.config['RESPONSE_TIMEOUT'] = None
    app.config['BODY_TIMEOUT'] = policy.body_timeout
    app.before_request(_enforce_http_body_policy)
    app.extensions[key] = True
    app.extensions['tofu_http_body_policy'] = policy
    return True


__all__ = [
    'DEFAULT_BODY_CAP', 'DEFAULT_LONG_UPLOAD_PREFIXES', 'DEFAULT_ROUTE_BODY_CAPS',
    'HttpBodyPolicy', 'bounded_http_timeout_env', 'build_http_body_policy',
    'enforce_http_body_policy', 'register_http_body_policy',
]
