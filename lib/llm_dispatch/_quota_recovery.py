"""Recover an already-admitted request from provider quota refusals (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
import math
import threading
import time
from uuid import uuid4

from lib.agent_core.abort_signal import AbortSignal
from lib.llm_dispatch import _rust_bridge as _bridge
from lib.llm_dispatch._credential_outage import _bound_account_id, _requesting_owner
from lib.log import get_logger

logger = get_logger('lib.llm_dispatch.api')


def _slot_identity(slot) -> dict:
    return {
        'owner_user_id': int(slot.routing_owner_user_id or 0),
        'tenant_id': str(slot.routing_tenant_id or ''),
        'key_stats_provider_id': str(slot.key_stats_provider_id() or ''),
        'key_stats_key_name': str(slot.key_stats_key_name() or ''),
        'oauth': str(slot.oauth or ''),
        'bound_account_id': str(_bound_account_id(slot) or '') if slot.oauth else '',
        'model': str(slot.model or ''),
    }


def _flight_identity(slot) -> tuple:
    owner, tenant = slot.routing_owner_user_id, slot.routing_tenant_id
    if slot.oauth:
        return (owner, tenant, 'subscription', slot.oauth, _bound_account_id(slot), 'key')
    return (owner, tenant, slot.key_stats_provider_id(), slot.key_stats_key_name(), 'key')


def _encode_stops(stops) -> list[dict]:
    return [{
        'model': str(s.model or ''),
        'receipt': s.receipt,
        'retry_at': float(s.retry_at) if s.retry_at is not None else None,
        'step': int(s.step or 0),
        'provider_named': bool(s.provider_named),
    } for s in stops]


@dataclass(frozen=True)
class QuotaWait:
    seconds: float
    provider_named: bool
    model: str
    provider: str
    action: str
    reason: str
    changed: AbortSignal
    reset_at: float | None = None
    repick_in: float | None = None
    other_openings: tuple[AbortSignal, ...] = ()

    @property
    def openings(self):
        return (self.changed, *self.other_openings)

    @property
    def sleep_seconds(self) -> float:
        return self.seconds if self.repick_in is None else min(self.seconds, self.repick_in)


@dataclass(frozen=True)
class _Probe:
    holds: tuple[int, ...]
    provider: str
    credential: str
    stops: tuple
    flight: object


class QuotaRequest:
    """An invocation's private admission scope and at most one probe lease."""

    def __init__(self, owner, recovery, task):
        self.owner, self.recovery = owner, recovery
        signal = task.get('abort_event')
        self.abort_signal = signal if isinstance(signal, AbortSignal) else None
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        self.pinned = bool(task.get('_pinned_provider_id') or get_pinned_provider())
        self.route_stamp = self._route_stamp() if self.pinned else None
        self.probe = None
        self.announced = None

    def permits(self, slot):
        return self.owner == slot.routing_owner_user_id

    def _route_stamp(self):
        from lib.model_routing.change_notifications import model_routing_secrets_stamp_identity
        return model_routing_secrets_stamp_identity(user_id=self.owner)

    def check_probe(self, slot):
        probe = self.probe
        if probe is None:
            return True
        from lib.key_stats.quota_recovery import recovery_admission
        from lib.llm.llm_errors import ModelAdmissionRefused
        allowed, latest = recovery_admission(probe.provider, probe.credential, slot.model, fresh=True)
        if not allowed or (self.pinned and self._route_stamp() != self.route_stamp):
            raise ModelAdmissionRefused('Provider quota probe lost its original route authorization')
        return (slot.is_available and latest == probe.stops
                and self.recovery.still_owns(probe, slot))

    def settle(self, *, served=False):
        probe, self.probe = self.probe, None
        if probe is not None:
            self.recovery.settle(probe, served=served)
            self.announced = None


def quota_request(dispatcher, owner_user_id, max_429_attempts, *, defer):
    from lib.key_stats import is_strict_billing_stop_admission
    from lib.tasks_pkg.task_scope import current_task

    recovery = getattr(dispatcher, 'quota_recovery', None)
    if recovery is None or max_429_attempts is not None or defer or is_strict_billing_stop_admission():
        return None
    task = current_task()
    if task is None or task.get('status') != 'running' or task.get('aborted'):
        return None
    owner = _requesting_owner(task.get('_userId'))
    if owner is None or (owner_user_id is not None and owner_user_id != owner):
        return None
    return QuotaRequest(owner, recovery, task)


class QuotaRecovery:
    """The dispatcher's recovery admission for its currently authorized slots."""

    def __init__(self):
        self._lock = threading.RLock()
        self._handle: int = int(_bridge.call('quota_recovery_create', {})['handle'])
        self._gen: int = _bridge.daemon_generation()
        self._signals: dict[int, AbortSignal] = {}
        self._has_holds: bool = False

    def __del__(self):
        handle = getattr(self, '_handle', None)
        gen = getattr(self, '_gen', None)
        if handle is not None and gen is not None:
            _bridge.queue_drop('quota_recovery_drop', handle, gen)

    def _ensure_handle(self) -> int:
        """Return a recovery handle live in the current daemon generation.

        A daemon restart loses the Rust recovery state; wake every waiter and
        start an empty store so dispatch is not poisoned by a stale handle.
        """
        if self._gen != _bridge.live_generation():
            self._handle = int(_bridge.call('quota_recovery_create', {})['handle'])
            self._gen = _bridge.daemon_generation()
            self._has_holds = False
            for sig in self._signals.values():
                sig.set()
            self._signals.clear()
        return self._handle

    def _signal(self, signal_id: int) -> AbortSignal:
        sig = self._signals.get(signal_id)
        if sig is None:
            sig = AbortSignal()
            self._signals[signal_id] = sig
        return sig

    def _publish(self, signal_ids) -> None:
        for sid in signal_ids or ():
            sig = self._signals.pop(int(sid), None)
            if sig is not None:
                sig.set()

    def blocks(self, slot) -> bool:
        if not self._has_holds:
            return False
        with self._lock:
            return bool(_bridge.call('quota_recovery_blocks', {
                'handle': self._ensure_handle(), 'slot': _slot_identity(slot),
            }))

    def still_owns(self, probe, slot) -> bool:
        with self._lock:
            return bool(_bridge.call('quota_recovery_still_owns', {
                'handle': self._ensure_handle(),
                'slot': _slot_identity(slot),
                'hold_ids': list(probe.holds),
            }))

    def reject(self, slot, *, billing, account_wide, subscription, seconds):
        from lib.network_routes import HEALTH_CACHE_TTL_S

        now = time.time()
        safe_seconds = float(seconds) if math.isfinite(seconds) else 0.0
        with self._lock:
            res = _bridge.call('quota_recovery_reject', {
                'handle': self._ensure_handle(),
                'slot': _slot_identity(slot),
                'billing': bool(billing),
                'account_wide': bool(account_wide),
                'subscription': bool(subscription),
                'seconds': safe_seconds,
                'now': float(now),
                'health_cache_ttl_s': float(HEALTH_CACHE_TTL_S),
                'receipt': uuid4().hex if billing else None,
            })
            self._has_holds = True
            self._publish(res.get('published_signal_ids'))
            return res.get('evidence') if billing else None

    def recorded(self, slot, evidence) -> None:
        with self._lock:
            res = _bridge.call('quota_recovery_recorded', {
                'handle': self._ensure_handle(),
                'slot': _slot_identity(slot),
                'receipt': str(evidence['receipt']),
            })
            self._publish(res.get('published_signal_ids'))

    def reserve(self, request, slots):
        from lib.key_stats.quota_recovery import recovery_admission

        with self._lock:
            now = time.time()
            for slot in slots:
                if not request.permits(slot):
                    continue
                provider, credential = slot.key_stats_provider_id(), slot.key_stats_key_name()
                allowed, stops = recovery_admission(provider, credential, slot.model)
                if not allowed:
                    continue
                if stops:
                    self._has_holds = True
                slot_id = _slot_identity(slot)
                chk = _bridge.call('quota_recovery_check_reserve', {
                    'handle': self._ensure_handle(),
                    'slot': slot_id,
                    'stops': _encode_stops(stops),
                    'now': float(now),
                    'cooldown_until': float(slot.cooldown_until),
                })
                self._publish(chk.get('published_signal_ids'))
                if not chk.get('eligible'):
                    continue
                flight = self._claim_flight(_flight_identity(slot), slot, provider, credential, stops)
                if flight is None:
                    continue
                com = _bridge.call('quota_recovery_commit_probe', {
                    'handle': self._ensure_handle(),
                    'slot': slot_id,
                    'hold_ids': chk['hold_ids'],
                })
                if not com.get('committed'):
                    self._close_flight(flight)
                    continue
                request.probe = _Probe(tuple(com['hold_ids']), provider, credential, stops, flight)
                try:
                    slot.record_request()
                except BaseException:
                    request.settle()
                    raise
                return slot
        return None

    def _claim_flight(self, identity, slot, provider, credential, stops):
        from lib.key_stats.quota_recovery import quota_probe_flight, recovery_admission

        flight = quota_probe_flight(identity)
        try:
            claimed = flight.__enter__()
        except OSError as error:
            logger.warning('[Dispatch] cannot acquire quota recovery flight: %s', type(error).__name__)
            return None
        keep = False
        try:
            if claimed:
                enabled, latest = recovery_admission(provider, credential, slot.model, fresh=True)
                keep = enabled and latest == stops
            return flight if keep else None
        finally:
            if not keep:
                self._close_flight(flight)

    @staticmethod
    def _close_flight(flight):
        try:
            flight.__exit__(None, None, None)
        except OSError as error:
            logger.warning('[Dispatch] quota recovery flight cleanup: %s', type(error).__name__)

    def waiting(self, request, slots):
        from lib.key_stats.quota_recovery import recovery_admission

        with self._lock:
            now = time.time()
            candidates = []
            for idx, slot in enumerate(slots):
                if not request.permits(slot):
                    continue
                provider, credential = slot.key_stats_provider_id(), slot.key_stats_key_name()
                allowed, stops = recovery_admission(provider, credential, slot.model)
                if not allowed:
                    continue
                if stops:
                    self._has_holds = True
                candidates.append({
                    'index': idx,
                    'slot': _slot_identity(slot),
                    'stops': _encode_stops(stops),
                    'model': str(slot.model),
                    'provider': str(slot.routing_provider_id or slot.provider_id),
                    'cooldown_until': float(slot.cooldown_until),
                })
            if not candidates:
                return None
            res = _bridge.call('quota_recovery_waiting', {
                'handle': self._ensure_handle(), 'candidates': candidates, 'now': float(now),
            })
            self._publish(res.get('published_signal_ids'))
            w = res.get('wait')
            if not w:
                return None
            return QuotaWait(
                float(w['seconds']), bool(w['provider_named']),
                str(w['model']), str(w['provider']),
                str(w['action']), str(w['reason']),
                self._signal(int(w['changed_signal_id'])),
                reset_at=float(w['reset_at']) if w.get('reset_at') is not None else None,
                other_openings=tuple(self._signal(int(s)) for s in (w.get('other_signal_ids') or ())),
            )

    def settle(self, probe, *, served):
        try:
            if served and probe.stops:
                from lib.key_stats.quota_recovery import finish_billing_probe
                finish_billing_probe(probe.provider, probe.credential, probe.stops)
        except Exception as error:
            logger.warning('[Dispatch] could not settle quota recovery: %s', type(error).__name__)
            served = False
        finally:
            self._close_flight(probe.flight)
            with self._lock:
                res = _bridge.call('quota_recovery_settle', {
                    'handle': self._ensure_handle(),
                    'hold_ids': list(probe.holds),
                    'served': bool(served),
                    'now': float(time.time()),
                })
                self._publish(res.get('published_signal_ids'))
