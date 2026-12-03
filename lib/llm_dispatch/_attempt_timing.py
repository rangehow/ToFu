"""Bounded observation of dispatcher transport invocations (Rust-backed)."""

from __future__ import annotations

import time
import uuid

from lib.error_envelope import _classify_exception
from lib.llm.stream_result import ensure_provider_stream_result
from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger
from lib.secret_envelope import secret_hint
from ._route_trace import RouteAttemptTrace

logger = get_logger(__name__)


def _label(value, limit: int = 160) -> str:
    return str(_bridge.call('policy_sanitize_attempt_label', {
        'value': str(value or ''), 'limit': int(limit),
    }))


def _envelope_kind(error) -> str:
    try:
        return _classify_exception(error)
    except Exception as e:
        logger.debug('[AttemptTiming] envelope kind unavailable: %s', e)
        return ''


class AttemptObserver:
    def __init__(self, callback):
        self.callback = callback
        self.ordinal = 0
        self.route_trace = RouteAttemptTrace()

    def _notify(self, kind, fields):
        if self.callback is not None:
            try:
                self.callback(kind=kind, **fields)
            except Exception as e:
                logger.debug('[AttemptTiming] observer callback dropped: %s', e)

    def note_cause(self, cause):
        self.route_trace.note_cause(cause)

    def _start(self, slot):
        self.route_trace.start(slot)
        res = _bridge.call('policy_attempt_start', {
            'ordinal': int(self.ordinal),
            'span_id': 'provider:' + uuid.uuid4().hex,
            'model': str(slot.model or ''),
            'provider_id': str(slot.provider_id or ''),
            'routing_provider_id': str(slot.routing_provider_id or ''),
            'key_hint': secret_hint(getattr(slot, 'api_key', '') or ''),
        })
        self.ordinal = int(res['ordinal'])
        fields = dict(res['fields'])
        started = time.monotonic()
        self._notify('start', fields)
        return fields, started

    def _complete(self, fields, started, result=None, error=None):
        code = getattr(error, 'status_code', None) if error is not None else None
        is_int_code = isinstance(code, int) and not isinstance(code, bool)
        err_name = type(error).__name__ if error is not None else ''
        env = '' if (error is None or err_name in ('AbortedError', 'CancelledError', 'GeneratorExit')) else _envelope_kind(error)
        completed = _bridge.call('policy_attempt_complete', {
            'fields': fields,
            'duration_ms': max(0, int((time.monotonic() - started) * 1000)),
            'has_error': error is not None,
            'error_type_name': err_name,
            'envelope_kind': env,
            'status_code': code if is_int_code else None,
            'is_verified_complete': bool(result.is_verified_complete) if result is not None else False,
            'finish_reason': str(result[1] or '') if result is not None else '',
            'stream_state': str(result.state.value) if result is not None else '',
        })
        self._notify('complete', dict(completed))

    def call(self, transport, slot, *args, **kwargs):
        fields, started = self._start(slot)
        try:
            from lib.oauth.account_dispatch import call_in_account_scope
            result = ensure_provider_stream_result(call_in_account_scope(slot, transport, *args, **kwargs))
        except BaseException as error:
            self.note_cause(type(error).__name__)
            self._complete(fields, started, error=error)
            raise
        self._complete(fields, started, result=result)
        return result

    async def acall(self, transport, slot, *args, **kwargs):
        fields, started = self._start(slot)
        try:
            from lib.oauth.account_dispatch import scoped_account_dispatch
            with scoped_account_dispatch(slot):
                result = ensure_provider_stream_result(await transport(*args, **kwargs))
        except BaseException as error:
            self.note_cause(type(error).__name__)
            self._complete(fields, started, error=error)
            raise
        self._complete(fields, started, result=result)
        return result
