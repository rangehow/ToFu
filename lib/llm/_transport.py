# HOT_PATH
"""Shared transport layer: retry config, HTTP helpers, Rust-backed progress & watchdog."""

import asyncio
from dataclasses import dataclass
import math
import os
import random
import threading
import time
import weakref
from concurrent.futures import Future
from concurrent.futures import wait as wait_futures

import httpx
import requests

import lib as _lib
from lib.llm._rust_bridge import (
    call as _rust_call,
    daemon_generation as _daemon_generation,
    queue_drop as _queue_drop,
)
from lib.llm.llm_errors import AbortedError, LocalRequestPreparationError
from lib.llm.stream_result import ProviderStreamEvidence
from lib.log import get_logger
from runtime_guards import deployment_resource_default

logger = get_logger(__name__)


def transport_owner_scope(owner_user_id: object | None) -> str:
    if owner_user_id is None or owner_user_id == '':
        return ''
    from lib.identity import require_user_id

    return str(require_user_id(
        owner_user_id, context='LLM desktop egress owner'))


def _bounded_env_int(name, default, minimum, maximum):
    try:
        value = int(os.environ.get(name, default))
    except (TypeError, ValueError):
        logger.warning('[Transport] invalid %s=%r; using %s',
                       name, os.environ.get(name), default)
        value = int(default)
    return max(minimum, min(maximum, value))


LLM_MAX_CONNECTIONS = None
LLM_MAX_KEEPALIVE_CONNECTIONS = _bounded_env_int(
    'TOFU_LLM_MAX_KEEPALIVE_CONNECTIONS',
    deployment_resource_default('TOFU_SYNC_WORKERS') * 2, 1, 8192)
LLM_KEEPALIVE_EXPIRY_S = _bounded_env_int(
    'TOFU_LLM_KEEPALIVE_EXPIRY_SECS', 15, 1, 300)

POST_TERMINAL_DRAIN_TIMEOUT_S = 0.1
POST_TERMINAL_DRAIN_MAX_BYTES = 64 << 10
POST_TERMINAL_DRAIN_MAX_CHUNKS = 32


def drain_completed_sync_stream(chunks, *, response, watchdog,
                                abort_check=None, on_chunk=None) -> bool:
    from lib.desktop.egress import EgressUnavailable

    deadline = time.monotonic() + POST_TERMINAL_DRAIN_TIMEOUT_S
    drained_bytes = 0

    def check_abort():
        if watchdog.aborted or (abort_check is not None and abort_check()):
            raise AbortedError('User aborted during stream cleanup')

    watchdog.arm_read_deadline(
        POST_TERMINAL_DRAIN_TIMEOUT_S,
        lambda: interrupt_response_read(response))
    try:
        for _ in range(POST_TERMINAL_DRAIN_MAX_CHUNKS):
            check_abort()
            if time.monotonic() >= deadline or watchdog.read_deadline_expired:
                return False
            try:
                chunk = next(chunks)
            except StopIteration:
                check_abort()
                return not watchdog.read_deadline_expired
            except AbortedError:
                raise
            except (requests.RequestException, OSError, EgressUnavailable) as error:
                check_abort()
                logger.debug('[Transport] post-terminal cleanup read failed: %s',
                             type(error).__name__)
                return False
            check_abort()
            drained_bytes += len(chunk)
            if drained_bytes > POST_TERMINAL_DRAIN_MAX_BYTES:
                return False
            if on_chunk is not None:
                on_chunk(chunk)
            if drained_bytes >= POST_TERMINAL_DRAIN_MAX_BYTES:
                return False
        return False
    finally:
        watchdog.cancel()


async def drain_completed_stream(chunks, *, abort_check=None, on_chunk=None) -> bool:
    deadline = time.monotonic() + POST_TERMINAL_DRAIN_TIMEOUT_S
    drained_bytes = 0
    timeout = asyncio.timeout(POST_TERMINAL_DRAIN_TIMEOUT_S)
    try:
        async with timeout:
            for _ in range(POST_TERMINAL_DRAIN_MAX_CHUNKS):
                if abort_check is not None and abort_check():
                    raise AbortedError('User aborted during stream cleanup')
                if time.monotonic() >= deadline:
                    return False
                try:
                    chunk = await anext(chunks)
                except StopAsyncIteration:
                    return True
                except AbortedError:
                    raise
                except (httpx.RequestError, OSError) as error:
                    logger.debug('[Transport] post-terminal cleanup read failed: %s',
                                 type(error).__name__)
                    return False
                drained_bytes += len(chunk)
                if drained_bytes > POST_TERMINAL_DRAIN_MAX_BYTES:
                    return False
                if on_chunk is not None:
                    on_chunk(chunk)
                if drained_bytes >= POST_TERMINAL_DRAIN_MAX_BYTES:
                    return False
    except TimeoutError:
        if not timeout.expired():
            raise
        return False
    return False


def _env_float(name: str, default: float, *, allow_zero: bool = False) -> float:
    try:
        v = float(os.environ.get(name, str(default)))
        return default if (v < 0 if allow_zero else v <= 0) else v
    except (ValueError, TypeError) as e:
        logger.debug('[Transport] %s parse failed, using default: %s', name, e)
        return default


CONNECT_TIMEOUT = _env_float('TOFU_LLM_CONNECT_TIMEOUT', 10.0)
WRITE_TIMEOUT = 60.0
ABORT_POLL_INTERVAL = _env_float('TOFU_LLM_ABORT_POLL_INTERVAL', 0.5)
IDLE_HEARTBEAT_S = _env_float('TOFU_LLM_IDLE_HEARTBEAT_S', 20.0, allow_zero=True)


def classify_request_transport_error(exc, *, base_url='', write_timeout=None,
                                     read_timeout=None):
    import ssl
    from lib.http_transport.connection_setup import RoutesExhausted
    from lib.http_transport.outbound import NetworkRequestCancelled
    from lib.llm.llm_errors import (
        EndpointUnreachableError, RequestTransportError,
        RequestUploadTimeoutError, ResponseReadTimeoutError,
        SubscriptionConnectionError,
    )
    from urllib3.exceptions import ConnectTimeoutError, ReadTimeoutError

    pending, chain, seen = [exc], [], set()
    while pending and len(chain) < 16:
        item = pending.pop()
        if not isinstance(item, BaseException) or id(item) in seen:
            continue
        seen.add(id(item))
        chain.append(item)
        pending.extend(a for a in item.args if isinstance(a, BaseException))
        pending.extend([item.__cause__, getattr(item, 'reason', None)])
    try:
        prepared = getattr(exc, 'request', None)
    except RuntimeError:
        prepared = None
    content = getattr(prepared, 'body', None)
    if content is None and isinstance(prepared, httpx.Request):
        try:
            content = prepared.content
        except httpx.RequestNotRead:
            pass
    request_bytes = len(content) if isinstance(content, (bytes, bytearray)) else None
    plan = _rust_call("transport_classify_error", {
        "is_request_transport_error": isinstance(exc, RequestTransportError),
        "is_network_request_cancelled": isinstance(exc, NetworkRequestCancelled),
        "is_routes_exhausted": isinstance(exc, RoutesExhausted),
        "is_httpx_connect_error": isinstance(exc, httpx.ConnectError),
        "is_httpx_pool_timeout": isinstance(exc, httpx.PoolTimeout),
        "is_timeout_exception": isinstance(exc, (requests.exceptions.Timeout, httpx.TimeoutException)),
        "is_requests_connection_error": isinstance(exc, requests.exceptions.ConnectionError),
        "has_httpx_write_timeout": any(isinstance(e, httpx.WriteTimeout) for e in chain),
        "has_connect_timeout": any(isinstance(e, (
            requests.exceptions.ConnectTimeout, ConnectTimeoutError, httpx.ConnectTimeout)) for e in chain),
        "has_timeout_write_msg": any(
            isinstance(e, TimeoutError) and 'write operation timed out' in str(e).lower() for e in chain),
        "has_requests_ssl_or_cert": any(
            isinstance(e, requests.exceptions.SSLError) or 'certificate' in type(e).__name__.lower() for e in chain),
        "has_ssl_error": any(isinstance(e, ssl.SSLError) for e in chain),
        "has_read_timeout": any(isinstance(e, (
            requests.exceptions.ReadTimeout, ReadTimeoutError, httpx.ReadTimeout)) for e in chain),
        "cause_type": type(chain[-1]).__name__,
        "base_url": base_url or '',
        "write_timeout": write_timeout,
        "read_timeout": read_timeout,
        "request_bytes": request_bytes,
    })
    action = plan["action"]
    if action == "passthrough":
        return exc
    if action == "AbortedError":
        return AbortedError(plan["message"])
    if action == "SubscriptionConnectionError":
        return SubscriptionConnectionError(base_url=plan["base_url"])
    if action == "EndpointUnreachableError":
        return EndpointUnreachableError(plan["message"], base_url=plan["base_url"])
    if action == "RequestUploadTimeoutError":
        return RequestUploadTimeoutError(
            base_url=plan["base_url"], timeout_seconds=plan["timeout_seconds"],
            request_bytes=plan["request_bytes"], cause_type=plan["cause_type"])
    if action == "ResponseReadTimeoutError":
        return ResponseReadTimeoutError(
            base_url=plan["base_url"], timeout_seconds=plan["timeout_seconds"],
            cause_type=plan["cause_type"])
    return RequestTransportError(
        failure_stage=plan["failure_stage"], reason=plan["reason"],
        base_url=plan["base_url"], cause_type=plan["cause_type"])


_STREAM_IDLE_TIMEOUT_ENV = 'TOFU_LLM_IDLE_STREAM_TIMEOUT_S'
_DEPRECATED_STREAM_IDLE_TIMEOUT_ENVS = (
    'TOFU_LLM_SEMANTIC_IDLE_TIMEOUT_S',
    'TOFU_LLM_NO_ACTIONABLE_TIMEOUT_S',
)


def _stream_idle_timeout_from_environment() -> float:
    res = _rust_call("transport_resolve_idle_timeout", {
        "primary_name": _STREAM_IDLE_TIMEOUT_ENV,
        "primary_value": os.environ.get(_STREAM_IDLE_TIMEOUT_ENV),
        "aliases": [[a, os.environ.get(a)] for a in _DEPRECATED_STREAM_IDLE_TIMEOUT_ENVS],
    })
    for msg in res.get("warnings") or ():
        logger.warning('%s', msg)
    return float(res["seconds"])


IDLE_STREAM_TIMEOUT_S = _stream_idle_timeout_from_environment()


def stream_idle_timeout_seconds() -> float:
    val = IDLE_STREAM_TIMEOUT_S
    if isinstance(val, (int, float, str, bool)) and not (
            isinstance(val, float) and not math.isfinite(val)):
        wire = val
    else:
        wire = None
    return float(_rust_call("transport_resolve_idle_timeout", {"symbol_value": wire})["seconds"])


SILENT_STREAM_DEADLINE_SECONDS = 900.0
SILENT_STREAM_DEADLINE_CAUSE = 'stream_silence'


def silent_stream_deadline_seconds() -> float:
    return SILENT_STREAM_DEADLINE_SECONDS


def silent_stream_timeout_error(*, base_url='', timeout_seconds=None):
    from lib.llm.llm_errors import ResponseReadTimeoutError

    return ResponseReadTimeoutError(
        base_url=base_url,
        timeout_seconds=(silent_stream_deadline_seconds()
                         if timeout_seconds is None else timeout_seconds),
        cause_type=SILENT_STREAM_DEADLINE_CAUSE)


SEMANTIC_IDLE_TIMEOUT_S = 0.0
NO_ACTIONABLE_OUTPUT_TIMEOUT_S = 0.0


@dataclass(frozen=True, slots=True)
class StreamWaitStatus:
    """Current-attempt status delivered to the waiting HUD."""

    kind: str
    request_elapsed_s: float
    transport_idle_s: float
    semantic_idle_s: float
    response_headers_seen: bool
    transport_byte_count: int
    sse_event_count: int
    reasoning_chars: int
    content_chars: int
    tool_call_count: int
    tool_name: str = ''
    tool_call_id: str = ''
    tool_call_elapsed_s: float = 0.0


def wait_status_from_dict(data: dict) -> StreamWaitStatus:
    return StreamWaitStatus(
        kind=data['kind'],
        request_elapsed_s=float(data['request_elapsed_s']),
        transport_idle_s=float(data['transport_idle_s']),
        semantic_idle_s=float(data['semantic_idle_s']),
        response_headers_seen=bool(data['response_headers_seen']),
        transport_byte_count=int(data['transport_byte_count']),
        sse_event_count=int(data['sse_event_count']),
        reasoning_chars=int(data['reasoning_chars']),
        content_chars=int(data['content_chars']),
        tool_call_count=int(data['tool_call_count']),
        tool_name=str(data.get('tool_name') or ''),
        tool_call_id=str(data.get('tool_call_id') or ''),
        tool_call_elapsed_s=float(data.get('tool_call_elapsed_s') or 0.0),
    )


def evidence_from_dict(ev: dict) -> ProviderStreamEvidence:
    return ProviderStreamEvidence(
        request_elapsed_ms=int(ev['request_elapsed_ms']),
        response_headers_seen=bool(ev['response_headers_seen']),
        transport_byte_count=int(ev['transport_byte_count']),
        sse_event_count=int(ev['sse_event_count']),
        reasoning_chars=int(ev['reasoning_chars']),
        reasoning_chunks=int(ev['reasoning_chunks']),
        content_chars=int(ev['content_chars']),
        content_chunks=int(ev['content_chunks']),
        tool_call_count=int(ev['tool_call_count']),
        tool_argument_chars=int(ev['tool_argument_chars']),
        tool_argument_chunks=int(ev['tool_argument_chunks']),
        provider_finish_seen=bool(ev['provider_finish_seen']),
        done_seen=bool(ev['done_seen']),
        malformed_frame_count=int(ev['malformed_frame_count']),
        semantic_progress_timeout=bool(ev['semantic_progress_timeout']),
        semantic_idle_timeout_ms=int(ev['semantic_idle_timeout_ms']),
        empty_response=bool(ev.get('empty_response', False)),
        tool_payload_missing=bool(ev.get('tool_payload_missing', False)),
        tool_payload_missing_cause=str(ev.get('tool_payload_missing_cause') or ''),
        client_aborted=bool(ev['client_aborted']),
        last_semantic_progress_age_ms=int(ev['last_semantic_progress_age_ms']),
        last_transport_activity_age_ms=int(ev['last_transport_activity_age_ms']),
        diagnostics=tuple(ev.get('diagnostics') or ()),
    )


class StreamProgress:
    """Single monotonic progress state machine for one provider attempt (Rust-backed)."""

    _MAX_DIAGNOSTICS = 4
    _MAX_DIAGNOSTIC_CHARS = 240

    def __init__(self, timeout_s=0, *, monotonic=None, started_at=None,
                 on_tool_call_open=None):
        self._timeout_s = max(0.0, float(timeout_s or 0))
        self._monotonic = monotonic or time.monotonic
        self._on_tool_call_open = on_tool_call_open
        origin = self._monotonic() if started_at is None else float(started_at)
        self._request_started_at = origin
        self._handle = _rust_call("stream_progress_new", {
            "timeout_s": self._timeout_s,
            "started_at": origin,
        })["handle"]
        self._gen = _daemon_generation()

    def __del__(self):
        handle = getattr(self, '_handle', None)
        if handle is not None:
            _queue_drop("stream_progress_drop", handle, getattr(self, '_gen', 0))

    def _now(self, value=None) -> float:
        return self._monotonic() if value is None else float(value)

    def _fire_tool_open(self, status_dict) -> None:
        if status_dict is not None and self._on_tool_call_open is not None:
            try:
                self._on_tool_call_open(wait_status_from_dict(status_dict))
            except Exception as e:
                logger.debug('[StreamProgress] on_tool_call_open raised: %s', e)

    def mark_response_headers(self, now=None) -> None:
        _rust_call("stream_progress_mark_headers", {
            "handle": self._handle, "now": self._now(now)})

    def mark_transport_activity(self, now=None) -> None:
        _rust_call("stream_progress_mark_activity", {
            "handle": self._handle, "now": self._now(now)})

    def mark_transport_bytes(self, byte_count: int, now=None) -> None:
        count = max(0, int(byte_count or 0))
        if count == 0:
            return
        _rust_call("stream_progress_mark_bytes", {
            "handle": self._handle, "byte_count": count, "now": self._now(now)})

    def mark_sse_event(self, now=None) -> None:
        _rust_call("stream_progress_mark_sse_event", {
            "handle": self._handle, "now": self._now(now)})

    def mark_reasoning(self, text: object, now=None) -> bool:
        if not isinstance(text, str) or not text.strip():
            return False
        return bool(_rust_call("stream_progress_mark_reasoning", {
            "handle": self._handle, "text": text, "now": self._now(now)}))

    def mark_content(self, text: object, now=None) -> bool:
        if not isinstance(text, str) or not text.strip():
            return False
        return bool(_rust_call("stream_progress_mark_content", {
            "handle": self._handle, "text": text, "now": self._now(now)}))

    def mark_tool_delta(
            self, *, recognized: bool = False, argument_delta: object = '',
            name: object = '', call_id: object = '', now=None) -> bool:
        argument = argument_delta if isinstance(argument_delta, str) else ''
        if not recognized and not argument:
            return False
        res = _rust_call("stream_progress_mark_tool_delta", {
            "handle": self._handle,
            "recognized": bool(recognized),
            "argument_delta": argument,
            "name": name if isinstance(name, str) else '',
            "call_id": call_id if isinstance(call_id, str) else '',
            "now": self._now(now),
        })
        if recognized:
            self._fire_tool_open(res.get("wait_status"))
        return bool(res["marked"])

    def mark_provider_finish(self, now=None) -> None:
        _rust_call("stream_progress_mark_finish", {"handle": self._handle})

    def mark_done(self, now=None) -> None:
        _rust_call("stream_progress_mark_done", {
            "handle": self._handle, "now": self._now(now)})

    def mark_client_aborted(self) -> None:
        _rust_call("stream_progress_mark_aborted", {"handle": self._handle})

    def mark_semantic_timeout(self) -> None:
        _rust_call("stream_progress_mark_semantic_timeout", {"handle": self._handle})

    def mark_malformed(self, count: int = 1, diagnostics=()) -> None:
        _rust_call("stream_progress_mark_malformed", {
            "handle": self._handle,
            "count": max(0, int(count or 0)),
            "diagnostics": [str(raw or '') for raw in (diagnostics or ())],
        })

    def timed_out(self, now=None) -> bool:
        return bool(_rust_call("stream_progress_timed_out", {
            "handle": self._handle, "now": self._now(now)}))

    def remaining_seconds(self, now=None):
        return _rust_call("stream_progress_remaining", {
            "handle": self._handle, "now": self._now(now)})

    def transport_idle_seconds(self, now=None) -> float:
        return float(_rust_call("stream_progress_transport_idle", {
            "handle": self._handle, "now": self._now(now)}))

    def transport_timed_out(self, timeout_s, now=None) -> bool:
        try:
            timeout = max(0.0, float(timeout_s or 0))
        except (TypeError, ValueError, OverflowError):
            return False
        if timeout <= 0:
            return False
        return self.transport_idle_seconds(now) >= timeout

    def transport_remaining_seconds(self, timeout_s, now=None):
        try:
            timeout = max(0.0, float(timeout_s or 0))
        except (TypeError, ValueError, OverflowError):
            return None
        if timeout <= 0:
            return None
        return max(0.0, timeout - self.transport_idle_seconds(now))

    def wait_status(self, now=None) -> StreamWaitStatus:
        return wait_status_from_dict(_rust_call("stream_progress_wait_status", {
            "handle": self._handle, "now": self._now(now)}))

    def evidence(self, now=None) -> ProviderStreamEvidence:
        return evidence_from_dict(_rust_call("stream_progress_evidence", {
            "handle": self._handle, "now": self._now(now)}))

    def snapshot(self, now=None) -> dict:
        return _rust_call("stream_progress_snapshot", {
            "handle": self._handle, "now": self._now(now)})

    notify_reasoning_progress = mark_reasoning

    def notify_actionable_output(self) -> None:
        _rust_call("stream_progress_mark_actionable", {
            "handle": self._handle, "now": self._now()})


_ORIG_TRANSPORT_IDLE_SECONDS = StreamProgress.transport_idle_seconds
SemanticStallClock = StreamProgress


def interrupt_response_read(response):
    if response is None:
        return
    from urllib3.response import HTTPResponse
    raw = getattr(response, 'raw', None)
    if not isinstance(raw, HTTPResponse):
        response.close()
        return
    if raw.closed:
        return
    shutdown = getattr(raw, 'shutdown', None)
    if callable(shutdown):
        try:
            shutdown()
        except (OSError, ValueError, RuntimeError) as error:
            logger.debug('[Transport] response read interrupt unavailable: %s',
                         type(error).__name__)
        return
    fp = getattr(getattr(raw, '_fp', None), 'fp', None)
    sock = getattr(getattr(fp, 'raw', None), '_sock', None)
    if sock is None:
        return
    import socket
    try:
        sock.shutdown(socket.SHUT_RD)
    except OSError as error:
        logger.debug('[Transport] legacy response read interrupt failed: %s',
                     type(error).__name__)


class StreamIdleWatchdog:
    """Watches one HTTP attempt while it is idle (Rust-backed state machine)."""

    def __init__(self, *, heartbeat_interval=0, on_beat=None,
                 on_progress=None, progress=None,
                 abort_check=None, on_abort=None, idle_timeout=0,
                 on_idle_timeout=None, actionable_timeout=0,
                 on_actionable_timeout=None):
        self._interval = float(heartbeat_interval or 0)
        self._on_beat = on_beat
        self._on_progress = on_progress
        self._abort_check = abort_check
        self._on_abort = on_abort
        self._idle_timeout = float(idle_timeout or 0)
        self._on_idle_timeout = on_idle_timeout
        self._done = threading.Event()
        self._wake = threading.Event()
        self._start_lock = threading.Lock()
        self._on_read_deadline = None
        self._on_attempt_deadline = None
        self._on_silence_deadline = None
        self._aborted = False
        self._idle_timed_out = False
        self._actionable_timed_out = False
        self._read_deadline_expired = False
        self._attempt_deadline_expired = False
        self._silence_deadline_expired = False
        self._started_at = time.monotonic()
        self.progress = progress or StreamProgress(0, started_at=self._started_at)
        res = _rust_call("watchdog_new", {
            "progress_handle": getattr(self.progress, '_handle', None),
            "heartbeat_interval": self._interval,
            "abort_poll_interval": float(ABORT_POLL_INTERVAL),
            "has_abort_check": self._abort_check is not None,
            "has_on_beat": self._on_beat is not None,
            "has_on_progress": self._on_progress is not None,
            "idle_timeout": self._idle_timeout,
            "silence_deadline": 0.0,
            "started_at": self._started_at,
            "async_mode": False,
        })
        self._handle = res["handle"]
        self._gen = _daemon_generation()
        self._should_start = bool(res["should_start"])
        self._thread = None

    def __del__(self):
        handle = getattr(self, '_handle', None)
        if handle is not None:
            _queue_drop("watchdog_drop", handle, getattr(self, '_gen', 0))

    @property
    def aborted(self):
        return self._aborted

    @property
    def idle_timed_out(self):
        return self._idle_timed_out

    @property
    def actionable_timed_out(self):
        return self._actionable_timed_out

    @property
    def read_deadline_expired(self):
        return self._read_deadline_expired

    @property
    def attempt_deadline_expired(self):
        return self._attempt_deadline_expired

    @property
    def silence_deadline_expired(self):
        return self._silence_deadline_expired

    def _apply_flags(self, flags: dict) -> None:
        self._aborted = bool(flags.get("aborted", self._aborted))
        self._idle_timed_out = bool(flags.get("idle_timed_out", self._idle_timed_out))
        self._attempt_deadline_expired = bool(
            flags.get("attempt_deadline_expired", self._attempt_deadline_expired))
        self._read_deadline_expired = bool(
            flags.get("read_deadline_expired", self._read_deadline_expired))
        self._silence_deadline_expired = bool(
            flags.get("silence_deadline_expired", self._silence_deadline_expired))

    def _arm(self, kind: str, seconds, *, require_positive: bool = True) -> bool:
        try:
            sec = float(seconds)
        except (TypeError, ValueError, OverflowError):
            return False
        if not math.isfinite(sec) or (require_positive and sec <= 0):
            return False
        res = _rust_call("watchdog_arm", {
            "handle": self._handle, "kind": kind,
            "seconds": sec, "now": time.monotonic(),
        })
        self._should_start = bool(res.get("should_start", self._should_start))
        if res.get("armed"):
            self._wake.set()
            self.start()
            return True
        return False

    def arm_silence_deadline(self, seconds, on_timeout):
        self._on_silence_deadline = on_timeout
        self._arm("silence_deadline", seconds)

    def arm_attempt_deadline(self, seconds, on_timeout):
        self._on_attempt_deadline = on_timeout
        self._arm("attempt_deadline", seconds)

    def arm_read_deadline(self, seconds, on_timeout):
        self._on_read_deadline = on_timeout
        self._arm("read_deadline", seconds, require_positive=False)

    def arm_stream_idle(self, timeout_s):
        self._arm("stream_idle", timeout_s or 0)

    def start(self):
        with self._start_lock:
            if self._thread is not None or self._done.is_set() or not self._should_start:
                return
            entered = threading.Event()

            def run():
                entered.set()
                self._run()

            self._thread = _carrier_pool('stream-idle-watchdog').submit(run)
            self._thread.add_done_callback(lambda _future: entered.set())
            entered.wait()
            if self._thread.done() and self._thread.exception() is not None:
                raise RuntimeError(str(self._thread.exception()))

    def join(self, timeout=None) -> bool:
        carrier = self._thread
        if carrier is None:
            return True
        wait_futures((carrier,), timeout=timeout)
        return carrier.done()

    def notify_activity(self):
        self.progress.mark_transport_activity()

    def notify_response_headers(self):
        self.progress.mark_response_headers()

    def notify_transport_bytes(self, byte_count):
        self.progress.mark_transport_bytes(byte_count)

    def notify_reasoning_progress(self, text) -> bool:
        return self.progress.mark_reasoning(text)

    def notify_actionable_output(self):
        self.progress.notify_actionable_output()

    def cancel(self):
        self._done.set()
        self._wake.set()

    def _run(self):
        _rust_call("watchdog_arm", {
            "handle": self._handle, "kind": "reset_beats", "now": time.monotonic()})
        callbacks = {
            "abort": (lambda: self._on_abort, '[Watchdog] on_abort raised: %s', False),
            "attempt_deadline": (lambda: self._on_attempt_deadline, '[Watchdog] attempt-deadline interrupt failed: %s', True),
            "read_deadline": (lambda: self._on_read_deadline, '[Watchdog] diagnostic interrupt failed: %s', True),
            "idle_timeout": (lambda: self._on_idle_timeout, '[Watchdog] on_idle_timeout raised: %s', False),
            "silence_deadline": (lambda: self._on_silence_deadline, '[Watchdog] silence-deadline interrupt failed: %s', True),
        }
        while not self._done.is_set():
            self._wake.clear()
            if self._done.is_set():
                return
            abort_triggered = False
            if self._abort_check is not None:
                try:
                    abort_triggered = bool(self._abort_check())
                except Exception as e:
                    logger.debug('[Watchdog] abort_check raised: %s', e)
            now = time.monotonic()
            idle_override = None
            if (getattr(self.progress, '_handle', None) is None
                    or type(self.progress).transport_idle_seconds is not _ORIG_TRANSPORT_IDLE_SECONDS):
                idle_override = float(self.progress.transport_idle_seconds(now))
            step = _rust_call("watchdog_step", {
                "handle": self._handle,
                "now": now,
                "abort_triggered": abort_triggered,
                "fallback_idle_s": idle_override,
            })
            self._apply_flags(step.get("flags") or {})
            if step["stop"]:
                reason = step.get("terminal_reason")
                entry = callbacks.get(reason)
                if entry is not None:
                    cb = entry[0]()
                    if cb is not None:
                        try:
                            cb()
                        except Exception as err:
                            logger.debug(entry[1], type(err).__name__ if entry[2] else err)
                return
            if step.get("fire_on_progress") and self._on_progress is not None:
                try:
                    self._on_progress(wait_status_from_dict(step["progress_status"]))
                except Exception as e:
                    logger.debug('[Watchdog] on_progress raised: %s', e)
            if step.get("fire_on_beat") and self._on_beat is not None:
                try:
                    self._on_beat(float(step["beat_idle_s"]))
                except Exception as e:
                    logger.debug('[Watchdog] on_beat raised: %s', e)
            self._wake.wait(max(float(step.get("wait_s") or 0.001), 0.001))


MAX_STREAM_RETRIES = 4
RETRY_BACKOFF_BASE = 3
RETRY_BACKOFF_MAX = 30
RETRY_JITTER = 1.0
ABORT_POLL_INTERVAL_S = 0.5


def retry_wait(attempt: int) -> float:
    res = _rust_call("transport_retry_plan", {
        "attempt": int(attempt),
        "max_retries": int(attempt) + 1,
        "aborted": False,
        "is_subscription_connection_error": False,
        "jitter_unit": random.uniform(-1.0, 1.0),
    })
    return float(res["wait_s"])


def abortable_sleep(seconds: float, abort_check=None,
                    interval: float = ABORT_POLL_INTERVAL_S):
    if not abort_check:
        time.sleep(seconds)
        return
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if abort_check():
            raise AbortedError('User aborted during retry backoff')
        time.sleep(min(interval, max(0, deadline - time.monotonic())))


async def async_abortable_sleep(seconds: float, abort_check=None,
                                interval: float = ABORT_POLL_INTERVAL_S):
    if not abort_check:
        await asyncio.sleep(seconds)
        return
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if abort_check():
            raise AbortedError('User aborted during retry backoff')
        await asyncio.sleep(min(interval, max(0, deadline - time.monotonic())))


_carrier_pools: dict = {}
_carrier_pools_lock = threading.Lock()


def _carrier_pool(role: str):
    with _carrier_pools_lock:
        pool = _carrier_pools.get(role)
        if pool is None:
            from tofu_workers.executor import DemandExecutor
            pool = _carrier_pools[role] = DemandExecutor(
                max_workers=1, queue_capacity=0, max_abandoned_workers=1,
                thread_name_prefix=role, metric_pool=role, daemon_workers=True)
        return pool


def post_headers_abortable(post_fn, *, is_aborted, poll_interval=None,
                           first_byte_deadline=None, timeout_seconds=None,
                           deadline_cause='response_headers'):
    outcome: Future = Future()
    abandoned = threading.Event()
    from lib.http_transport.provider_pacing import current_paced_send, paced_send
    pacing_ticket = current_paced_send()

    def _run_post():
        resp = None
        try:
            from lib.http_transport.outbound import network_cancellation
            with network_cancellation(lambda: abandoned.is_set() or bool(
                    is_aborted and is_aborted())), paced_send(pacing_ticket):
                resp = post_fn()
            outcome.set_result(resp)
        except BaseException as error:
            outcome.set_exception(error)
        finally:
            if abandoned.is_set() and resp is not None:
                try:
                    resp.close()
                except Exception as close_error:
                    logger.warning('[Transport] abandoned response close failed: %s',
                                   type(close_error).__name__)

    try:
        worker = _carrier_pool('llm-post-headers').submit(_run_post)
    except RuntimeError as error:
        raise LocalRequestPreparationError(
            f'llm-post-headers thread could not start: {error}',
            stage='thread_start') from error
    while True:
        wait = poll_interval or ABORT_POLL_INTERVAL
        if first_byte_deadline is not None:
            remaining = first_byte_deadline - time.monotonic()
            if remaining <= 0:
                abandoned.set()
                from lib.llm.llm_errors import ResponseReadTimeoutError
                raise ResponseReadTimeoutError(
                    timeout_seconds=timeout_seconds, cause_type=deadline_cause)
            wait = min(wait, remaining)
        wait_futures((worker,), timeout=wait)
        if worker.done():
            if worker.exception() is not None:
                raise LocalRequestPreparationError(
                    f'llm-post-headers thread could not start: {worker.exception()}',
                    stage='thread_start') from worker.exception()
            break
        if is_aborted is not None and is_aborted():
            abandoned.set()
            raise AbortedError('User aborted while awaiting response headers')
    return outcome.result()


def attach_limit_learned(usage, limit_learned):
    if not limit_learned:
        return usage
    if usage is None:
        usage = {}
    usage['_model_limit_learned'] = limit_learned
    return usage


def apply_model_limit_retry(body, err, log_prefix=''):
    body['max_tokens'] = err.detected_limit
    logger.warning('%s ⚙️ Auto-learned max_tokens for %s: %d → %d, retrying…',
                   log_prefix, err.model, err.requested_limit, err.detected_limit)
    return {
        'model': err.model,
        'old_limit': err.requested_limit,
        'new_limit': err.detected_limit,
    }


def prepare_retryable_wait(attempt, err, abort_check, log_prefix='', *, max_retries=None):
    from lib.llm.llm_errors import SubscriptionConnectionError
    is_sub = isinstance(err, SubscriptionConnectionError)
    plan = _rust_call("transport_retry_plan", {
        "attempt": int(attempt),
        "max_retries": MAX_STREAM_RETRIES if max_retries is None else int(max_retries),
        "aborted": bool(abort_check and abort_check()) if attempt < (MAX_STREAM_RETRIES if max_retries is None else max_retries) else False,
        "is_subscription_connection_error": is_sub,
    })
    if plan["action"] == "abort":
        logger.debug('%s ✋ Abort detected before retry sleep, stopping.', log_prefix)
        raise AbortedError(plan["abort_message"])
    if plan["action"] == "retry":
        wait = 0.0 if is_sub else retry_wait(attempt)
        logger.warning('%s ⚠ Transient error (attempt %d): %s: %s — retrying in %.1fs …',
                       log_prefix, plan["attempt_num"], type(err).__name__, err, wait)
        return wait
    logger.error('%s ✖ All %d attempts failed.', log_prefix,
                 plan["total_attempts"], exc_info=True)
    raise err


def headers():
    key = _lib.LLM_API_KEYS[0] if _lib.LLM_API_KEYS else ''
    return {'Content-Type': 'application/json', 'Authorization': f'Bearer {key}'}


def chat_url():
    return f'{_lib.LLM_BASE_URL}/chat/completions'


_sync_session: "requests.Session | None" = None
_sync_session_lock = threading.Lock()


def get_sync_session() -> "requests.Session":
    global _sync_session
    if _sync_session is None:
        with _sync_session_lock:
            if _sync_session is None:
                from lib.http_transport.outbound import managed_session
                from lib.llm._sync_http import model_http_adapter
                adapter = model_http_adapter(
                    write_timeout=WRITE_TIMEOUT,
                    pool_connections=LLM_MAX_KEEPALIVE_CONNECTIONS,
                    pool_maxsize=LLM_MAX_KEEPALIVE_CONNECTIONS,
                    max_retries=0,
                    pool_block=False,
                )
                _sync_session = managed_session(adapter=adapter)
                logger.debug('[Transport] Created shared requests.Session')
    return _sync_session


_async_clients: "weakref.WeakKeyDictionary" = weakref.WeakKeyDictionary()
_async_clients_lock = threading.Lock()


def get_async_client(proxy_url=None, *, automatic=False) -> "httpx.AsyncClient":
    loop = asyncio.get_event_loop()
    with _async_clients_lock:
        by_proxy = _async_clients.get(loop)
        if by_proxy is None:
            by_proxy = {}
            _async_clients[loop] = by_proxy
        key = (proxy_url, automatic)
        client = by_proxy.get(key)
        if client is None or client.is_closed:
            from lib.http_transport.outbound_async import managed_async_client
            client = managed_async_client(
                proxy=proxy_url, automatic=automatic,
                timeout=httpx.Timeout(connect=CONNECT_TIMEOUT, read=None,
                                      write=WRITE_TIMEOUT, pool=None),
                limits=httpx.Limits(
                    max_connections=LLM_MAX_CONNECTIONS,
                    max_keepalive_connections=LLM_MAX_KEEPALIVE_CONNECTIONS,
                    keepalive_expiry=LLM_KEEPALIVE_EXPIRY_S,
                ),
                follow_redirects=False,
            )
            by_proxy[key] = client
            logger.debug('[Transport] Created shared httpx.AsyncClient route=%s',
                         'configured-proxy' if proxy_url else 'direct')
        return client


def reset_pools_for_test():
    global _sync_session
    with _sync_session_lock:
        if _sync_session is not None:
            try:
                _sync_session.close()
            except Exception as e:
                logger.debug('[Transport] sync session close failed: %s', e)
        _sync_session = None
    with _async_clients_lock:
        for by_proxy in list(_async_clients.values()):
            for client in list(by_proxy.values()):
                try:
                    if not client.is_closed:
                        client._transport = None  # noqa: SLF001
                except Exception as e:
                    logger.debug('[Transport] async client drop failed: %s', e)
        _async_clients.clear()
