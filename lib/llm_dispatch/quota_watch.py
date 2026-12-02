"""Production quota watch: per-AppId minute limit episode detector (Rust-backed)."""

from __future__ import annotations

from contextlib import contextmanager
from contextvars import ContextVar
from dataclasses import dataclass
import os
import threading
import time
import uuid

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger(__name__)

WINDOW_S = 60.0
CLOSE_RECOVERED = 'recovered'
CLOSE_LAPSED = 'lapsed'

_PRODUCTION_OWNER: ContextVar[int | None] = ContextVar('quota_watch_production_owner', default=None)
_AVOIDING_OWNER: ContextVar[int | None] = ContextVar('quota_watch_avoiding_owner', default=None)


def minute_limit(message: str) -> str | None:
    return _bridge.call('quota_watch_minute_limit', {'message': str(message or '')})


@contextmanager
def production_dispatch(owner_user_id: int | None):
    if not isinstance(owner_user_id, int) or isinstance(owner_user_id, bool):
        yield
        return
    token = _PRODUCTION_OWNER.set(owner_user_id)
    try:
        yield
    finally:
        _PRODUCTION_OWNER.reset(token)


def production_owner() -> int | None:
    return _PRODUCTION_OWNER.get()


@contextmanager
def avoid_throttled_appids(owner_user_id: int | None):
    if not isinstance(owner_user_id, int) or isinstance(owner_user_id, bool):
        yield
        return
    token = _AVOIDING_OWNER.set(owner_user_id)
    try:
        yield
    finally:
        _AVOIDING_OWNER.reset(token)


def throttled_appids() -> frozenset | None:
    owner = _AVOIDING_OWNER.get()
    if owner is None:
        return None
    appids = set(_WATCH.open_appids())
    try:
        from lib.router.watchdog.quota import open_quota_appids
        appids |= open_quota_appids(owner)
    except Exception:
        logger.warning('[QuotaWatch] open quota alerts unreadable owner=%s', owner, exc_info=True)
    return frozenset(appids)


@dataclass(frozen=True)
class _LaneRef:
    identity: tuple
    provider_id: str
    credential: str
    key_tail: str
    model: str


class QuotaWatch:
    """Per-process episodes of every quota lane in use (Rust state machine)."""

    def __init__(self, *, clock=time.time, deliver=None, reporter=None, schedule=None):
        self._clock = clock
        self._deliver = deliver
        self._schedule = schedule
        self._lock = threading.Lock()
        self._reporter = reporter
        self._reporter_pid = None
        self._handle: int | None = None
        self._gen: int = 0
        # (lane, owner, openedAtMs) -> shared delivery record between open & close
        self._deliveries: dict[tuple[str, int, int], dict] = {}

    def _ensure_handle_locked(self) -> int:
        gen = _bridge.daemon_generation()
        if self._handle is None or self._gen != gen:
            res = _bridge.call('quota_watch_create', {
                'has_scheduler': self._schedule is not None,
            })
            self._handle = int(res['handle'])
            self._gen = _bridge.daemon_generation()
            self._deliveries.clear()
        return self._handle

    def __del__(self) -> None:
        handle = getattr(self, '_handle', None)
        if handle is not None and _bridge is not None:
            _bridge.queue_drop('quota_watch_drop', handle, getattr(self, '_gen', 0))

    @property
    def reporter(self) -> str:
        if self._reporter is None or (self._reporter_pid is not None and self._reporter_pid != os.getpid()):
            from lib.storage.worker_process import worker_process_id
            self._reporter = worker_process_id(uuid.uuid4().hex, legacy_prefix='quota-watch')
            self._reporter_pid = os.getpid()
        return self._reporter

    def _finalize_locked(self, out: dict) -> list[dict]:
        for delay_s, at in out.get('arm_timers') or ():
            if self._schedule is not None:
                self._schedule(float(delay_s), lambda _at=float(at): self._on_timer(_at))
        transitions: list[dict] = []
        for raw in out.get('transitions') or ():
            t = dict(raw)
            key = (str(t['lane']), int(t['owner']), int(t['openedAtMs']))
            if t['kind'] == 'open':
                t['delivery'] = self._deliveries.setdefault(key, {'signalId': None})
            else:
                t['delivery'] = self._deliveries.pop(key, {'signalId': None})
            transitions.append(t)
        return transitions

    def _publish(self, transitions: list[dict]) -> None:
        deliver = self._deliver or _deliver_to_watchdog
        for transition in transitions:
            logger.info('[QuotaWatch] %s production quota episode on …%s %s (%s) owner=%s%s',
                        'opened' if transition['kind'] == 'open' else 'closed', transition['keyTail'],
                        transition['model'], transition['providerId'], transition['owner'],
                        f" ({transition['cause']})" if transition['kind'] == 'close' else '')
            deliver(transition)

    def open_appids(self) -> set:
        with self._lock:
            out = _bridge.call('quota_watch_open_appids', {
                'handle': self._ensure_handle_locked(),
                'now': float(self._clock()),
                'reporter': self.reporter,
            })
            transitions = self._finalize_locked(out)
            appids = {(str(p), str(c)) for p, c in (out.get('appids') or ())}
        self._publish(transitions)
        return appids

    def settle(self) -> None:
        with self._lock:
            out = _bridge.call('quota_watch_settle', {
                'handle': self._ensure_handle_locked(),
                'now': float(self._clock()),
                'reporter': self.reporter,
            })
            transitions = self._finalize_locked(out)
        self._publish(transitions)

    def _on_timer(self, at: float) -> None:
        try:
            with self._lock:
                out = _bridge.call('quota_watch_on_timer', {
                    'handle': self._ensure_handle_locked(),
                    'at': float(at),
                    'now': float(self._clock()),
                    'reporter': self.reporter,
                })
                transitions = self._finalize_locked(out)
            self._publish(transitions)
        except Exception:
            logger.warning('[QuotaWatch] horizon check failed', exc_info=True)

    def observe(self, ref: _LaneRef, *, owner: int | None, limit: str | None, queue_wait_ms: float,
                ttft_ms: float | None, retry_after_s: float | None = None) -> None:
        with self._lock:
            out = _bridge.call('quota_watch_observe', {
                'handle': self._ensure_handle_locked(),
                'lane_ref': {
                    'provider_id': str(ref.provider_id),
                    'credential': str(ref.credential),
                    'key_tail': str(ref.key_tail),
                    'model': str(ref.model),
                },
                'now': float(self._clock()),
                'owner': owner,
                'limit': limit,
                'queue_wait_ms': max(0.0, float(queue_wait_ms or 0.0)),
                'ttft_ms': float(ttft_ms) if ttft_ms is not None else None,
                'retry_after_s': float(retry_after_s) if retry_after_s is not None else None,
                'reporter': self.reporter,
                'window_s': float(WINDOW_S),
            })
            transitions = self._finalize_locked(out)
        self._publish(transitions)

    def snapshot(self) -> list[dict]:
        with self._lock:
            out = _bridge.call('quota_watch_snapshot', {
                'handle': self._ensure_handle_locked(),
                'now': float(self._clock()),
                'reporter': self.reporter,
                'window_s': float(WINDOW_S),
            })
            transitions = self._finalize_locked(out)
            rows = list(out.get('rows') or ())
        self._publish(transitions)
        return rows


def _lane_ref(slot, message: str = '') -> _LaneRef:
    tail = (getattr(slot, 'api_key', '') or '')[-4:]
    if not tail and message:
        tail = str(_bridge.call('quota_watch_extract_tail', {'message': str(message)}))
    identity = slot.quota_lane()
    return _LaneRef(identity=identity, provider_id=identity[0], credential=identity[1],
                    key_tail=tail, model=slot.model)


def observe_rejection(slot, error, *, queue_wait_ms: float) -> None:
    try:
        message = str(error)
        limit = minute_limit(message)
        if limit is None:
            return
        retry_after_s = getattr(error, 'retry_after_s', None)
        _WATCH.observe(_lane_ref(slot, message), owner=production_owner(), limit=limit,
                       queue_wait_ms=queue_wait_ms, ttft_ms=None,
                       retry_after_s=float(retry_after_s) if isinstance(retry_after_s, (int, float)) else None)
    except Exception:
        logger.debug('[QuotaWatch] rejection not observed', exc_info=True)


def observe_settlement(slot, *, ttft_ms: float | None, queue_wait_ms: float) -> None:
    try:
        _WATCH.observe(_lane_ref(slot), owner=production_owner(), limit=None,
                       queue_wait_ms=queue_wait_ms, ttft_ms=ttft_ms)
    except Exception:
        logger.debug('[QuotaWatch] settlement not observed', exc_info=True)


_DELIVERIES: dict[tuple[str, int], threading.Thread] = {}
_DELIVERIES_LOCK = threading.Lock()


def _deliver_to_watchdog(transition: dict) -> None:
    key = (transition['lane'], transition['owner'])
    with _DELIVERIES_LOCK:
        thread = threading.Thread(target=_deliver, args=(_DELIVERIES.get(key), transition), daemon=True,
                                  name=f'quota-watch-{transition["kind"]}')
        _DELIVERIES[key] = thread
        thread.start()


def _deliver(previous: threading.Thread | None, transition: dict) -> None:
    if previous is not None:
        previous.join()
    try:
        from lib.router.watchdog import quota
        record = transition['delivery']
        if transition['kind'] == 'open':
            signal = quota.report_quota_episode(
                transition['owner'], provider_id=transition['providerId'], lane=transition['lane'],
                credential=transition['credential'], key_tail=transition['keyTail'], model=transition['model'],
                opened_at_ms=transition['openedAtMs'], detail=transition['detail'],
                reporter=transition['reporter'])
            record['signalId'] = (signal or {}).get('signalId')
        elif record.get('signalId'):
            quota.resolve_quota_episode(transition['owner'], lane=transition['lane'],
                                        reporter=transition['reporter'], resolution=transition['resolution'])
    except Exception:
        logger.warning('[QuotaWatch] %s delivery failed owner=%s', transition.get('kind'),
                       transition.get('owner'), exc_info=True)


def _timer(delay_s: float, callback) -> None:
    timer = threading.Timer(delay_s, callback)
    timer.daemon = True
    timer.name = 'quota-watch-horizon'
    timer.start()


_WATCH = QuotaWatch(schedule=_timer)

__all__ = [
    'CLOSE_LAPSED', 'CLOSE_RECOVERED', 'QuotaWatch', 'WINDOW_S',
    'avoid_throttled_appids', 'minute_limit', 'observe_rejection',
    'observe_settlement', 'production_dispatch', 'production_owner',
    'throttled_appids',
]
