"""Bounded observation of dispatcher transport invocations (Rust-backed label sanitizer)."""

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
        'value': str(value or ''),
        'limit': int(limit),
    }))


def _key_hint(slot) -> str:
    return secret_hint(getattr(slot, 'api_key', '') or '')[:64]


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
        self.ordinal += 1
        fields = dict(spanId='provider:' + uuid.uuid4().hex,
                      requestLevel='provider_attempt', attempt=self.ordinal,
                      attemptScope='dispatcher', model=_label(slot.model),
                      providerId=_label(slot.routing_provider_id or slot.provider_id),
                      keyHint=_key_hint(slot))
        started = time.monotonic()
        self._notify('start', fields)
        return fields, started

    def _complete(self, fields, started, result=None, error=None):
        fields = dict(fields, durationMs=max(0, int((time.monotonic() - started) * 1000)))
        if error is not None:
            aborted = type(error).__name__ in ('AbortedError', 'CancelledError', 'GeneratorExit')
            fields.update(status='aborted' if aborted else 'failed',
                          errorKind=type(error).__name__[:160])
            envelope_kind = '' if aborted else _envelope_kind(error)
            if envelope_kind:
                fields['envelopeKind'] = envelope_kind
            code = getattr(error, 'status_code', None)
            if isinstance(code, int) and 0 < code <= 599:
                fields['statusCode'] = code
        else:
            fields.update(status='succeeded' if result.is_verified_complete else 'failed',
                          finishReason=_label(result[1], 80),
                          streamState=result.state.value)
        self._notify('complete', fields)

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
