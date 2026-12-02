"""Request correlation, bounded-cardinality HTTP metrics, and access logs.

Fence evaluation, byte-size formatting, and log-level classification live in
pure Rust (`tofu_server_platform::http_transport::http_policy`).
"""
from __future__ import annotations

import asyncio
import os
import time
from collections.abc import Callable, Sequence
from typing import Any

from quart import current_app, request, websocket

from lib.log import get_logger, req_id, resolve_inbound_rid, set_req_id
from lib.runtime._rust_bridge import call as _rust_call

QUIET_PREFIXES = ('/api/browser/', '/api/desktop/', '/static/', '/api/task/')
SEMANTICALLY_REPORTED_CLIENT_ERRORS = frozenset({('POST', '/api/browser/poll', 426)})
_EXPECTED_UNAVAILABLE_PATHS = frozenset({'/api/ready', '/health/ready', '/health/startup'})
SLOW_THRESHOLD_S = 2.0
HEAVY_RESPONSE_BYTES = 1_048_576
logger = get_logger('server.lifecycle')


def _request_log_env() -> str:
    return os.environ.get('TOFU_HTTP_REQUEST_LOG', '0')


def response_size(response: Any) -> int | None:
    """Return declared response bytes without materializing stream bodies."""
    try:
        raw = response.headers.get('Content-Length')
    except Exception as error:
        logger.debug('[HTTP] response Content-Length unavailable: %s', error)
        return None
    if raw is None:
        return None
    parsed = _rust_call('http_transport.parse_content_length', {'raw': raw}, sanitize=True)
    if parsed.get('error'):
        logger.debug('%s', parsed['error'])
    return parsed['size']


def format_size(size: object) -> str:
    if isinstance(size, bool):
        return ''
    return str(_rust_call('http_transport.format_size', {'size': size}, sanitize=True)['text'])


async def assign_request_id_and_log() -> None:
    """Adopt the browser request id and stamp request timing state."""
    request._start_time = time.time()
    request._start_monotonic_ns = time.monotonic_ns()
    request._start_monotonic = request._start_monotonic_ns / 1_000_000_000
    rid = resolve_inbound_rid(request.headers.get('X-Request-ID'), request.args.get('_rid'))
    set_req_id(rid)
    classified = _rust_call('http_transport.classify_request_log', {
        'rid': rid, 'method': request.method, 'path': request.path,
        'request_log_env': _request_log_env(),
    })
    logger.log(int(classified['level']), '%s', classified['message'])


def request_execution_clock():
    from lib.agent_core.execution_clock import ExecutionClock

    epoch = getattr(request, '_start_time', None)
    monotonic_ns = getattr(request, '_start_monotonic_ns', None)
    if epoch is None or monotonic_ns is None:
        return ExecutionClock.start()
    return ExecutionClock.start(origin_at_ms=int(epoch * 1000), origin_monotonic_ns=monotonic_ns)


def _fence_api_error(decision: dict[str, Any]):
    from lib.api_response import api_error

    extras = {k: v for k, v in decision.items() if k not in ('action', 'error', 'status', 'message')}
    return api_error(decision['error'], status=decision['status'], message=decision['message'], **extras)


async def enforce_storage_write_fence():
    """Fail closed for new production writes while storage is unavailable."""
    lifecycle = current_app.extensions.get('tofu_production_lifecycle')
    payload: dict[str, Any] = {
        'method': request.method, 'path': request.path, 'has_lifecycle': lifecycle is not None,
    }
    if _rust_call('http_transport.evaluate_storage_write_fence', payload)['action'] == 'allow':
        return None
    import lib.storage as storage
    payload.update(lifecycle_status=lifecycle.get('status') if lifecycle else None,
                   storage_status=storage.storage_status())
    decision = _rust_call('http_transport.evaluate_storage_write_fence', payload, sanitize=True)
    return None if decision['action'] == 'allow' else _fence_api_error(decision)


async def enforce_boot_gate():
    """Return a truthful 503 for API calls the unfinished boot cannot serve."""
    runner = current_app.extensions.get('tofu_boot_runner')
    if runner is None:
        return None
    payload: dict[str, Any] = {
        'has_runner': True, 'method': request.method, 'path': request.path,
        'runner_status': str(getattr(runner, 'status', '') or ''),
    }
    if _rust_call('http_transport.evaluate_boot_gate', payload)['action'] == 'allow':
        return None
    from quart.utils import run_sync
    from lib.server.server_boot_readiness import BOOT_RETRY_AFTER_SECONDS, application_boot_snapshot
    payload['snapshot'] = await run_sync(application_boot_snapshot)(current_app._get_current_object())
    payload['boot_retry_after_seconds'] = BOOT_RETRY_AFTER_SECONDS
    decision = _rust_call('http_transport.evaluate_boot_gate', payload, sanitize=True)
    return None if decision['action'] == 'allow' else _fence_api_error(decision)


def _preview_fence(kind: str, path: str, method: str | None = None):
    if not current_app.extensions.get('tofu_distributed_preview_read_only', False):
        return None
    decision = _rust_call('http_transport.evaluate_distributed_preview_fence', {
        'enabled': True, 'kind': kind, 'method': method, 'path': path,
    })
    if decision['action'] == 'allow':
        return None
    from lib.api_v4 import problem_response
    return problem_response(
        status=decision['status'], code=decision['code'], title=decision['title'],
        detail=decision['detail'], instance=decision['instance'], headers=decision['headers'],
    )


async def enforce_distributed_preview_write_fence():
    return _preview_fence('http', request.path, request.method)


async def enforce_distributed_preview_websocket_fence():
    return _preview_fence('websocket', websocket.path)


async def log_response(response: Any) -> Any:
    """Observe one request and echo its correlation id on the response."""
    rid, status = req_id(), response.status_code
    started_at = getattr(request, '_start_time', None)
    elapsed = None if started_at is None else max(0.0, time.time() - started_at)
    try:
        raw_content_length = response.headers.get('Content-Length')
    except Exception as error:
        logger.debug('[HTTP] response Content-Length unavailable: %s', error)
        raw_content_length = None

    try:
        from lib.observability import record_http_request, route_template_for_request
        mono = getattr(request, '_start_monotonic', None)
        duration = max(0.0, time.monotonic() - mono) if mono is not None else (elapsed or 0.0)
        record_http_request(request.method, route_template_for_request(request), status, duration)
    except Exception as metrics_error:
        logger.debug('[Metrics] HTTP observation skipped: %s', metrics_error)

    classified = _rust_call('http_transport.classify_response_log', {
        'rid': rid, 'method': request.method, 'path': request.path,
        'full_path': request.full_path, 'status': status,
        'content_length': raw_content_length, 'elapsed': elapsed,
        'request_log_env': _request_log_env(),
    }, sanitize=True)
    if classified.get('size_error'):
        logger.debug('%s', classified['size_error'])
    logger.log(int(classified['level']), '%s', classified['message'])
    response.headers['X-Request-ID'] = rid
    return response


async def clear_request_id(error: BaseException | None) -> None:
    if error:
        rid = req_id()
        if isinstance(error, asyncio.CancelledError):
            logger.debug('[%s] Request teardown: client disconnected', rid)
        else:
            logger.warning('[%s] Request teardown with exception: %s', rid, error)
    set_req_id('')


def register_request_lifecycle(
    app: Any, *,
    before_storage_write_fence: Sequence[Callable[[], Any]] = (),
    distributed_preview_read_only: bool = False,
) -> bool:
    key = 'tofu_http_request_lifecycle_registered'
    if app.extensions.get(key):
        return False
    app.extensions['tofu_distributed_preview_read_only'] = bool(distributed_preview_read_only)
    app.before_request(assign_request_id_and_log)
    for hook in before_storage_write_fence:
        app.before_request(hook)
    for hook in (enforce_boot_gate, enforce_distributed_preview_write_fence, enforce_storage_write_fence):
        app.before_request(hook)
    app.before_websocket(enforce_distributed_preview_websocket_fence)
    app.after_request(log_response)
    app.teardown_request(clear_request_id)
    app.extensions[key] = True
    return True


__all__ = [
    'HEAVY_RESPONSE_BYTES', 'QUIET_PREFIXES', 'SEMANTICALLY_REPORTED_CLIENT_ERRORS',
    'SLOW_THRESHOLD_S', 'assign_request_id_and_log', 'clear_request_id',
    'enforce_boot_gate', 'enforce_distributed_preview_websocket_fence',
    'enforce_distributed_preview_write_fence', 'enforce_storage_write_fence',
    'format_size', 'log_response', 'register_request_lifecycle', 'response_size',
]
