"""Bounded byte-to-event framing for provider Server-Sent Events (Rust-backed)."""

from __future__ import annotations

import base64
from collections.abc import Iterator
from dataclasses import dataclass

from lib.llm._rust_bridge import (
    RustRpcError,
    call as _rust_call,
    daemon_generation as _daemon_generation,
    queue_drop as _queue_drop,
)

MAX_SSE_EVENT_BYTES = 1 << 20
_DECODE_SLICE_BYTES = 64 << 10
_MAX_PENDING_DIAGNOSTICS = 4
_MAX_DIAGNOSTIC_CHARS = 240


@dataclass(frozen=True, slots=True)
class SSEEvent:
    """One fully framed SSE event."""

    data: str
    event: str = ''
    event_id: str = ''
    retry_ms: int | None = None


@dataclass(frozen=True, slots=True)
class SSEFramingIssues:
    """Bounded issues accumulated since the previous drain."""

    count: int = 0
    diagnostics: tuple[str, ...] = ()


class SSEFramer:
    """Incrementally frame a raw SSE byte stream via pure-Rust `tofu-llm`."""

    def __init__(self, *, max_event_bytes: int = MAX_SSE_EVENT_BYTES):
        if max_event_bytes < 1:
            raise ValueError('max_event_bytes must be positive')
        self._max_event_bytes = int(max_event_bytes)
        res = _rust_call("sse_framer_new", {"max_event_bytes": self._max_event_bytes})
        self._handle: int = int(res["handle"])
        self._gen: int = _daemon_generation()
        self._closed = False

    def __del__(self) -> None:
        handle = getattr(self, "_handle", 0)
        if handle:
            _queue_drop("sse_framer_drop", handle, getattr(self, "_gen", 0))
            self._handle = 0

    def drain_issues(self) -> SSEFramingIssues:
        res = _rust_call("sse_framer_drain_issues", {"handle": self._handle})
        return SSEFramingIssues(
            count=int(res.get("count", 0)),
            diagnostics=tuple(res.get("diagnostics", ())),
        )

    def iter_events(
            self, chunk: bytes | bytearray | memoryview) -> Iterator[SSEEvent]:
        """Frame lazily, never recording issues beyond the last yielded event."""
        if self._closed:
            raise RuntimeError('SSEFramer is already finalized')
        if not isinstance(chunk, (bytes, bytearray, memoryview)):
            raise TypeError('SSEFramer.feed requires bytes-like input')
        data = memoryview(chunk)
        if data.c_contiguous:
            data = data.cast('B')
        slice_items = max(1, _DECODE_SLICE_BYTES // data.itemsize)
        for start in range(0, len(data), slice_items):
            block = bytes(data[start:start + slice_items])
            b64 = base64.b64encode(block).decode("ascii")
            try:
                _rust_call("sse_framer_push_chunk", {"handle": self._handle, "chunk_b64": b64})
            except RustRpcError as exc:
                raise RuntimeError(str(exc)) from None
            while True:
                ev = _rust_call("sse_framer_next_event", {"handle": self._handle})
                if ev is None:
                    break
                yield SSEEvent(
                    data=ev["data"],
                    event=ev["event"],
                    event_id=ev["event_id"],
                    retry_ms=ev.get("retry_ms"),
                )

    def feed(self, chunk: bytes | bytearray | memoryview) -> list[SSEEvent]:
        """Consume the whole chunk (callers without a protocol stop boundary)."""
        if self._closed:
            raise RuntimeError('SSEFramer is already finalized')
        if not isinstance(chunk, (bytes, bytearray, memoryview)):
            raise TypeError('SSEFramer.feed requires bytes-like input')
        if isinstance(chunk, (bytes, bytearray)) and len(chunk) <= _DECODE_SLICE_BYTES:
            b64 = base64.b64encode(chunk).decode("ascii")
            try:
                evs = _rust_call("sse_framer_feed", {"handle": self._handle, "chunk_b64": b64})
            except RustRpcError as exc:
                raise RuntimeError(str(exc)) from None
            return [
                SSEEvent(
                    data=ev["data"],
                    event=ev["event"],
                    event_id=ev["event_id"],
                    retry_ms=ev.get("retry_ms"),
                )
                for ev in evs
            ]
        return list(self.iter_events(chunk))

    def close(self) -> None:
        """Release buffered bytes after intentional stop, retaining prior issues."""
        self._closed = True
        _rust_call("sse_framer_close", {"handle": self._handle})

    def finalize(self) -> list[SSEEvent]:
        """Close the decoder; reject unfinished data, discard control-only EOF."""
        if self._closed:
            return []
        self._closed = True
        evs = _rust_call("sse_framer_finalize", {"handle": self._handle})
        return [
            SSEEvent(
                data=ev["data"],
                event=ev["event"],
                event_id=ev["event_id"],
                retry_ms=ev.get("retry_ms"),
            )
            for ev in evs
        ]


__all__ = [
    'MAX_SSE_EVENT_BYTES',
    'SSEEvent',
    'SSEFramer',
    'SSEFramingIssues',
]
