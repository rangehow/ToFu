"""One failed-attempt policy for sync/async streams and non-stream chat (Rust-backed)."""

from __future__ import annotations

import math
import time

from lib.llm.llm_errors import (
    AbortedError, BadRequestError, ContentFilterError, EndpointUnreachableError,
    InvalidImageError, LocalRequestPreparationError, ModelRouteMissingError,
    ModelRouteUnavailableError, PermissionError_, PromptTooLongError, RateLimitError,
    RequestScopedError, RequestTransportError, StreamOnlyError,
    billing_action_required, is_subscription_quota_error, parse_subscription_retry_after,
)
from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger
from ._api_budget import (
    _force_oauth_token_refresh, _raise_if_429_attempt_budget_exhausted,
    _record_route_missing_model,
)
from ._api_contention import _note_paced_send_refused, _shared_contention_retry_delay
from ._api_errors import DispatchSharedContentionDeferred
from ._credential_outage import _bound_account_id, _requesting_owner
from ._endpoint_outage import log_endpoint_outage
from ._route_unavailable import log_route_unavailable
from . import quota_watch
from .quota_watch import observe_rejection

logger = get_logger('lib.llm_dispatch.api')

_ERROR_KIND_TABLE = (
    (LocalRequestPreparationError, 'local_preparation'),
    (DispatchSharedContentionDeferred, 'deferred'),
    (ModelRouteUnavailableError, 'route_unavailable'),
    (RateLimitError, 'rate_limit'),
    (PermissionError_, 'permission'),
    (EndpointUnreachableError, 'endpoint_unreachable'),
    (AbortedError, 'aborted'),
    (ContentFilterError, 'content_filter'),
    (PromptTooLongError, 'prompt_too_long'),
    (InvalidImageError, 'invalid_image'),
    (StreamOnlyError, 'stream_only'),
    (RequestTransportError, 'transport'),
    (RequestScopedError, 'request_scoped'),
    (ModelRouteMissingError, 'model_missing'),
    (BadRequestError, 'bad_request'),
    (Exception, 'unexpected'),
    (BaseException, 'cancelled'),
)


def _safe_opt_float(value):
    if value is None:
        return None
    try:
        f = float(value)
        return f if math.isfinite(f) else None
    except (TypeError, ValueError, OverflowError):
        return None


def _safe_opt_int(value):
    return int(value) if isinstance(value, int) and not isinstance(value, bool) else None


def _provider_hold_seconds(error):
    signals = getattr(error, 'provider_rate_signals', None)
    return float(_bridge.call('budget_provider_hold_seconds', {
        'error_retry_after': _safe_opt_float(getattr(error, 'retry_after_s', None)),
        'signal_retry_after': _safe_opt_float(getattr(signals, 'retry_after_s', None)),
        'signal_remaining': _safe_opt_int(getattr(signals, 'remaining', None)),
        'signal_reset_s': _safe_opt_float(getattr(signals, 'reset_s', None)),
    }))


def _notify_retry(callback, slot, *, strict_model: bool, attempt: int,
                  reason: str, status_code: int) -> None:
    if callback is None:
        return
    callback(
        attempt=attempt, reason=reason, status_code=status_code,
        attempt_model=slot.model,
        provider_id=(slot.routing_provider_id or slot.provider_id),
        strict_model=bool(strict_model),
    )


def _classify_error_kind(error) -> str:
    for cls, kind in _ERROR_KIND_TABLE:
        if isinstance(error, cls):
            return kind
    raise TypeError('A stream failure must be an exception')


def _emit_log(spec) -> None:
    if not isinstance(spec, dict) or not spec.get('message'):
        return
    fn = getattr(logger, spec.get('level') or 'info', logger.info)
    fn('%s', spec['message'], exc_info=bool(spec.get('exc_info')))


class DispatchFailurePolicy:
    _IS_CHAT = False

    def __init__(
        self, state, dispatcher, *, capability, strict_model, max_429_attempts,
        owner_user_id, log_prefix, on_retry=None, restart=None,
        attempt_observer=None, on_failure=None, keep_model_on_app_minute_limit=False,
    ):
        self.state = state
        self.dispatcher = dispatcher
        self.capability = capability
        self.strict_model = strict_model
        self.max_429_attempts = max_429_attempts
        self.keep_model_on_app_minute_limit = (
            keep_model_on_app_minute_limit and strict_model and max_429_attempts is None)
        self.owner_user_id = owner_user_id
        self.log_prefix = log_prefix
        self.on_retry = on_retry
        self.restart = restart
        self.attempt_observer = attempt_observer
        self.on_failure = on_failure
        self._oauth_refresh_used = False

    def _retry_notice(self, slot, spec):
        if isinstance(spec, dict):
            _notify_retry(
                self.on_retry, slot, strict_model=self.strict_model,
                attempt=int(spec['attempt']), reason=str(spec['reason']),
                status_code=int(spec['status_code']),
            )

    def _restart(self, reason):
        if reason and self.restart is not None:
            self.restart(reason)

    def _note_failure_cause(self, error):
        if self.on_failure is not None:
            self.on_failure(type(error).__name__)

    def _remember_failure(self, error):
        self.state.last_err = error
        self._note_failure_cause(error)

    def _apply_account_health(self, spec):
        if not isinstance(spec, dict):
            return
        from lib.model_routing.health import HealthTarget, owner_health_registry
        owner_health_registry(spec['owner_user_id'], spec['tenant_id']).record_failure(
            HealthTarget('subscription_account', spec['account_id'], spec['oauth']),
            reason=spec['reason'], cooldown_seconds=spec.get('cooldown_seconds'))

    def _apply_slot_action(self, slot, action, error):
        if not isinstance(action, dict):
            return
        kind = action.get('kind')
        if kind == 'release':
            slot.release()
        elif kind == 'record_error':
            kw = {'is_rate_limit': bool(action.get('is_rate_limit'))}
            if action.get('pass_error'):
                kw['error'] = error
            elif 'error_str' in action:
                kw['error'] = str(action['error_str'])
            for field in ('is_quota_exhausted', 'is_account_quota', 'is_gateway',
                          'is_shared_contention'):
                if field in action:
                    kw[field] = bool(action[field])
            if 'cooldown_s' in action:
                kw['cooldown_s'] = action['cooldown_s']
            slot.record_error(**kw)

    def _billing_stop_evidence(self, error, slot, account_quota):
        return _bridge.call('policy_billing_stop_evidence', {
            'api_key': str(getattr(slot, 'api_key', '') or ''),
            'routing_provider_id': str(getattr(slot, 'routing_provider_id', '') or ''),
            'provider_id': str(getattr(slot, 'provider_id', '') or ''),
            'route_credential_id': str(getattr(slot, 'route_credential_id', '') or ''),
            'route_deployment_id': str(getattr(slot, 'route_deployment_id', '') or ''),
            'model': str(getattr(slot, 'model', '') or ''),
            'status_code': int(getattr(error, 'status_code', 0) or 0),
            'account_quota': bool(account_quota),
            'observed_at_ms': int(time.time() * 1000),
        })

    def _build_request(self, error, slot, tag, now_epoch, now_mono) -> dict:
        kind = _classify_error_kind(error)
        err_msg = str(error)
        signals = getattr(error, 'provider_rate_signals', None)
        is_proto_conv = False
        proto_code = ''
        if kind == 'local_preparation':
            from lib.llm.conversion import ProtocolConversionError
            is_proto_conv = isinstance(error, ProtocolConversionError)
            proto_code = str(getattr(error, 'code', '') or '') if is_proto_conv else ''
        is_sub_text = False
        parsed_sub_ra = None
        if kind == 'unexpected' or (kind == 'stream_only' and not self._IS_CHAT):
            is_sub_text = bool(is_subscription_quota_error(err_msg))
            if is_sub_text:
                parsed_sub_ra = _safe_opt_float(parse_subscription_retry_after(err_msg))
        quota = getattr(self.state, 'active_quota', None)
        minute_since = getattr(self.state, '_minute_limit_since', None)
        since_val = minute_since.get((slot.key_name, slot.model)) if isinstance(minute_since, dict) else None
        return {
            'is_chat': self._IS_CHAT,
            'strict_model': bool(self.strict_model),
            'max_429_attempts': self.max_429_attempts,
            'keep_model_on_app_minute_limit': bool(self.keep_model_on_app_minute_limit),
            'owner_user_id': _requesting_owner(self.owner_user_id),
            'log_prefix': str(self.log_prefix or ''),
            'tag': str(tag or ''),
            'oauth_refresh_used': bool(self._oauth_refresh_used),
            'hard_attempts': int(self.state.hard_attempts),
            'count_429': int(self.state._429_count),
            'credential_delivery_anomaly_count': int(getattr(self.state, '_credential_delivery_anomaly_count', 0) or 0),
            'holding_app_minute_limit': bool(getattr(self.state, 'holding_app_minute_limit', False)),
            'has_last_err': self.state.last_err is not None,
            'has_first_bad_request_err': getattr(self.state, 'first_bad_request_err', None) is not None,
            'active_quota_permits': bool(quota is not None and quota.permits(slot)),
            'has_past_window_hook': callable(getattr(self.dispatcher, 'shared_contention_rejecting_past_window', None)),
            'minute_limit_since': float(since_val) if since_val is not None else None,
            'now_epoch': float(now_epoch),
            'now_monotonic': float(now_mono),
            'window_s': float(quota_watch.WINDOW_S),
            'slot': {
                'key_name': str(getattr(slot, 'key_name', '') or ''),
                'model': str(getattr(slot, 'model', '') or ''),
                'logical_model': str(getattr(slot, 'logical_model', '') or ''),
                'provider_id': str(getattr(slot, 'provider_id', '') or ''),
                'routing_provider_id': str(getattr(slot, 'routing_provider_id', '') or ''),
                'route_credential_id': str(getattr(slot, 'route_credential_id', '') or ''),
                'route_deployment_id': str(getattr(slot, 'route_deployment_id', '') or ''),
                'routing_owner_user_id': int(getattr(slot, 'routing_owner_user_id', 0) or 0),
                'routing_tenant_id': str(getattr(slot, 'routing_tenant_id', '') or ''),
                'oauth': str(getattr(slot, 'oauth', '') or ''),
                'api_key': str(getattr(slot, 'api_key', '') or ''),
                'has_subscription_account': getattr(slot, 'subscription_account', None) is not None,
                'subscription_account_rotation': bool(getattr(slot, 'subscription_account_rotation', False)),
                'bound_account_id': _bound_account_id(slot),
            },
            'error': {
                'kind': kind,
                'type_name': type(error).__name__,
                'message': err_msg,
                'status_code': int(getattr(error, 'status_code', 0) or 0),
                'reason': str(getattr(error, 'reason', '') or ''),
                'gateway_message': str(getattr(error, 'gateway_message', '') or ''),
                'failure_stage': str(getattr(error, 'failure_stage', '') or ''),
                'is_quota': bool(getattr(error, 'is_quota', False)),
                'is_gateway': bool(getattr(error, 'is_gateway', False)),
                'is_shared_contention': bool(getattr(error, 'is_shared_contention', False)),
                'is_subscription_quota': bool(getattr(error, 'is_subscription_quota', False)),
                'is_credential_delivery_anomaly': bool(getattr(error, 'is_credential_delivery_anomaly', False)),
                'retry_after_s': _safe_opt_float(getattr(error, 'retry_after_s', None)),
                'signal_retry_after': _safe_opt_float(getattr(signals, 'retry_after_s', None)),
                'signal_remaining': _safe_opt_int(getattr(signals, 'remaining', None)),
                'signal_reset_s': _safe_opt_float(getattr(signals, 'reset_s', None)),
                'is_protocol_conversion_error': is_proto_conv,
                'protocol_conversion_code': proto_code,
                'billing_action_required': bool(billing_action_required(err_msg)) if kind == 'rate_limit' else False,
                'is_subscription_quota_text': is_sub_text,
                'parsed_subscription_retry_after': parsed_sub_ra,
            },
        }

    def handle(self, error, slot, *, tag):
        try:
            return self._handle(error, slot, tag=tag)
        finally:
            if getattr(self.state, 'quota', None) is not None:
                self.state.settle_quota_probe()

    def _handle(self, error, slot, *, tag):
        now_epoch, now_mono = time.time(), time.monotonic()
        plan = _bridge.call('policy_plan_failure',
                            self._build_request(error, slot, tag, now_epoch, now_mono))
        branch = plan.get('branch')
        if branch == 'rate_limit_hold_quota':
            return self._exec_hold_quota(plan, error, slot)
        if branch == 'rate_limit':
            return self._exec_rate_limit(plan, error, slot, now_mono)
        if branch == 'permission':
            return self._exec_permission(plan, error, slot)
        return self._exec_standard(plan, error, slot, tag)

    def _exec_hold_quota(self, plan, error, slot):
        _note_paced_send_refused(self.state, error)
        if plan.get('billing_stop') is not None:
            error.billing_stop = dict(plan['billing_stop'])
        hq = plan['hold_quota']
        recovery = self.state.quota.recovery
        evidence = recovery.reject(
            slot, billing=bool(hq['billing']), account_wide=bool(hq['account_wide']),
            subscription=bool(hq['subscription']), seconds=float(hq['seconds']))
        try:
            slot.record_error(
                is_rate_limit=True, is_quota_exhausted=bool(hq['billing']),
                is_account_quota=bool(hq['account_wide']), quota_recovery=evidence,
                error=str(hq['slot_error']))
        finally:
            if evidence is not None:
                recovery.recorded(slot, evidence)
        observe_rejection(slot, error, queue_wait_ms=self.state.queue_wait_ms)
        self._remember_failure(error)
        self.state.note_free_429(is_gateway=False, quota_hold=True)
        if plan.get('note_rate_limited_model'):
            self.state.note_rate_limited_model(slot)
        self._restart(plan.get('restart_reason'))
        return float(plan.get('return_delay_s') or 0.0)

    def _exec_rate_limit(self, plan, error, slot, now_mono):
        _note_paced_send_refused(self.state, error)
        if plan.get('billing_stop') is not None:
            error.billing_stop = dict(plan['billing_stop'])
        self.state.provider_retry_at = float(plan['provider_retry_at'])
        self.state.provider_wait_announced = bool(plan['provider_wait_announced'])
        self.state.provider_wait_cause = dict(plan['provider_wait_cause'])
        self._apply_slot_action(slot, plan.get('slot_action'), error)
        observe_rejection(slot, error, queue_wait_ms=self.state.queue_wait_ms)
        self._remember_failure(error)
        if plan.get('note_rate_limited_model'):
            self.state.note_rate_limited_model(slot)
        retry_delay_s = _shared_contention_retry_delay(
            self.dispatcher, slot, bool(getattr(error, 'is_shared_contention', False)),
            self.log_prefix, per_credential=bool(plan.get('credential_limit')),
            retry_after_s=getattr(error, 'retry_after_s', None))
        if plan.get('record_minute_limit_since'):
            self.state._minute_limit_since.setdefault((slot.key_name, slot.model), now_mono)
        sub = (plan['past_window_plan']
               if (plan.get('check_past_window')
                   and self.dispatcher.shared_contention_rejecting_past_window(slot))
               else plan['continuation'])
        if sub.get('state_mutation') == 'note_credential_model_limit':
            self.state.note_credential_model_limit(slot, error)
        elif sub.get('state_mutation') == 'note_quota_key':
            self.state.note_quota_key(slot)
        if sub.get('note_free_429'):
            nf = sub['note_free_429']
            self.state.note_free_429(is_gateway=bool(nf['is_gateway']),
                                     quota_hold=bool(nf['quota_hold']))
        if sub.get('hold_app_minute_limit'):
            self.state.hold_app_minute_limit(error)
        anom = sub.get('anomaly')
        if isinstance(anom, dict) and anom.get('is_anomaly'):
            self.state._credential_delivery_anomaly_count = int(anom['next_count'])
            error.credential_delivery_anomaly_attempts = int(anom['next_count'])
            error.credential_delivery_anomaly_limit = int(anom['limit'])
        bc = sub.get('budget_check')
        if isinstance(bc, dict) and bc.get('exhausted'):
            _raise_if_429_attempt_budget_exhausted(
                max_429_attempts=self.max_429_attempts,
                upstream_attempts=int(bc['attempts']), last_error=error)
        _emit_log(sub.get('log'))
        if sub.get('outcome') == 'raise_error':
            raise error
        self._apply_account_health(sub.get('account_health'))
        if sub.get('note_account_exclusion'):
            self.state.note_account_exclusion(slot, self.dispatcher)
        self._retry_notice(slot, sub.get('retry_notice'))
        self._restart(sub.get('restart_reason'))
        if sub.get('use_contention_retry_delay') and retry_delay_s > 0:
            return retry_delay_s
        return float(sub.get('return_delay_s') or 0.0)

    def _exec_permission(self, plan, error, slot):
        if plan.get('try_oauth_refresh'):
            self._oauth_refresh_used = True
            if _force_oauth_token_refresh(slot.oauth, self.log_prefix, self.owner_user_id):
                ok = plan['oauth_refresh_ok']
                self._apply_slot_action(slot, ok.get('slot_action'), error)
                _emit_log(ok.get('log'))
                self._restart(ok.get('restart_reason'))
                return float(ok.get('return_delay_s') or 0.0)
            logger.warning('%s', plan['oauth_refresh_fail_log'])
        self._apply_slot_action(slot, plan.get('slot_action'), error)
        self._remember_failure(error)
        if plan.get('permission_mode') == 'whole_key':
            self.state.note_permission_key(slot)
            logger.warning('%s', plan['whole_key_log'])
        elif not self.state.note_permission_pair(slot, self.dispatcher, self.capability, self.log_prefix):
            logger.warning('%s%s', plan['pair_log_prefix'], self.dispatcher.summarize_slots(self.capability))
        self._restart(plan.get('restart_reason'))
        return float(plan.get('return_delay_s') or 0.0)

    def _exec_standard(self, plan, error, slot, tag):
        if plan.get('set_error_logical_model') is not None:
            error.logical_model = str(plan['set_error_logical_model'])
        if plan.get('set_slot_stream_only'):
            slot.stream_only = True
        self._apply_slot_action(slot, plan.get('slot_action'), error)
        outcome = plan.get('outcome')
        if outcome == 'reject_pinned_account':
            from lib.llm.llm_errors import ModelAdmissionRefused
            from lib.model_routing.domain import ModelRoutingError
            from lib.oauth.account_dispatch import reject_bound_account
            from lib.storage.errors import StorageError
            try:
                reject_bound_account(slot.subscription_account)
            except (ModelRoutingError, StorageError) as exc:
                raise ModelAdmissionRefused(plan['save_failed_message']) from exc
            raise ModelAdmissionRefused(plan['reauth_message']) from None
        if outcome == 'absorb_credential_outage':
            if not self.state.credential_outage.absorb(error, slot, log_prefix=tag):
                raise error
            self._remember_failure(error)
            if self.attempt_observer is not None:
                self.attempt_observer.note_cause(plan['observer_note_cause'])
            return 0.0
        if plan.get('remember_failure'):
            self._remember_failure(error)
        elif plan.get('set_last_err_if_none'):
            self.state.last_err = error
        if plan.get('note_failure_cause'):
            self._note_failure_cause(error)
        if plan.get('observer_note_cause') and self.attempt_observer is not None:
            self.attempt_observer.note_cause(plan['observer_note_cause'])
        if plan.get('set_first_bad_request_if_none'):
            self.state.first_bad_request_err = error
        if plan.get('reject_bound_account'):
            from lib.model_routing.domain import ModelRoutingError
            from lib.oauth.account_dispatch import reject_bound_account
            from lib.storage.errors import StorageError
            try:
                reject_bound_account(slot.subscription_account)
            except (ModelRoutingError, StorageError):
                logger.warning('%s', plan['reject_persist_warning'])
        self._apply_account_health(plan.get('account_health'))
        if plan.get('note_account_exclusion'):
            self.state.note_account_exclusion(slot, self.dispatcher)
        if plan.get('record_route_missing_model'):
            _record_route_missing_model(self.dispatcher, slot, error)
        probe_in_s = None
        if plan.get('absorb_route_unavailable'):
            probe_in_s = self.state.route_unavailable.absorb(error, slot)
        if plan.get('absorb_endpoint_outage'):
            probe_in_s = self.state.endpoint_outage.absorb(slot)
        if plan.get('note_endpoint_outage'):
            self.state.note_endpoint_outage()
        if plan.get('inc_hard_attempts'):
            self.state.hard_attempts += 1
        if plan.get('note_free_429'):
            nf = plan['note_free_429']
            self.state.note_free_429(is_gateway=bool(nf['is_gateway']),
                                     quota_hold=bool(nf['quota_hold']))
        mut = plan.get('state_mutation')
        if mut == 'note_unrepresentable_route':
            self.state.note_unrepresentable_route(slot, self.dispatcher)
        elif mut == 'note_route_missing_model':
            self.state.note_route_missing_model(slot.model, error)
        elif mut == 'note_bad_request_route':
            self.state.note_bad_request_route(slot, self.dispatcher)
        elif mut == 'note_stream_only':
            self.state.note_stream_only(slot)
        elif mut == 'note_subscription_quota':
            self.state.note_subscription_quota()
        elif mut == 'note_generic_error':
            self.state.note_generic_error(
                slot, is_timeout=bool(plan['is_timeout']), strict_model=bool(plan['strict_model']))
        bc = plan.get('budget_check')
        if isinstance(bc, dict) and bc.get('exhausted'):
            _raise_if_429_attempt_budget_exhausted(
                max_429_attempts=self.max_429_attempts,
                upstream_attempts=int(bc['attempts']), last_error=error)
        if plan.get('log_route_unavailable'):
            log_route_unavailable(self.log_prefix, slot, error,
                                  verdicts=self.state.route_unavailable.verdicts,
                                  probe_in_s=probe_in_s)
        elif plan.get('log_endpoint_outage'):
            log_endpoint_outage(self.log_prefix, slot, error,
                                observations=self.state.endpoint_outage.observations,
                                probe_in_s=probe_in_s)
        else:
            _emit_log(plan.get('log'))
        if outcome == 'raise_error':
            raise error
        if plan.get('attempt_source') is not None:
            attempt = (self.state.endpoint_outage.observations
                       if plan['attempt_source'] == 'outage_observations'
                       else self.state.hard_attempts)
            self._retry_notice(slot, {
                'attempt': attempt, 'reason': plan['retry_notice_reason'],
                'status_code': plan['retry_notice_status_code'],
            })
        else:
            self._retry_notice(slot, plan.get('retry_notice'))
        self._restart(plan.get('restart_reason'))
        return float(plan.get('return_delay_s') or 0.0)


class ChatFailurePolicy(DispatchFailurePolicy):
    """Whole-response delivery stays request-scoped; stream-only models retire."""
    _IS_CHAT = True
