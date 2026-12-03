"""Shared request-local dispatch retry state and capacity-recovery decisions (Rust-backed)."""

from __future__ import annotations

import time

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger
from ._api_budget import _remember_route_missing_error
from ._api_errors import DispatchWaitStatus
from ._api_hygiene import _advance_credential_delivery_anomaly
from ._credential_outage import CredentialOutageRouting, _bound_account_id
from ._endpoint_outage import EndpointOutageRouting
from ._route_unavailable import RouteUnavailableRouting

logger = get_logger('lib.llm_dispatch.api')


def _route_slot_ref(slot) -> dict:
    return {
        'key_name': str(getattr(slot, 'key_name', '') or ''),
        'model': str(getattr(slot, 'model', '') or ''),
        'provider_id': str(getattr(slot, 'provider_id', '') or ''),
        'routing_provider_id': str(getattr(slot, 'routing_provider_id', '') or ''),
        'base_url': str(getattr(slot, 'base_url', '') or ''),
    }


def _bad_req_slot_ref(slot) -> dict:
    ref = _route_slot_ref(slot)
    ref['route_deployment_id'] = str(getattr(slot, 'route_deployment_id', '') or '')
    return ref


def _account_slot_ref(slot) -> dict:
    return {
        'key_name': str(getattr(slot, 'key_name', '') or ''),
        'bound_account_id': _bound_account_id(slot),
        'routing_owner_user_id': int(getattr(slot, 'routing_owner_user_id', 0) or 0),
        'routing_tenant_id': str(getattr(slot, 'routing_tenant_id', '') or ''),
    }


def responses_state_bound_pairs(dispatcher, body_or_messages, *, prefer_model, log_prefix=''):
    from lib.llm.responses_state_origin import responses_state_origins
    origins = responses_state_origins(body_or_messages)
    if not origins:
        return frozenset()
    pairs = dispatcher.responses_state_binding(origins, prefer_model=prefer_model)
    if pairs:
        logger.info('%s Responses state minted on deployment %s binds this dispatch: '
                    '%d slot(s) on other deployments excluded for the whole call',
                    log_prefix, ','.join(sorted(origins)), len(pairs))
    return pairs


def _cycling_can_ever_serve(dispatcher, capability, *, initial_exclude_models,
                            durable_models, durable_keys, durable_pairs,
                            strict_model, prefer_model):
    return dispatcher.has_capable_slots(
        capability, exclude_models=initial_exclude_models | durable_models,
        exclude_keys=durable_keys, exclude_pairs=durable_pairs,
        prefer_model=prefer_model if strict_model else None)


class DispatchRetryState:
    """Request-local retry and exclusion state shared by chat and stream dispatch."""

    _EXCLUSION_RESET_INTERVAL = 60
    _IS_CHAT = False

    def __init__(self, exclude_models=None, avoid_pairs=None, *,
                 dispatcher=None, owner_user_id=None, state_bound_pairs=(),
                 provider_wait_scope=None):
        self.exclude = set(exclude_models) if exclude_models else set()
        self.credential_outage = CredentialOutageRouting(dispatcher, owner_user_id)
        self.route_unavailable = RouteUnavailableRouting(dispatcher, owner_user_id)
        self.endpoint_outage = EndpointOutageRouting(dispatcher)
        self._initial_exclude_models = set(self.exclude)
        self.exclude_keys: set[str] = set()
        self.exclude_pairs: set[tuple[str, str]] = set()
        self.exclude_keys_durable: set[str] = set()
        self._state_bound_pairs = frozenset(state_bound_pairs or ())
        self.exclude_pairs_durable = set(self._state_bound_pairs)
        self.exclude_models_durable: set[str] = set()
        self._initial_avoid = set(avoid_pairs) if avoid_pairs else set()
        self.exclude_pairs |= self._initial_avoid
        self.last_err = None
        self.first_bad_request_err = None
        self.hard_attempts = 0
        self._429_count = 0
        self._credential_delivery_anomaly_count = 0
        self._cooldown_cycles = 0
        self._started_at = time.monotonic()
        self.queue_wait_ms = 0.0
        self.route_selection_ms = 0.0
        self._last_exclusion_reset = self._started_at
        self._gateway_streak_start = None
        self._saturation_start = None
        self._held_app_minute_limit = None
        self._rate_limited_models: dict[str, int] = {}
        self._rate_limit_ordinal = 0
        self.pacing_ticket = None
        self.pacing_order = None
        self._minute_limit_since: dict[tuple[str, str], float] = {}
        self.provider_wait_scope = provider_wait_scope
        self.quota = None
        self.provider_wait_cause: dict | None = None
        self.provider_retry_at = 0.0
        self.provider_wait_until = 0.0
        self.provider_wait_announced = False

    def note_quota_wait(self):
        self._saturation_start = None

    @property
    def active_quota(self):
        return self.quota if self.first_bad_request_err is None else None

    def check_quota_probe(self, slot, abort_check) -> bool:
        if self.quota is None or self.quota.probe is None:
            return True
        from lib.llm import AbortedError
        try:
            ready = self.quota.check_probe(slot)
            if ((self.quota.abort_signal is not None and self.quota.abort_signal.is_set())
                    or (abort_check and abort_check())):
                raise AbortedError('Aborted before provider quota probe')
        except BaseException:
            self.release_unentered_slot(slot)
            raise
        if not ready:
            self.release_unentered_slot(slot)
        return ready

    def settle_quota_probe(self, *, served=False):
        if self.quota is not None:
            self.quota.settle(served=served)

    def release_unentered_slot(self, slot):
        slot.release()
        self.settle_quota_probe()

    def record_queue_wait(self, started_monotonic: float) -> None:
        self.queue_wait_ms += max(0.0, (time.monotonic() - started_monotonic) * 1000)

    def record_route_selection(self, started_monotonic: float) -> None:
        self.route_selection_ms += max(0.0, (time.monotonic() - started_monotonic) * 1000)

    @property
    def total_attempts(self):
        return self.hard_attempts + self._429_count

    @property
    def capacity_wait_cycles(self):
        return self._429_count + self._cooldown_cycles

    def wait_status(self, cooldown_cause: str = ''):
        res = _bridge.call('retry_state_wait_status', {
            'started_at': float(self._started_at),
            'now_monotonic': float(time.monotonic()),
            'cooldown_cause': str(cooldown_cause or ''),
            'provider_wait_until': float(self.provider_wait_until or 0.0),
            'provider_retry_at': float(self.provider_retry_at or 0.0),
            'provider_wait_action': str((self.provider_wait_cause or {}).get('action') or ''),
        })
        return DispatchWaitStatus(**res)

    def gateway_outage_exceeded(self, budget_s):
        return budget_s > 0 and self._gateway_streak_start is not None and (
            time.monotonic() - self._gateway_streak_start) > budget_s

    def maybe_reset_exclusions(self, log_prefix, label):
        res = _bridge.call('retry_state_step_reset', {
            'capacity_wait_cycles': int(self.capacity_wait_cycles),
            'now_monotonic': float(time.monotonic()),
            'last_exclusion_reset': float(self._last_exclusion_reset),
            'reset_interval_s': float(self._EXCLUSION_RESET_INTERVAL),
            'exclude': sorted(self.exclude),
            'initial_exclude_models': sorted(self._initial_exclude_models),
            'exclude_models_durable': sorted(self.exclude_models_durable),
            'exclude_keys': sorted(self.exclude_keys),
            'exclude_pairs': [[k, m] for k, m in sorted(self.exclude_pairs)],
            'exclude_keys_durable': sorted(self.exclude_keys_durable),
            'exclude_pairs_durable': [[k, m] for k, m in sorted(self.exclude_pairs_durable)],
        })
        if not res.get('reset'):
            return
        if res.get('had_transient'):
            logger.info('%s %s: resetting hard-error exclusions after %ds of 429 cycling '
                        '(cycle #%d) — exclude_models=%s exclude_keys=%s exclude_pairs=%s',
                        log_prefix, label, self._EXCLUSION_RESET_INTERVAL,
                        self.capacity_wait_cycles, self.exclude, self.exclude_keys,
                        self.exclude_pairs)
            self.exclude = set(res['new_exclude'])
            self.exclude_keys = set(res['new_exclude_keys'])
            self.exclude_pairs = {(k, m) for k, m in res['new_exclude_pairs']}
        if res.get('has_durable'):
            logger.debug('%s %s: durable exclusions survive the reset: models=%s keys=%s pairs=%s',
                         log_prefix, label, self.exclude_models_durable,
                         self.exclude_keys_durable, self.exclude_pairs_durable)
        self._last_exclusion_reset = float(res['new_last_exclusion_reset'])

    def _effective(self) -> dict:
        return _bridge.call('retry_state_effective_exclusions', {
            'total_attempts': int(self.total_attempts),
            'exclude': sorted(self.exclude),
            'initial_exclude_models': sorted(self._initial_exclude_models),
            'exclude_models_durable': sorted(self.exclude_models_durable),
            'exclude_keys': sorted(self.exclude_keys),
            'exclude_keys_durable': sorted(self.exclude_keys_durable),
            'outage_keys': sorted(self.credential_outage.keys),
            'exclude_pairs': [[k, m] for k, m in sorted(self.exclude_pairs)],
            'exclude_pairs_durable': [[k, m] for k, m in sorted(self.exclude_pairs_durable)],
            'held_pairs': [[k, m] for k, m in sorted(self.held_pairs)],
            'has_initial_avoid': bool(self._initial_avoid),
        })

    def eff_exclude_models(self):
        v = self._effective()['models']
        return set(v) if v is not None else None

    def eff_exclude_keys(self):
        v = self._effective()['keys']
        return set(v) if v is not None else None

    @property
    def held_pairs(self):
        return self.route_unavailable.pairs | self.endpoint_outage.pairs

    def held_probe_delay_s(self):
        delays = [r.probe_delay_s() for r in (self.route_unavailable, self.endpoint_outage) if r.pairs]
        return min(delays) if delays else 0.0

    def eff_exclude_pairs(self):
        v = self._effective()['pairs']
        return {(k, m) for k, m in v} if v is not None else None

    def relax_avoid_if_exhausted(self):
        res = _bridge.call('retry_state_relax_avoid', {
            'initial_avoid': [[k, m] for k, m in sorted(self._initial_avoid)],
            'exclude_pairs': [[k, m] for k, m in sorted(self.exclude_pairs)],
        })
        if res.get('relaxed'):
            self.exclude_pairs = {(k, m) for k, m in res['exclude_pairs']}
            self._initial_avoid = set()
            return True
        return False

    def note_free_429(self, *, is_gateway=False, quota_hold=False):
        res = _bridge.call('retry_state_note_429', {
            'count_429': int(self._429_count),
            'is_gateway': bool(is_gateway),
            'quota_hold': bool(quota_hold),
            'gateway_streak_start': self._gateway_streak_start,
            'saturation_start': self._saturation_start,
            'now_monotonic': float(time.monotonic()),
        })
        self._429_count = int(res['count_429'])
        self._gateway_streak_start = res['gateway_streak_start']
        self._saturation_start = res['saturation_start']

    def note_rate_limited_model(self, slot):
        self._rate_limit_ordinal += 1
        self._rate_limited_models[getattr(slot, 'logical_model', '') or slot.model] = self._rate_limit_ordinal

    def rotation_models(self):
        return dict(self._rate_limited_models) or None

    def note_credential_delivery_anomaly(self, error) -> bool:
        self._credential_delivery_anomaly_count, exhausted = _advance_credential_delivery_anomaly(
            error, self._credential_delivery_anomaly_count)
        return exhausted

    def note_endpoint_outage(self):
        if self._gateway_streak_start is None:
            self._gateway_streak_start = time.monotonic()

    def note_success(self):
        self._gateway_streak_start = None
        self._saturation_start = None

    def hold_app_minute_limit(self, error):
        self._held_app_minute_limit = error
        self._saturation_start = None

    @property
    def holding_app_minute_limit(self) -> bool:
        return self.last_err is not None and self.last_err is self._held_app_minute_limit

    def saturation_exceeded(self, budget_s):
        return budget_s > 0 and self._saturation_start is not None and (
            time.monotonic() - self._saturation_start) > budget_s

    def note_cooldown_cycle(self):
        self._cooldown_cycles += 1
        if self._saturation_start is None and not self.holding_app_minute_limit:
            self._saturation_start = time.monotonic()

    def note_quota_key(self, slot):
        self.exclude_keys_durable.add(slot.key_name)
        self.hard_attempts += 1

    def note_account_exclusion(self, slot, dispatcher):
        keys = _bridge.call('retry_account_exclusion_keys', {
            'slot': _account_slot_ref(slot),
            'pool': [_account_slot_ref(c) for c in getattr(dispatcher, 'slots', ())],
        })
        self.exclude_keys_durable.update(str(k) for k in keys)

    def note_credential_model_limit(self, slot, error):
        from ._api_errors import DispatchRateLimitedNoRoute
        self.exclude_pairs_durable.add((slot.key_name, slot.model))
        self.last_err = DispatchRateLimitedNoRoute(error)

    def minute_limit_rejected_past_window(self, slot) -> bool:
        from . import quota_watch
        now = time.monotonic()
        since = self._minute_limit_since.setdefault((slot.key_name, slot.model), now)
        return bool(_bridge.call('retry_minute_limit_elapsed', {
            'since': float(since), 'now': float(now), 'window_s': float(quota_watch.WINDOW_S),
        }))

    def note_route_missing_model(self, model, error):
        model = str(model or '')
        if model:
            self.exclude.add(model)
            self.exclude_models_durable.add(model)
        self.last_err = _remember_route_missing_error(self.last_err, error)
        self.hard_attempts += 1

    def note_bad_request_route(self, slot, dispatcher):
        pairs = _bridge.call('retry_bad_request_route_pairs', {
            'slot': _bad_req_slot_ref(slot),
            'pool': [_bad_req_slot_ref(c) for c in getattr(dispatcher, 'slots', ())],
            'state_bound_pairs': [[k, m] for k, m in self._state_bound_pairs],
        })
        self.exclude_pairs_durable.update((str(k), str(m)) for k, m in pairs)
        self.hard_attempts += 1

    def note_permission_pair(self, slot, dispatcher, capability, log_prefix):
        res = _bridge.call('retry_evaluate_permission_pair', {
            'key_name': str(slot.key_name), 'model': str(slot.model),
            'existing_durable_pairs': [[k, m] for k, m in self.exclude_pairs_durable],
            'pool': [{'key_name': str(s.key_name), 'model': str(s.model),
                      'capabilities': sorted(s.capabilities)}
                     for s in getattr(dispatcher, 'slots', ())],
            'capability': str(capability or ''),
        })
        self.exclude_pairs_durable.add((slot.key_name, slot.model))
        self.hard_attempts += 1
        if res.get('escalate_whole_key'):
            self.exclude_keys_durable.add(slot.key_name)
            logger.warning('%s Permission denied on ALL models for key %s — excluding entire key',
                           log_prefix, slot.key_name)
            return True
        return False

    def note_permission_key(self, slot):
        self.exclude_keys_durable.add(slot.key_name)
        self.hard_attempts += 1

    def note_unrepresentable_route(self, slot, dispatcher):
        pairs = _bridge.call('retry_unrepresentable_route_pairs', {
            'slot': _route_slot_ref(slot),
            'pool': [_route_slot_ref(c) for c in getattr(dispatcher, 'slots', ())],
        })
        self.exclude_pairs_durable.update((str(k), str(m)) for k, m in pairs)

    def note_generic_error(self, slot, *, is_timeout, strict_model):
        res = _bridge.call('retry_state_note_generic', {
            'key_name': str(slot.key_name), 'model': str(slot.model),
            'is_timeout': bool(is_timeout), 'strict_model': bool(strict_model),
            'is_chat': self._IS_CHAT, 'hard_attempts': int(self.hard_attempts),
        })
        if res.get('add_pair'):
            self.exclude_pairs.add((str(res['add_pair'][0]), str(res['add_pair'][1])))
        if res.get('add_model'):
            self.exclude.add(str(res['add_model']))
        if res.get('add_model_durable'):
            self.exclude_models_durable.add(str(res['add_model_durable']))
        self.hard_attempts = int(res['hard_attempts'])

    def note_subscription_quota(self):
        self.note_free_429()


class ChatRetryState(DispatchRetryState):
    """Non-stream model exclusions last for the whole unchanged request."""

    _IS_CHAT = True

    def note_stream_only(self, slot):
        self.exclude.add(slot.model)
        self.exclude_models_durable.add(slot.model)
        self.hard_attempts += 1

    def note_subscription_quota(self):
        self._429_count += 1
