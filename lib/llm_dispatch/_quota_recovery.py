"""Recover an already-admitted request from provider quota refusals (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass, field, replace
import math
import threading
import time
from uuid import uuid4

from lib.agent_core.abort_signal import AbortSignal
from lib.llm_dispatch import _rust_bridge as _bridge
from lib.llm_dispatch._credential_outage import _bound_account_id, _requesting_owner
from lib.log import get_logger

logger = get_logger('lib.llm_dispatch.api')


def _next_delay(step: int) -> float:
    return float(_bridge.call('outage_backoff_delay', {'count': int(step)}))


def _identities(slot):
    owner = slot.routing_owner_user_id
    tenant = slot.routing_tenant_id
    credential = (owner, tenant, slot.key_stats_provider_id(), slot.key_stats_key_name())
    if slot.oauth:
        credential = (owner, tenant, 'subscription', slot.oauth, _bound_account_id(slot))
    return credential + ('key',), credential + ('model', slot.model), credential + ('plan',)


@dataclass
class _Hold:
    retry_at: float
    step: int
    provider_named: bool
    action: str
    reason: str
    changed: AbortSignal = field(default_factory=AbortSignal)
    probing: bool = False
    receipt: object = None
    committing: bool = False

    def publish_change(self):
        changed, self.changed = self.changed, AbortSignal()
        changed.set()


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
    holds: tuple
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
        self._holds = {}

    def _matching(self, slot):
        return tuple((key, self._holds[key]) for key in _identities(slot) if key in self._holds)

    def blocks(self, slot):
        if not self._holds:
            return False
        with self._lock:
            return bool(self._matching(slot))

    def still_owns(self, probe, slot):
        with self._lock:
            matches = self._matching(slot)
            return len(matches) == len(probe.holds) and all(
                left[0] == right[0] and left[1] is right[1]
                for left, right in zip(matches, probe.holds))

    def reject(self, slot, *, billing, account_wide, subscription, seconds):
        from lib.network_routes import HEALTH_CACHE_TTL_S

        keys = _identities(slot)
        key = keys[0 if account_wide else 2 if subscription else 1]
        now = time.time()
        safe_seconds = float(seconds) if math.isfinite(seconds) else 0.0
        with self._lock:
            for old_key, old in list(self._holds.items()):
                if not old.probing and old.retry_at + HEALTH_CACHE_TTL_S < now:
                    self._holds.pop(old_key)
                    old.publish_change()
            previous = self._holds.get(key)
            plan = _bridge.call('policy_quota_recovery_reject', {
                'now': float(now),
                'seconds': safe_seconds,
                'billing': bool(billing),
                'subscription': bool(subscription),
                'previous_retry_at': previous.retry_at if previous is not None else None,
                'previous_step': previous.step if previous is not None else None,
                'previous_provider_named': bool(previous.provider_named) if previous is not None else False,
            })
            retry_at = float(plan['retry_at'])
            step = int(plan['step'])
            provider_named = bool(plan['provider_named'])
            receipt = uuid4().hex if billing else None
            hold = _Hold(retry_at, step, provider_named,
                         str(plan['action']), str(plan['reason']),
                         receipt=receipt, committing=bool(billing))
            self._holds[key] = hold
            if previous is not None:
                previous.publish_change()
        if billing:
            return {'receipt': receipt, 'retry_at': retry_at,
                    'provider_named': provider_named, 'step': step}
        return None

    def recorded(self, slot, evidence):
        with self._lock:
            for key in _identities(slot):
                hold = self._holds.get(key)
                if hold is not None and hold.receipt == evidence['receipt']:
                    hold.committing = False
                    hold.publish_change()

    def _candidate(self, request, slot):
        if not request.permits(slot):
            return None
        from lib.key_stats.quota_recovery import recovery_admission
        provider, credential = slot.key_stats_provider_id(), slot.key_stats_key_name()
        allowed, stops = recovery_admission(provider, credential, slot.model)
        if not allowed:
            return None
        key_scope, model_scope, _ = _identities(slot)
        by_key = {model_scope if stop.model else key_scope: stop for stop in stops}
        for key in (key_scope, model_scope):
            self._reconcile_stop(key, by_key.get(key))
        matching = self._matching(slot)
        return (matching, provider, credential, stops) if matching else None

    def _reconcile_stop(self, key, stop):
        previous = self._holds.get(key)
        if previous is not None and previous.committing:
            return
        if stop is None:
            if previous is not None and previous.receipt is not None:
                self._holds.pop(key)
                previous.publish_change()
            return
        if previous is not None and previous.receipt == stop.receipt:
            if stop.provider_named and stop.retry_at > previous.retry_at:
                previous.retry_at, previous.provider_named = stop.retry_at, True
                previous.publish_change()
            return
        self._holds[key] = _Hold(stop.retry_at or time.time() + _next_delay(0),
                                 stop.step, stop.provider_named, 'recharge', 'quota',
                                 receipt=stop.receipt)
        if previous is not None:
            previous.publish_change()

    def reserve(self, request, slots):
        with self._lock:
            now = time.time()
            for slot in slots:
                candidate = self._candidate(request, slot)
                if candidate is None:
                    continue
                matching, provider, credential, stops = candidate
                if slot.cooldown_until > now or any(
                        hold.retry_at > now or hold.probing or hold.committing
                        for _, hold in matching):
                    continue
                flight = self._claim_flight(_identities(slot)[0], slot, provider, credential, stops)
                if flight is None:
                    continue
                for _, hold in matching:
                    hold.probing = True
                request.probe = _Probe(matching, provider, credential, stops, flight)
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
        with self._lock:
            now = time.time()
            openings = set()
            slot_views = []
            changed_by_idx = {}
            for idx, slot in enumerate(slots):
                candidate = self._candidate(request, slot)
                if candidate is None:
                    continue
                matching, _, _, _ = candidate
                holds_only = [hold for _, hold in matching]
                openings.update(hold.changed for hold in holds_only)
                top_hold = max(holds_only, key=lambda item: (item.retry_at, item.provider_named))
                changed_by_idx[idx] = top_hold.changed
                slot_views.append({
                    'index': idx,
                    'model': str(slot.model),
                    'provider': str(slot.routing_provider_id or slot.provider_id),
                    'cooldown_until': float(slot.cooldown_until),
                    'holds': [{
                        'retry_at': float(h.retry_at),
                        'step': int(h.step),
                        'provider_named': bool(h.provider_named),
                        'action': str(h.action),
                        'reason': str(h.reason),
                    } for h in holds_only],
                })
            if not slot_views:
                return None
            res = _bridge.call('policy_quota_recovery_waiting', {
                'slots': slot_views,
                'now': float(now),
            })
            if not res:
                return None
            changed = changed_by_idx[int(res['slot_index'])]
            decision = QuotaWait(
                float(res['seconds']), bool(res['provider_named']),
                str(res['model']), str(res['provider']),
                str(res['action']), str(res['reason']), changed,
                reset_at=float(res['reset_at']) if res.get('reset_at') is not None else None,
            )
            if len(openings) > 1:
                return replace(decision, other_openings=tuple(openings - {decision.changed}))
            return decision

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
                for key, hold in probe.holds:
                    if self._holds.get(key) is hold:
                        if served:
                            self._holds.pop(key)
                        else:
                            hold.retry_at = time.time() + _next_delay(hold.step)
                            hold.provider_named = False
                    hold.probing = False
                    hold.publish_change()
