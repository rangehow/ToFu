"""Upstream rate-limit attempt budgets, outage/saturation escalation and cooldown policy."""

from __future__ import annotations

import os
import time

from lib.llm.llm_errors import RateLimitError
from lib.llm_dispatch import _rust_bridge as _bridge
from lib.llm_dispatch._api_errors import (
    DispatchNoAdmissibleSlot, DispatchNoCapableSlot, DispatchRateLimitBudgetExceeded,
)
from lib.log import get_logger

logger = get_logger('lib.llm_dispatch.api')

_DEFAULT_429_SATURATION_SECS = 0.0


def _validate_429_attempt_budget(max_429_attempts: int | None) -> int | None:
    if max_429_attempts is None:
        return None
    if isinstance(max_429_attempts, bool) or not isinstance(max_429_attempts, int) or max_429_attempts <= 0:
        raise ValueError('max_429_attempts must be a positive integer or None')
    return max_429_attempts


def _raise_if_429_attempt_budget_exhausted(
    *, max_429_attempts: int | None, upstream_attempts: int, last_error: Exception,
) -> None:
    if max_429_attempts is not None and upstream_attempts >= max_429_attempts:
        raise DispatchRateLimitBudgetExceeded(
            last_error, attempts=upstream_attempts, limit=max_429_attempts,
        ) from last_error


def _env_positive_float(name: str, default: float = 0.0) -> float:
    try:
        raw = os.environ.get(name)
        if raw is None or not raw.strip():
            return default
        v = float(raw)
        return v if v > 0 else 0.0
    except (ValueError, TypeError) as e:
        logger.debug('[Dispatch] %s parse failed: %s', name, e)
        return default


def _gateway_outage_budget_secs() -> float:
    return _env_positive_float('TOFU_GATEWAY_OUTAGE_BUDGET_S', 0.0)


def _saturation_budget_secs() -> float:
    return _env_positive_float('TOFU_429_SATURATION_SECS', _DEFAULT_429_SATURATION_SECS)


def _force_oauth_token_refresh(
    oauth: str, log_prefix: str = '', owner_user_id: int | None = None,
) -> bool:
    try:
        from lib.llm._transport import transport_owner_scope
        owner_scope = transport_owner_scope(owner_user_id)
        if oauth == 'claude':
            from lib.oauth.claude import claude_refresh_token as _refresh
        elif oauth == 'codex':
            from lib.oauth.codex import codex_refresh_token as _refresh
        elif oauth == 'kimi':
            from lib.oauth.kimi import kimi_refresh_token as _refresh
        else:
            logger.warning('%s _force_oauth_token_refresh: unknown oauth provider %r',
                           log_prefix, oauth)
            return False
        refreshed = _refresh(user_id=owner_scope)
    except Exception as e:
        logger.warning('%s Forced %s token refresh raised: %s', log_prefix, oauth, e, exc_info=True)
        return False
    if refreshed:
        logger.info('%s Forced %s token refresh succeeded — retrying request once', log_prefix, oauth)
        return True
    logger.warning('%s Forced %s token refresh returned no token', log_prefix, oauth)
    return False


def _saturation_escalate(log_prefix, label, *, elapsed_s, budget_s, cycles, model):
    plan = _bridge.call('budget_plan_saturation', {
        'log_prefix': str(log_prefix or ''), 'label': str(label or ''),
        'elapsed_s': float(elapsed_s), 'budget_s': float(budget_s),
        'cycles': int(cycles), 'model': str(model) if model else None,
    })
    logger.warning('%s', plan['log_message'])
    try:
        from lib.log import audit_log as _audit
        _audit(plan['audit_event'], **plan['audit_fields'])
    except Exception as _ae:
        logger.debug('%s saturation audit_log failed: %s', log_prefix, _ae)
    raise RateLimitError(
        plan['error_message'], is_saturation=True,
        status_code=int(plan['status_code']), reason=plan['error_reason'])


def _raise_dispatch_exhausted(last_err, *, max_retries, capability,
                              prefer_model=None, first_err=None, what='dispatch'):
    from lib.key_stats import is_strict_billing_stop_admission
    from lib.llm.llm_errors import BadRequestError, EndpointUnreachableError
    kind = ('endpoint_unreachable' if isinstance(last_err, EndpointUnreachableError)
            else 'bad_request' if isinstance(last_err, BadRequestError) else '')
    plan = _bridge.call('budget_plan_exhaustion', {
        'has_last_err': last_err is not None,
        'last_err_kind': kind,
        'last_err_str': str(last_err) if last_err is not None else '',
        'last_err_base_url': str(getattr(last_err, 'base_url', '') or ''),
        'first_err_is_bad_request': isinstance(first_err, BadRequestError),
        'first_err_differs_from_last': first_err is not last_err,
        'strict_billing_stop_admission': (
            bool(is_strict_billing_stop_admission()) if last_err is None else False),
        'capability': str(capability or ''),
        'prefer_model': str(prefer_model) if prefer_model else None,
    })
    action = plan['action']
    if action == 'raise_no_admissible_slot':
        raise DispatchNoAdmissibleSlot(plan['message'])
    if action == 'raise_endpoint_unreachable':
        raise EndpointUnreachableError(plan['message'], base_url=plan['base_url']) from last_err
    if action == 'raise_first_from_last':
        raise first_err from last_err
    if action == 'raise_last':
        raise last_err
    raise DispatchNoCapableSlot(plan['message'])


def _remember_route_missing_error(previous, route_missing_error):
    from lib.llm.llm_errors import ModelRouteMissingError
    if previous is not None and not isinstance(previous, ModelRouteMissingError):
        return previous
    return route_missing_error


def _record_route_missing_model(dispatcher, slot, error) -> None:
    recorder = getattr(dispatcher, 'mark_model_route_missing', None)
    if not callable(recorder):
        return
    try:
        recorder(provider_id=str(getattr(slot, 'provider_id', '') or ''),
                 model=str(getattr(slot, 'model', '') or ''), error=str(error))
    except Exception as exc:
        logger.warning('[Dispatch] Failed to suppress route-missing model %s/%s: %s',
                       getattr(slot, 'provider_id', '') or '?',
                       getattr(slot, 'model', '') or '?', exc)


def _unix_time_ns() -> int:
    precise = getattr(time, 'time_ns', None)
    return int(precise()) if callable(precise) else int(float(time.time()) * 1_000_000_000)
