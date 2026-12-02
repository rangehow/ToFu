"""Optional request-local phase evidence; no transport or execution policy (Rust-backed)."""
from __future__ import annotations

from contextlib import contextmanager
from contextvars import ContextVar
from functools import wraps
import json
import math
import threading
import time
import uuid

from lib.llm._rust_bridge import (
    call as _rust_call,
    daemon_generation as _daemon_generation,
    queue_drop as _queue_drop,
)
from lib.log import get_logger

logger = get_logger(__name__)
MAX_PHASE_SAMPLES = 48
MAX_PHASE_NAMES = 48
MAX_PHASE_EVENTS = 96
_FIELDS = frozenset({
    'kind', 'job_id', 'conversation_id', 'turn_id', 'task_id', 'model',
    'provider_id', 'protocol', 'trace_id', 'route_id', 'transport', 'status_code',
    'error_type', 'error_code', 'measurement', 'response_headers_ms',
    'response_body_ms', 'first_content_ms', 'after_first_content_ms',
    'headers_observed', 'body_complete', 'reasoning_chars', 'output_chars',
    'output_tokens', 'reasoning_tokens', 'queue_cancelled', 'header_observations',
    'first_response_headers_ms', 'response_parse_ms', 'translation_outcome',
})
_current: ContextVar[DiagnosticTiming | None] = ContextVar('diagnostic_timing', default=None)
_parent: ContextVar[int | None] = ContextVar('diagnostic_timing_parent', default=None)


def _wire_fields(values):
    out = {}
    for key, value in (values or {}).items():
        if value is None:
            continue
        if isinstance(value, (bool, str)):
            out[key] = value
        elif type(value) is int and -(2**63) <= value < 2**63:
            out[key] = value
        elif isinstance(value, float) and math.isfinite(value):
            out[key] = value
    return out


def _fields(values):
    return _rust_call("diag_timing_fields", {"values": _wire_fields(values)})


class TimingPhase:
    def __init__(self, owner, ordinal, name, parent, started, fields):
        self.owner, self.ordinal, self.name, self.parent = owner, ordinal, name, parent
        self.started = started
        self.fields = fields
        self.closed = False
        self._parent_token = None

    def activate(self):
        """Enter a caller-owned lexical phase that must finish on this context."""
        if self._parent_token is None:
            self._parent_token = _parent.set(self.ordinal)
        return self

    def annotate(self, **fields):
        with self.owner._lock:
            clean = _rust_call("diag_timing_annotate", {
                "handle": self.owner._handle,
                "ordinal": self.ordinal,
                "fields": _wire_fields(fields),
            })
            self.fields.update(clean)

    def observe(self, **fields):
        with self.owner._lock:
            res = _rust_call("diag_timing_observe", {
                "handle": self.owner._handle,
                "ordinal": self.ordinal,
                "phase_name": self.name,
                "fields": _wire_fields(fields),
            })
            self.fields.update(res["fields"])
            self.owner._dispatch_emit(res.get("emit_event"))

    def finish(self, error=None):
        if error is not None:
            try:
                code = getattr(error, 'code', None)
            except Exception as diagnostic_error:
                logger.debug('finish failure handled: %s', type(diagnostic_error).__name__)
                code = None
            self.annotate(error_type=type(error).__name__, error_code=code)
        try:
            self.owner._finish_phase(self, 'error' if error is not None else 'ok')
        finally:
            if self._parent_token is not None:
                token, self._parent_token = self._parent_token, None
                _parent.reset(token)


class DiagnosticTiming:
    def __init__(self, *, kind, identity=None, clock=None, emit=None):
        self.clock = clock or time.monotonic
        self.started = self.clock()
        self.timing_id = uuid.uuid4().hex
        self._emit_port = emit
        self._lock = threading.RLock()
        self._active_phases: dict[int, TimingPhase] = {}
        res = _rust_call("diag_timing_new", {
            "timing_id": self.timing_id,
            "kind": kind if isinstance(kind, str) else '',
            "identity": _wire_fields(identity),
            "started": float(self.started),
        })
        self._handle = res["handle"]
        self._gen = _daemon_generation()
        self.identity = res["identity"]

    def __del__(self):
        handle = getattr(self, '_handle', None)
        if handle is not None:
            _queue_drop("diag_timing_drop", handle, getattr(self, '_gen', 0))

    def _dispatch_emit(self, record):
        if record is None:
            return
        try:
            if self._emit_port is not None:
                self._emit_port(record)
            else:
                logger.info('[Translation:timing] %s',
                            json.dumps(record, separators=(',', ':'), ensure_ascii=True))
        except Exception:
            pass

    def start(self, name, **fields):
        with self._lock:
            started = self.clock()
            res = _rust_call("diag_timing_start", {
                "handle": self._handle,
                "name": name if isinstance(name, str) else None,
                "parent": _parent.get(),
                "started": float(started),
                "fields": _wire_fields(fields),
            })
            phase = TimingPhase(
                self, res["ordinal"], res["name"], _parent.get(), started, res["fields"],
            )
            if res["added_active"]:
                self._active_phases[phase.ordinal] = phase
            self._dispatch_emit(res.get("emit_event"))
            return phase

    def _finish_phase(self, phase, outcome):
        with self._lock:
            if phase.closed:
                return
            phase.closed = True
            self._active_phases.pop(phase.ordinal, None)
            res = _rust_call("diag_timing_finish", {
                "handle": self._handle,
                "ordinal": phase.ordinal,
                "outcome": outcome,
                "now": float(self.clock()),
            })
            if not res["already_closed"]:
                self._dispatch_emit(res.get("emit_event"))

    def count(self, name, delta=1):
        with self._lock:
            _rust_call("diag_timing_count", {
                "handle": self._handle, "name": name, "delta": int(delta),
            })

    def finish_open_children(self, parent_id, error):
        with self._lock:
            child_ids = _rust_call("diag_timing_open_children", {
                "handle": self._handle, "parent_id": parent_id,
            })
            children = [self._active_phases[cid] for cid in child_ids
                        if cid in self._active_phases]
        for phase in children:
            phase.finish(error)

    def snapshot(self):
        with self._lock:
            return _rust_call("diag_timing_snapshot", {
                "handle": self._handle, "now": float(self.clock()),
            })

    def complete(self, outcome='completed'):
        with self._lock:
            res = _rust_call("diag_timing_complete", {
                "handle": self._handle, "outcome": outcome, "now": float(self.clock()),
            })
            if not res["already_closed"]:
                self._dispatch_emit(res.get("emit_event"))


def current_timing():
    return _current.get()


def current_parent():
    return _parent.get()


@contextmanager
def bind_timing(timing, parent=None):
    token, parent_token = _current.set(timing), _parent.set(parent)
    try:
        yield timing
    finally:
        _parent.reset(parent_token)
        _current.reset(token)


@contextmanager
def timing_stage(name, **fields):
    timing = _current.get()
    if timing is None:
        yield None
        return
    phase = timing.start(name, **fields)
    token = _parent.set(phase.ordinal)
    try:
        yield phase
    except BaseException as error:
        phase.finish(error)
        raise
    else:
        phase.finish()
    finally:
        _parent.reset(token)


def timed_stage(name):
    def decorate(function):
        @wraps(function)
        def observed(*args, **kwargs):
            if _current.get() is None:
                return function(*args, **kwargs)
            with timing_stage(name):
                return function(*args, **kwargs)
        return observed
    return decorate


def timed_call(name, function, *args, **kwargs):
    if _current.get() is None:
        return function(*args, **kwargs)
    with timing_stage(name):
        return function(*args, **kwargs)


def timed_call_with_fields(name, fields, function, *args, **kwargs):
    if _current.get() is None:
        return function(*args, **kwargs)
    with timing_stage(name, **fields):
        return function(*args, **kwargs)
