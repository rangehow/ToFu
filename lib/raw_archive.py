"""Bounded provider-wire capture for durable Request Inspector evidence.

The transport supplies the final protocol-specific request document and raw
response bytes. This owner preserves request and response values, keeps temporary
response growth bounded, compresses each part, and commits through semantic
storage operations without ever failing the model request. ``commit`` only hands
the capture to one bounded background writer (``_ArchiveWriter``); persistence
never runs on the provider call or the event loop (docs/LOGGING.md).
"""

from __future__ import annotations

import atexit
import base64
from collections import deque
from collections.abc import Mapping, Sequence
import os
import shutil
import tempfile
import threading
from typing import Any
import time
import uuid

import orjson

from lib._core_lib_rust_bridge import call as _rust_call
from lib.conversation_sync.settled_rows import is_exact_json, is_settled
from lib.log import get_logger
from lib.logging_pkg.log_record_values import text_value
from lib.raw_archive_contract import RAW_ARCHIVE_FREE_SPACE_WIRE_MAX_BYTES
from lib.agent_core.storage_errors import StorageError


logger = get_logger(__name__)

RAW_ARCHIVE_STORED_LIMIT_BYTES = 16 * 1024 * 1024
RAW_ARCHIVE_CAPTURE_LIMIT_BYTES = 64 * 1024 * 1024
_RAW_ARCHIVE_FALLBACK_BUDGET_MIB = 256
_RAW_ARCHIVE_MAX_BUDGET_MIB = 4096

def _capture_value(value: Any) -> Any:
    """Project JSON-compatible values without credential scanning or rewriting."""
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if is_settled(value) and is_exact_json(value):
        # Already a JSON tree of plain atoms: its own projection, shared.
        return value
    if isinstance(value, bytes):
        return value.decode("utf-8", errors="replace")
    if isinstance(value, Mapping):
        return {str(key): _capture_value(item) for key, item in value.items()}
    if isinstance(value, Sequence):
        return [_capture_value(item) for item in value]
    return text_value(value)


def _json_bytes(value: Any) -> bytes:
    return orjson.dumps(_capture_value(value), option=orjson.OPT_SORT_KEYS)


def _compressed_parts(request: bytes, response: bytes) -> tuple[bytes, bytes, bool]:
    packed = _rust_call('raw_archive.pack', {
        'request_b64': base64.b64encode(request).decode('ascii'),
        'response_b64': base64.b64encode(response).decode('ascii'),
        'stored_limit_bytes': int(RAW_ARCHIVE_STORED_LIMIT_BYTES),
        'response_complete': True,
        'capture_truncated': False,
    }, sanitize=True, strict=False)
    return (
        base64.b64decode(packed['request_blob_b64']),
        base64.b64decode(packed['response_blob_b64']),
        bool(packed['compressed_truncated']),
    )


def _configured_bytes(name: str, fallback_mib: int, maximum_mib: int) -> int:
    try:
        mib = int(os.environ.get(name, "") or fallback_mib)
    except (TypeError, ValueError, OverflowError):
        mib = fallback_mib
    return max(1, min(maximum_mib, mib)) * 1024 * 1024


def _configured_min_free_bytes() -> int:
    fallback = 256 * 1024 * 1024
    try:
        value = int(os.environ.get("TOFU_STORAGE_MIN_FREE_BYTES", "") or fallback)
    except (TypeError, ValueError, OverflowError):
        value = fallback
    return max(0, min(1024 * 1024 * 1024 * 1024, value))


_COMMIT_RETRYABLE_CODES = frozenset(
    {'database_timeout', 'database_busy', 'database_unavailable'})
_COMMIT_MAX_ATTEMPTS = 3

_SHED_PAUSE_BASE_S = 30.0
_SHED_PAUSE_MAX_S = 900.0


def _is_load_shed(exc: BaseException) -> bool:
    """The authority refused for capacity, not for a transient blip.

    storage.v2 maps a retryable ``database_resource_exhausted`` onto
    ``database_unavailable`` and keeps the wire code as the message (the
    convention the conversation repositories already match). The native
    authority reclaims its oldest archives at the owner and conversation
    ceilings instead of refusing (docs/LOGGING.md), so a refusal is
    host-pressure shedding; an engine that predates reclamation still refuses
    at the ceiling. Both pause capture. A deterministic per-request bound
    arrives non-retryable and keeps the ``database_resource_exhausted`` code:
    it fails one archive and never pauses capture.
    """
    return (isinstance(exc, StorageError)
            and exc.code == 'database_unavailable'
            and exc.message == 'database_resource_exhausted')


class _LoadShedPause:
    """Process-wide pause of optional archive commits while capacity is refused.

    A refused commit already cost the client's own replay loop, so retrying
    every later round paid that again per provider call and kept loading the
    authority that event and turn writes share. While paused a capture is
    dropped without an RPC; once a window ends exactly one commit probes (the
    window is reserved while it runs). Success resumes capture; another refusal
    doubles the window.
    """

    def __init__(self, clock=None) -> None:
        self._clock = clock or time.monotonic
        self._lock = threading.Lock()
        self._streak = 0
        self._until = 0.0
        self._skipped = 0

    def _window(self) -> float:
        return min(_SHED_PAUSE_MAX_S,
                   _SHED_PAUSE_BASE_S * 2 ** max(0, self._streak - 1))

    def paused(self) -> bool:
        """Count and refuse a capture inside the window without reserving a probe."""
        with self._lock:
            if self._streak and self._clock() < self._until:
                self._skipped += 1
                return True
            return False

    def admit(self) -> bool:
        with self._lock:
            if not self._streak:
                return True
            now = self._clock()
            if now < self._until:
                self._skipped += 1
                return False
            self._until = now + self._window()
            return True

    def record_success(self) -> None:
        with self._lock:
            if not self._streak:
                return
            skipped, self._streak, self._until, self._skipped = self._skipped, 0, 0.0, 0
        logger.info("Raw archive capture resumed; %d archive(s) were not "
                    "recorded while paused", skipped)

    def record_refusal(self, exc: BaseException) -> None:
        with self._lock:
            self._streak += 1
            window = self._window()
            self._until = self._clock() + window
            skipped, self._skipped = self._skipped, 0
        logger.warning(
            "Raw archive capture paused for %.0fs: the storage authority refused "
            "raw_archive.put (%s); %d archive(s) skipped since the last refusal. "
            "Request Inspector evidence is not recorded while paused.",
            window, exc, skipped)


_shed_pause = _LoadShedPause()

# Bounds the captures waiting for the writer by their resident bytes. Writer
# throughput is bounded by the storage authority, not by this queue, so a
# larger bound only delays the drop while holding more memory.
_PENDING_MEMORY_LIMIT_BYTES = 64 * 1024 * 1024
_RESPONSE_SPOOL_MEMORY_BYTES = 1024 * 1024
_EXIT_DRAIN_S = 5.0


class _ArchiveWriter:
    """Persist finished captures on one background thread, in submission order.

    Transports finish a capture on the provider call's thread, and the async
    relay finishes it on the event loop, before the model result returns.
    Compressing, hashing and the storage command (whose client replays refusals
    with backoff) therefore sat on every round's critical path, and on the
    relay it blocked every coroutine of the loop. Measured 2026-10-23: refused
    commits held their provider call p50 47 s, p90 290 s. ``submit`` is now a
    bounded enqueue. One writer, because the authority serializes commits:
    parallel writers would only contend with the event and turn writes that
    share it. An empty queue always admits one capture, so an oversized
    request is never starved; beyond the bound a capture is dropped and counted.
    """

    def __init__(self, memory_limit_bytes: int = _PENDING_MEMORY_LIMIT_BYTES) -> None:
        self._memory_limit_bytes = memory_limit_bytes
        self._condition = threading.Condition()
        self._pending: deque[RawArchiveCapture] = deque()
        self._pending_bytes = 0
        self._active = False
        self._closed = False
        self._dropped = 0
        self._thread: threading.Thread | None = None

    def submit(self, capture: "RawArchiveCapture") -> bool:
        if _shed_pause.paused():
            capture._release()
            return False
        size = capture._resident_bytes()
        first_drop = False
        with self._condition:
            admitted = not self._closed and (
                not self._pending
                or self._pending_bytes + size <= self._memory_limit_bytes)
            if admitted:
                self._pending.append(capture)
                self._pending_bytes += size
                self._ensure_thread_locked()
                self._condition.notify_all()
            elif not self._closed:
                first_drop = not self._dropped
                self._dropped += 1
            pending_bytes = self._pending_bytes
        if admitted:
            return True
        capture._release()
        if first_drop:
            logger.warning(
                "Raw archive writer is saturated (%d pending bytes, bound %d); "
                "dropping new captures until it drains",
                pending_bytes, self._memory_limit_bytes)
        return False

    def _ensure_thread_locked(self) -> None:
        if self._thread is not None and self._thread.is_alive():
            return
        self._thread = threading.Thread(
            target=self._run, name="raw-archive-writer", daemon=True)
        self._thread.start()

    def _run(self) -> None:
        while True:
            with self._condition:
                while not self._pending and not self._closed:
                    self._condition.wait()
                if not self._pending:
                    return
                capture = self._pending.popleft()
                self._pending_bytes -= capture._resident_bytes()
                self._active = True
            try:
                capture._persist()
            except Exception as exc:
                logger.warning("Raw archive writer failed: %s", exc)
            finally:
                with self._condition:
                    self._active = False
                    dropped = 0
                    if not self._pending:
                        dropped, self._dropped = self._dropped, 0
                    self._condition.notify_all()
                if dropped:
                    logger.warning(
                        "Raw archive writer drained; %d capture(s) were dropped "
                        "while it was saturated", dropped)

    def flush(self, timeout: float) -> bool:
        """Wait until every submitted capture has been persisted or dropped."""
        deadline = time.monotonic() + max(0.0, timeout)
        with self._condition:
            while self._pending or self._active:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    return False
                self._condition.wait(remaining)
        return True

    def close(self, timeout: float) -> bool:
        """Drain for at most ``timeout`` seconds, then release what is left."""
        drained = self.flush(timeout)
        with self._condition:
            self._closed = True
            left = list(self._pending)
            self._pending.clear()
            self._pending_bytes = 0
            self._condition.notify_all()
        for capture in left:
            capture._release()
        if left:
            logger.warning("Raw archive writer closed with %d unpersisted "
                           "capture(s)", len(left))
        return drained


_writer = _ArchiveWriter()


def flush_pending_archives(timeout: float) -> bool:
    """Wait for submitted captures to settle; for shutdown and specifications."""
    return _writer.flush(timeout)


@atexit.register
def _close_writer_at_exit() -> None:
    _writer.close(_EXIT_DRAIN_S)


def _commit_with_retry(
    client: Any,
    payload: dict[str, Any],
    command_id: str,
) -> Any:
    # Evidence persistence is not user-latency-critical: the 'event' lane's
    # 10s acquisition cap (vs 2s for 'user') matches a network-filesystem
    # writer under cgroup pressure. raw_archive.put is idempotent (same
    # archive_id + digests replays to idempotentReplay), so a classified
    # transient failure is retried in place instead of dropping the archive
    # after a single 2s acquisition miss.
    for attempt in range(_COMMIT_MAX_ATTEMPTS):
        try:
            return client.command(
                'raw_archive.put', payload, command_id,
                priority='event', deadline=60)
        except StorageError as exc:
            # The client already replayed a capacity refusal with availability
            # backoff; replaying its whole loop again only re-hammers it.
            retryable = (exc.retryable and exc.code in _COMMIT_RETRYABLE_CODES
                         and not _is_load_shed(exc))
            if not retryable or attempt + 1 >= _COMMIT_MAX_ATTEMPTS:
                raise
            delay = min(max((exc.retry_after_ms or 0) / 1000.0, 0.25), 2.0)
            time.sleep(delay)
    raise StorageError(  # unreachable: the loop either returns or raises
        'database_internal', 'Raw archive retry loop exited unexpectedly')

class RawArchiveCapture:
    """One provider transport attempt with bounded temporary response state."""

    def __init__(
        self,
        context: Mapping[str, Any],
        wire_request: Mapping[str, Any],
        *,
        transport_attempt: int,
        trace_id: str,
    ) -> None:
        self.context = dict(context)
        self.transport_attempt = max(0, int(transport_attempt))
        self.trace_id = str(trace_id or "")
        self.archive_id = "raw-" + uuid.uuid4().hex
        self.request_bytes = _json_bytes(wire_request)
        self._response_file = tempfile.SpooledTemporaryFile(
            max_size=1024 * 1024, mode="w+b"
        )
        self._response_total_bytes = 0
        self._response_retained_bytes = 0
        self._closed = False
        self._response_complete = False
        self._status_code: int | None = None

    @classmethod
    def create(
        cls,
        context: Any,
        wire_request: Mapping[str, Any],
        *,
        transport_attempt: int,
        trace_id: str,
    ) -> "RawArchiveCapture | None":
        if not isinstance(context, Mapping):
            return None
        required = (
            "userId", "conversationId", "turnId", "attemptId", "taskId",
            "roundNum",
        )
        if any(not context.get(key) for key in required):
            return None
        try:
            return cls(
                context,
                wire_request,
                transport_attempt=transport_attempt,
                trace_id=trace_id,
            )
        except Exception as exc:
            logger.debug("Raw archive capture initialization failed: %s", exc)
            return None

    def append_response(self, chunk: bytes) -> None:
        if self._closed or not isinstance(chunk, (bytes, bytearray, memoryview)):
            return
        raw = bytes(chunk)
        self._response_total_bytes += len(raw)
        remaining = RAW_ARCHIVE_CAPTURE_LIMIT_BYTES - self._response_retained_bytes
        if remaining > 0:
            retained = raw[:remaining]
            self._response_file.write(retained)
            self._response_retained_bytes += len(retained)

    def discard(self) -> None:
        """Release a prepared capture whose request was never sent."""
        if self._closed:
            return
        self._closed = True
        self._response_file.close()

    def commit(
        self,
        *,
        response_complete: bool,
        status_code: int | None = None,
    ) -> bool:
        """Hand the finished attempt to the background writer without blocking.

        Returns whether the capture was queued. Request Inspector evidence must
        never delay or replace a provider result, so a refusal is a drop.
        """
        if self._closed:
            return False
        self._closed = True
        self._response_complete = bool(response_complete)
        self._status_code = status_code
        return _writer.submit(self)

    def _resident_bytes(self) -> int:
        return len(self.request_bytes) + min(
            self._response_retained_bytes, _RESPONSE_SPOOL_MEMORY_BYTES)

    def _release(self) -> None:
        self._response_file.close()

    def _persist(self) -> None:
        response_complete = self._response_complete
        status_code = self._status_code
        try:
            if not _shed_pause.admit():
                return
            self._response_file.seek(0)
            response_bytes = self._response_file.read()
            capture_truncated = (
                self._response_total_bytes > self._response_retained_bytes
            )
            packed = _rust_call('raw_archive.pack', {
                'request_b64': base64.b64encode(self.request_bytes).decode('ascii'),
                'response_b64': base64.b64encode(response_bytes).decode('ascii'),
                'stored_limit_bytes': int(RAW_ARCHIVE_STORED_LIMIT_BYTES),
                'response_complete': bool(response_complete),
                'capture_truncated': bool(capture_truncated),
            }, sanitize=True, strict=False)
            integrity = packed['integrity']
            truncation_reason = packed['truncation_reason']
            request_sha256 = packed['request_sha256']
            response_sha256 = packed['response_sha256']
            combined_sha256 = packed['combined_sha256']
            request_blob_b64 = packed['request_blob_b64']
            response_blob_b64 = packed['response_blob_b64']
            budget_bytes = _configured_bytes(
                "TOFU_RAW_ARCHIVE_BUDGET_MIB",
                _RAW_ARCHIVE_FALLBACK_BUDGET_MIB,
                _RAW_ARCHIVE_MAX_BUDGET_MIB,
            )
            min_free_bytes = _configured_min_free_bytes()
            available_free_bytes = 0
            try:
                from lib.runtime.runtime_paths import data_root

                available_free_bytes = min(
                    int(shutil.disk_usage(data_root()).free),
                    RAW_ARCHIVE_FREE_SPACE_WIRE_MAX_BYTES,
                )
            except Exception as exc:
                logger.debug("Raw archive free-space probe failed: %s", exc)

            from lib.storage import get_storage_client

            _commit_with_retry(
                get_storage_client(write=True),
                {
                    "archive_id": self.archive_id,
                    "user_id": int(self.context["userId"]),
                    "conversation_id": str(self.context["conversationId"]),
                    "turn_id": str(self.context["turnId"]),
                    "attempt_id": str(self.context["attemptId"]),
                    "task_id": str(self.context["taskId"]),
                    "round_num": int(self.context["roundNum"]),
                    "transport_attempt": self.transport_attempt,
                    "request_blob_b64": request_blob_b64,
                    "response_blob_b64": response_blob_b64,
                    "request_bytes": len(self.request_bytes),
                    "response_bytes": self._response_total_bytes,
                    "request_sha256": request_sha256,
                    "response_sha256": response_sha256,
                    "integrity": integrity,
                    "truncation_reason": truncation_reason,
                    "summary": {
                        "text": "Provider request/response",
                        "model": str(self.context.get("model") or ""),
                        "traceId": self.trace_id,
                        "statusCode": status_code,
                        "combinedSha256": combined_sha256,
                    },
                    "budget_bytes": budget_bytes,
                    "min_free_bytes": min_free_bytes,
                    "available_free_bytes": available_free_bytes,
                },
                "raw-archive:" + self.archive_id,
            )
            _shed_pause.record_success()
        except Exception as exc:
            if _is_load_shed(exc):
                _shed_pause.record_refusal(exc)
            else:
                logger.warning("Raw archive commit failed: %s", exc)
        finally:
            self._response_file.close()


__all__ = [
    "RAW_ARCHIVE_CAPTURE_LIMIT_BYTES",
    "RAW_ARCHIVE_STORED_LIMIT_BYTES",
    "RawArchiveCapture",
]
