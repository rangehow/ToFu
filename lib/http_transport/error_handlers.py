"""Global Quart HTTP error mapping with stable API/HTML wire contracts.

Wire-contract planning and log classification live in pure Rust
(`tofu_server_platform::http_transport::http_policy::plan_http_error_response`).
"""
from __future__ import annotations

from typing import TYPE_CHECKING, Any

from quart import current_app, make_response, request, websocket
from werkzeug.exceptions import HTTPException

from lib.api_response import (
    api_internal_error, api_method_not_allowed, api_not_found, api_payload_too_large,
)
from lib.log import get_logger, req_id
from lib.runtime._rust_bridge import call as _rust_call

if TYPE_CHECKING:
    from lib.storage import StorageError

logger = get_logger('server.lifecycle')


def _explicit_exception_info(error: BaseException) -> tuple[type, BaseException, Any]:
    original = getattr(error, 'original_exception', None)
    failure = original if isinstance(original, BaseException) else error
    return type(failure), failure, failure.__traceback__


def _storage_outage_cause(error: BaseException) -> StorageError | None:
    from lib.storage import StorageError
    from lib.storage.errors import TRANSIENT_STORAGE_CODES

    cause = error.__cause__
    for _ in range(8):
        if cause is None:
            return None
        if isinstance(cause, StorageError):
            return cause if cause.code in TRANSIENT_STORAGE_CODES else None
        cause = cause.__cause__
    return None


def is_api_request() -> bool:
    return safe_method_path()[1].startswith('/api/')


def safe_method_path() -> tuple[str, str]:
    try:
        return request.method, request.path
    except RuntimeError:
        try:
            return 'WS', websocket.path
        except RuntimeError as error:
            logger.debug('[HTTP] no request or websocket context: %s', error)
            return '?', '?'


async def _dispatch_error_plan(kind: str, error: Any = None, **extra: Any):
    method, path = safe_method_path()
    plan = _rust_call('http_transport.plan_http_error_response', {
        'kind': kind, 'method': method, 'path': path, 'request_id': req_id() or '-', **extra,
    }, sanitize=True)
    if (log_spec := plan.get('log')):
        exc_info = _explicit_exception_info(error) if log_spec.get('exc_info') else None
        logger.log(int(log_spec['level']), '%s', log_spec['message'], exc_info=exc_info)
    resp = plan['response']
    rk = resp['kind']
    if rk == 'passthrough':
        return error
    if rk == 'v4_problem':
        from lib.api_v4 import problem_response
        return problem_response(status=resp['status'], code=resp['code'], title=resp['title'],
                                detail=resp['detail'], instance=resp['instance'])
    if rk == 'api_not_found':
        return api_not_found(resp['message'])
    if rk == 'api_payload_too_large':
        return api_payload_too_large(current_app.config['MAX_CONTENT_LENGTH'])
    if rk == 'api_method_not_allowed':
        return api_method_not_allowed()
    if rk == 'api_internal_error':
        return api_internal_error(error, log_traceback=False)
    if rk == 'api_storage_error':
        from lib.api_response import api_error
        return api_error(resp['code'], status=resp['status'], message=resp['message'],
                         retryAfter=resp['retry_after'], operationId=resp['operation_id'])
    if rk == 'api_bad_request':
        from lib.api_response import api_bad_request
        return api_bad_request(resp['message'], **({'field': resp['field']} if resp.get('field') else {}))
    return await make_response(resp['body'], resp['status'])


async def handle_not_found(_error: Any): return await _dispatch_error_plan('not_found')
async def handle_payload_too_large(_error: Any): return await _dispatch_error_plan('payload_too_large')
async def handle_method_not_allowed(_error: Any): return await _dispatch_error_plan('method_not_allowed')
async def handle_internal_error(error: BaseException): return await _dispatch_error_plan('internal_error', error)


async def handle_uncaught(error: BaseException):
    if isinstance(error, HTTPException):
        return await _dispatch_error_plan(
            'http_exception', error, status=int(error.code or 500),
            http_name=error.name or '', http_description=error.description or '')
    from lib.storage import StorageError, http_status_for_storage_error
    storage_error = error if isinstance(error, StorageError) else _storage_outage_cause(error)
    if storage_error is not None:
        return await _dispatch_error_plan(
            'storage_error', error, status=http_status_for_storage_error(storage_error),
            storage_code=storage_error.code, storage_operation_id=storage_error.operation_id,
            storage_retryable=bool(storage_error.retryable),
            storage_retry_after_ms=storage_error.retry_after_ms,
            storage_message=storage_error.message)
    from lib.error_envelope import BadRequest
    if isinstance(error, BadRequest):
        return await _dispatch_error_plan(
            'bad_request', error, error_text=str(error), bad_request_field=error.field or '')
    return await _dispatch_error_plan('uncaught', error, error_text=str(error))


def register_http_error_handlers(app: Any) -> bool:
    key = 'tofu_http_error_handlers_registered'
    if app.extensions.get(key):
        return False
    for code, handler in (
        (404, handle_not_found), (413, handle_payload_too_large),
        (405, handle_method_not_allowed), (500, handle_internal_error),
        (Exception, handle_uncaught),
    ):
        app.register_error_handler(code, handler)
    app.extensions[key] = True
    return True


__all__ = [
    'handle_internal_error', 'handle_method_not_allowed', 'handle_not_found',
    'handle_payload_too_large', 'handle_uncaught', 'is_api_request',
    'register_http_error_handlers', 'safe_method_path',
]
