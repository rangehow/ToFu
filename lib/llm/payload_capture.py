"""Explicit context-local observation of decoded provider payloads before parsing.

No files, shared logs, headers, request bodies or replay authority. Callers pass
owner identity and memory bounds, retain snapshots themselves, and close the
scope. This captures consumed event text, not original network bytes or all
HTTP attempts. Thread workers must enter their own scope explicitly.

The bounded stream/event ledger is owned by pure-Rust ``PayloadCaptureEngine``;
Python keeps the context variable, owner-identity admission and the handle
lifecycle.
"""
from contextlib import contextmanager
from contextvars import ContextVar

from lib.identity import require_user_id
from lib.llm._rust_bridge import (
    RustRpcError,
    call as _rust_call,
    daemon_generation as _daemon_generation,
    queue_drop as _queue_drop,
)

_current = ContextVar('tofu_provider_payload_capture', default=None)


class ProviderPayloadCapture:
    def __init__(self, *, owner_user_id, request_label, max_bytes, max_events):
        self.owner_user_id = require_user_id(owner_user_id, context='payload capture owner')
        # Rust repeats the bounded validation so the constructor and the
        # engine cannot disagree about an admitted capture.
        try:
            created = _rust_call("payload_capture_new", {
                "owner_user_id": self.owner_user_id,
                "request_label": request_label,
                "max_bytes": max_bytes,
                "max_events": max_events,
            })
        except RustRpcError as error:
            raise ValueError(str(error)) from None
        self.label, self.max_bytes, self.max_events = (
            request_label, max_bytes, max_events)
        self._handle = int(created["handle"])
        self._gen = _daemon_generation()

    def __del__(self) -> None:
        handle = getattr(self, '_handle', 0)
        if handle:
            _queue_drop("payload_capture_drop", handle,
                        getattr(self, '_gen', 0))
            self._handle = 0

    def new_stream(self, model, trace_id):
        return _rust_call("payload_capture_new_stream", {
            "handle": self._handle,
            "model": model if isinstance(model, str) else None,
            "trace_id": trace_id if isinstance(trace_id, str) else None,
        })

    def record(self, stream, data):
        if stream is None:
            return
        _rust_call("payload_capture_record", {
            "handle": self._handle,
            "stream": int(stream),
            "data": data,
        })

    def finish(self, stream, state, malformed):
        if stream is None:
            return
        _rust_call("payload_capture_finish", {
            "handle": self._handle,
            "stream": int(stream),
            "state": str(state),
            "malformed": bool(malformed),
        })

    def failed(self):
        _rust_call("payload_capture_failed", {"handle": self._handle})

    def close(self):
        _rust_call("payload_capture_close", {"handle": self._handle})

    def snapshot(self):
        return _rust_call("payload_capture_snapshot", {"handle": self._handle})


def current_payload_capture():
    return _current.get()


@contextmanager
def capture_provider_payloads(**kwargs):
    if _current.get() is not None:
        raise ValueError('provider payload capture scopes cannot overlap in one context')
    capture = ProviderPayloadCapture(**kwargs)
    token = _current.set(capture)
    try:
        yield capture
    finally:
        capture.close()
        _current.reset(token)
