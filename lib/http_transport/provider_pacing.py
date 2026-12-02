"""Provider-signalled pacing of one upstream request quota (docs/NETWORK.md).

Header signal parsing and FIFO per-lane pacing state live in pure Rust
(`tofu_server_platform::http_transport::provider_pacing`); this module owns the
Python clock/ContextVar/AbortSignal seams and fail-closed bridge adapter.
"""
from __future__ import annotations

from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
import itertools
import math
import threading
import time

from lib.agent_core.abort_signal import AbortSignal
from lib.runtime._rust_bridge import call as _rust_call

__all__ = ['PacingTicket', 'ProviderPacer', 'RateSignals',
           'current_paced_send', 'note_wire_send', 'paced_send',
           'reset_shared_pacer', 'response_rate_signals', 'shared_pacer']

_RATE_HEADER_NAMES = (
    'Retry-After', 'x-ratelimit-limit-requests', 'x-ratelimit-remaining-requests',
    'x-ratelimit-reset-requests', 'anthropic-ratelimit-requests-limit',
    'anthropic-ratelimit-requests-remaining', 'anthropic-ratelimit-requests-reset',
    'RateLimit-Limit', 'RateLimit-Remaining', 'RateLimit-Reset', 'RateLimit-Policy',
)
_RATE_HEADERS_LOWER = frozenset(name.lower() for name in _RATE_HEADER_NAMES)


@dataclass(frozen=True)
class RateSignals:
    """What one provider response states about its request limit."""

    retry_after_s: float | None = None
    limit: int | None = None
    remaining: int | None = None
    reset_s: float | None = None
    window_s: float | None = None


def response_rate_signals(headers, *, now_epoch: float | None = None):
    """Parse a response's request-limit headers via Rust; None when none stated."""
    if headers is None:
        return None
    if hasattr(headers, 'items'):
        pairs = [[str(k), str(v)] for k, v in headers.items()
                 if v is not None and str(k).lower() in _RATE_HEADERS_LOWER]
    else:
        pairs = [[n, str(v)] for n in _RATE_HEADER_NAMES if (v := headers.get(n)) is not None]
    if not pairs:
        return None
    parsed = _rust_call('http_transport.parse_rate_signals', {
        'headers': pairs,
        'now_epoch': time.time() if now_epoch is None else float(now_epoch),
    })
    return None if parsed is None else RateSignals(**parsed)


class _LaneHandle:
    __slots__ = ('lane', 'lane_id', 'changed', 'hold_until', 'synced_at',
                 'earliest_due_at', 'waiter_due', 'admission_ready_at', 'admission_valid_until')

    def __init__(self, lane, lane_id: int):
        self.lane, self.lane_id, self.changed = lane, lane_id, AbortSignal()
        self.hold_until = self.synced_at = self.admission_ready_at = 0.0
        self.earliest_due_at: float | None = None
        self.admission_valid_until: float | None = None
        self.waiter_due: dict[int, float] = {}


class PacingTicket:
    """One request's place in its lane, from joining until its outcome."""

    __slots__ = ('_pacer', '_id', 'lane', 'order', 'state', 'granted_at', 'sent_at', 'probe')

    def __init__(self, pacer, lane, *, order: int, ticket_id: int):
        self._pacer, self._id, self.lane, self.order = pacer, ticket_id, lane, order
        self.state, self.granted_at, self.sent_at, self.probe = 'waiting', None, None, False

    def poll(self): return self._pacer._poll(self)
    def cancel(self) -> None: self._pacer._cancel(self)
    def wait_cause(self) -> str: return self._pacer._wait_cause(self)
    def provider_hold_remaining(self) -> float: return self._pacer._provider_hold_remaining(self)
    def rejected(self, signals: RateSignals | None = None, *, request_limit: bool = False) -> None:
        self._pacer._rejected(self, signals, request_limit)
    def accepted(self) -> None: self._pacer._accepted(self)


_paced_send: ContextVar[PacingTicket | None] = ContextVar('tofu_paced_send', default=None)


@contextmanager
def paced_send(ticket: PacingTicket | None):
    """Bind the requests this block sends to ``ticket`` (None binds nothing)."""
    token = _paced_send.set(ticket)
    try:
        yield ticket
    finally:
        _paced_send.reset(token)


def current_paced_send() -> PacingTicket | None:
    return _paced_send.get()


def note_wire_send() -> None:
    ticket = _paced_send.get()
    if ticket is not None:
        ticket._pacer._wire_send(ticket)


class ProviderPacer:
    """First-in, first-out send admission per provider quota lane."""

    def __init__(self, *, clock=time.monotonic):
        self._clock = clock
        self._lock = threading.Lock()
        self._lanes: dict = {}
        self._lane_by_id: dict[int, _LaneHandle] = {}
        self._lane_ids = itertools.count(1)
        self._orders = itertools.count()
        self._tickets: dict[int, PacingTicket] = {}
        self._pending_wire_sends: list[list] = []
        self._handle: int | None = None

    def _call_locked(self, op: str, payload: dict) -> dict:
        if self._pending_wire_sends:
            payload['wire_sends'] = self._pending_wire_sends
            self._pending_wire_sends = []
        return _rust_call(op, payload)

    def _signal_changed_locked(self, state: _LaneHandle) -> None:
        changed, state.changed = state.changed, AbortSignal()
        changed.set()

    def _apply_sync_locked(self, state: _LaneHandle, result: dict) -> None:
        for item in result.get('granted') or ():
            ticket = self._tickets.pop(item['ticket_id'], None)
            if ticket is not None:
                ticket.state = 'granted'
                ticket.granted_at = item['granted_at']
                ticket.sent_at = item['sent_at']
                ticket.probe = bool(item['probe'])
        sync = result.get('sync')
        if sync is not None:
            state.hold_until = float(sync['hold_until'])
            state.synced_at = float(sync['synced_at'])
            state.earliest_due_at = sync['earliest_due_at']
            state.waiter_due = {int(tid): float(due) for tid, due in sync['waiter_due']}
            state.admission_ready_at = float(sync['admission_ready_at'])
            state.admission_valid_until = sync['admission_valid_until']
        if result.get('changed'):
            self._signal_changed_locked(state)

    def _pump_locked(self, state: _LaneHandle, now: float) -> None:
        if self._handle is None:
            return
        res = self._call_locked('http_transport.pacer_pump', {
            'handle': self._handle, 'lane_id': state.lane_id, 'now': float(now),
        })
        self._apply_sync_locked(state, res)

    def join(self, lane, *, window_s: float, order: int | None = None) -> PacingTicket:
        if not (math.isfinite(window_s) and window_s > 0):
            raise ValueError(f'invalid provider window: {window_s!r}')
        assigned_order = next(self._orders) if order is None else order
        with self._lock:
            payload: dict = {
                'handle': self._handle, 'window_s': float(window_s),
                'order': assigned_order, 'now': float(self._clock()),
            }
            state = self._lanes.get(lane)
            if state is None:
                from lib.network_routes import HEALTH_CACHE_ORIGINS, HEALTH_CACHE_TTL_S
                lane_id = next(self._lane_ids)
                state = self._lanes[lane] = self._lane_by_id[lane_id] = _LaneHandle(lane, lane_id)
                payload.update(max_idle_lanes=HEALTH_CACHE_ORIGINS, idle_ttl_s=HEALTH_CACHE_TTL_S)
            payload['lane_id'] = state.lane_id
            res = self._call_locked('http_transport.pacer_join', payload)
            self._handle = int(res['handle'])
            for evicted_id in res.get('evicted_lane_ids') or ():
                if (evicted := self._lane_by_id.pop(evicted_id, None)) is not None:
                    self._lanes.pop(evicted.lane, None)
            ticket = PacingTicket(self, lane, order=res['order'], ticket_id=res['ticket_id'])
            self._tickets[ticket._id] = ticket
            self._apply_sync_locked(state, res)
            return ticket

    def _wait_cause(self, ticket: PacingTicket) -> str:
        with self._lock:
            state = self._lanes.get(ticket.lane)
            return 'quota' if state is not None and state.hold_until > self._clock() else 'rate_limit'

    def _provider_hold_remaining(self, ticket: PacingTicket) -> float:
        with self._lock:
            state = self._lanes.get(ticket.lane)
            return 0.0 if state is None else max(0.0, state.hold_until - self._clock())

    def admission_delay(self, lane) -> float:
        with self._lock:
            state = self._lanes.get(lane)
            if state is None or self._handle is None:
                return 0.0
            now = float(self._clock())
            if not self._pending_wire_sends and state.synced_at <= now and (
                    state.admission_valid_until is None or now <= state.admission_valid_until):
                return max(0.0, state.admission_ready_at - now)
            res = self._call_locked('http_transport.pacer_admission_delay', {
                'handle': self._handle, 'lane_id': state.lane_id, 'now': now,
            })
            self._apply_sync_locked(state, res)
            return float(res['delay'])

    def snapshot(self) -> list[dict]:
        with self._lock:
            if self._handle is None:
                return []
            rows = self._call_locked('http_transport.pacer_snapshot', {
                'handle': self._handle, 'now': float(self._clock()),
            })['rows']
            return [{
                'lane': list(lane) if isinstance((lane := self._lane_by_id[row.pop('lane_id')].lane), tuple) else lane,
                **row,
            } for row in rows]

    def _poll(self, ticket: PacingTicket):
        with self._lock:
            if ticket.state == 'granted':
                return 0.0, AbortSignal()
            if ticket.state != 'waiting':
                raise RuntimeError(f'pacing ticket is {ticket.state}')
            state, now = self._lanes[ticket.lane], float(self._clock())
            if (not self._pending_wire_sends
                    and state.earliest_due_at is not None
                    and state.synced_at <= now < state.earliest_due_at
                    and ticket._id in state.waiter_due):
                return state.waiter_due[ticket._id] - now, state.changed
            res = self._call_locked('http_transport.pacer_poll', {
                'handle': self._handle, 'ticket_id': ticket._id, 'now': now,
            })
            self._apply_sync_locked(state, res)
            return (0.0, AbortSignal()) if res.get('already_granted') else (float(res['delay']), state.changed)

    def _wire_send(self, ticket: PacingTicket) -> None:
        with self._lock:
            if ticket.state != 'granted' or self._handle is None:
                return
            now = float(self._clock())
            if ticket.sent_at is not None and now <= ticket.sent_at:
                return
            ticket.sent_at = now
            self._pending_wire_sends.append([ticket._id, now])

    def _cancel(self, ticket: PacingTicket) -> None:
        with self._lock:
            state = self._lanes.get(ticket.lane)
            if ticket.state != 'waiting' or state is None or self._handle is None:
                return
            res = self._call_locked('http_transport.pacer_cancel', {
                'handle': self._handle, 'ticket_id': ticket._id, 'now': float(self._clock()),
            })
            if res.get('cancelled'):
                ticket.state = 'cancelled'
                self._tickets.pop(ticket._id, None)
            self._apply_sync_locked(state, res)

    def _rejected(self, ticket: PacingTicket, signals: RateSignals | None,
                  request_limit: bool) -> None:
        with self._lock:
            state = self._lanes.get(ticket.lane)
            if state is None or ticket.state != 'granted' or self._handle is None:
                return
            sig = None if signals is None else {
                'retry_after_s': signals.retry_after_s, 'limit': signals.limit,
                'remaining': signals.remaining, 'reset_s': signals.reset_s,
                'window_s': signals.window_s,
            }
            res = self._call_locked('http_transport.pacer_rejected', {
                'handle': self._handle, 'ticket_id': ticket._id,
                'now': float(self._clock()), 'signals': sig,
                'request_limit': bool(request_limit),
            })
            if res.get('rejected'):
                ticket.state = 'rejected'
                self._tickets.pop(ticket._id, None)
            self._apply_sync_locked(state, res)

    def _accepted(self, ticket: PacingTicket) -> None:
        with self._lock:
            state = self._lanes.get(ticket.lane)
            if state is None or ticket.state != 'granted' or self._handle is None:
                return
            if not ticket.probe:
                ticket.state = 'accepted'
                self._tickets.pop(ticket._id, None)
                return
            res = self._call_locked('http_transport.pacer_accepted', {
                'handle': self._handle, 'ticket_id': ticket._id, 'now': float(self._clock()),
            })
            if res.get('accepted'):
                ticket.state = 'accepted'
                self._tickets.pop(ticket._id, None)
            self._apply_sync_locked(state, res)


_shared = ProviderPacer()


def shared_pacer() -> ProviderPacer:
    return _shared


def reset_shared_pacer() -> None:
    global _shared
    old = _shared
    _shared = ProviderPacer()
    if old._handle is not None:
        _rust_call('http_transport.pacer_reset', {'handle': old._handle})
