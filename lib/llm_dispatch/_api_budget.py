"""Upstream rate-limit attempt budgets, outage/saturation escalation and cooldown policy."""

from __future__ import annotations

import os
import time

from lib.llm.llm_errors import RateLimitError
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
    *,
    max_429_attempts: int | None,
    upstream_attempts: int,
    last_error: Exception,
) -> None:
    if max_429_attempts is not None and upstream_attempts >= max_429_attempts:
        raise DispatchRateLimitBudgetExceeded(
            last_error, attempts=upstream_attempts, limit=max_429_attempts,
        ) from last_error


def _gateway_outage_budget_secs() -> float:
    try:
        v = float(os.environ.get('TOFU_GATEWAY_OUTAGE_BUDGET_S', '') or '0')
        return v if v > 0 else 0.0
    except (ValueError, TypeError) as e:
        logger.debug('[Dispatch] TOFU_GATEWAY_OUTAGE_BUDGET_S parse failed: %s', e)
        return 0.0


def _saturation_budget_secs() -> float:
    try:
        raw = os.environ.get('TOFU_429_SATURATION_SECS')
        if raw is None or not raw.strip():
            return _DEFAULT_429_SATURATION_SECS
        parsed = float(raw)
        return parsed if parsed > 0 else 0.0
    except (ValueError, TypeError) as e:
        logger.debug('[Dispatch] TOFU_429_SATURATION_SECS parse failed: %s', e)
        return _DEFAULT_429_SATURATION_SECS


def _force_oauth_token_refresh(
    oauth: str,
    log_prefix: str = '',
    owner_user_id: int | None = None,
) -> bool:
    try:
        from lib.llm._transport import transport_owner_scope
        owner_scope = transport_owner_scope(owner_user_id)
        if oauth == 'claude':
            from lib.oauth.claude import claude_refresh_token
            refreshed = claude_refresh_token(user_id=owner_scope)
        elif oauth == 'codex':
            from lib.oauth.codex import codex_refresh_token
            refreshed = codex_refresh_token(user_id=owner_scope)
        elif oauth == 'kimi':
            from lib.oauth.kimi import kimi_refresh_token
            refreshed = kimi_refresh_token(user_id=owner_scope)
        else:
            logger.warning('%s _force_oauth_token_refresh: unknown oauth provider %r',
                           log_prefix, oauth)
            return False
    except Exception as e:
        logger.warning('%s Forced %s token refresh raised: %s',
                       log_prefix, oauth, e, exc_info=True)
        return False
    if refreshed:
        logger.info('%s Forced %s token refresh succeeded — retrying request once',
                    log_prefix, oauth)
        return True
    logger.warning('%s Forced %s token refresh returned no token', log_prefix, oauth)
    return False


def _saturation_escalate(log_prefix, label, *, elapsed_s, budget_s, cycles, model):
    logger.warning(
        '%s %s: 429 saturation — every candidate slot continuously '
        'rate-limited for %.0fs (budget %.0fs, %d cycles, model=%s) — '
        'escalating to caller for model fallback',
        log_prefix, label, elapsed_s, budget_s, cycles, model or '?')
    try:
        from lib.log import audit_log as _audit
        _audit('llm_429_saturation', model=model or '',
               elapsed_s=round(elapsed_s, 1), cycles=cycles, budget_s=budget_s)
    except Exception as _ae:
        logger.debug('%s saturation audit_log failed: %s', log_prefix, _ae)
    raise RateLimitError(
        f'429 saturation: all candidate slots continuously rate-limited for '
        f'{elapsed_s:.0f}s (budget {budget_s:.0f}s, {cycles} cycles)',
        is_saturation=True, status_code=429, reason=f'saturation:{elapsed_s:.0f}s')


def _raise_dispatch_exhausted(last_err, *, max_retries, capability,
                              prefer_model=None, first_err=None, what='dispatch'):
    from lib.llm.llm_errors import BadRequestError, EndpointUnreachableError
    if last_err is None:
        from lib.key_stats import is_strict_billing_stop_admission
        if is_strict_billing_stop_admission():
            target = f'model={prefer_model}' if prefer_model else f'capability={capability}'
            raise DispatchNoAdmissibleSlot(
                f'No policy-admissible slot for {target}; no upstream request was sent')
    if isinstance(last_err, EndpointUnreachableError):
        target = prefer_model or capability
        url = getattr(last_err, 'base_url', '') or ''
        msg = ('Endpoint unreachable during connection setup for %s. '
               'Last connection failure: %s'
               % (('model %r' % target) if prefer_model else ('capability %r' % capability),
                  str(last_err)))
        if url:
            msg += ' (last tried: %s)' % url
        raise EndpointUnreachableError(msg, base_url=url) from last_err
    if (isinstance(first_err, BadRequestError)
            and isinstance(last_err, BadRequestError)
            and first_err is not last_err):
        raise first_err from last_err
    if last_err is not None:
        raise last_err
    target = f'model={prefer_model}' if prefer_model else f'capability={capability}'
    raise DispatchNoCapableSlot(f'No slot available for {target}; no upstream request was sent')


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
        recorder(
            provider_id=str(getattr(slot, 'provider_id', '') or ''),
            model=str(getattr(slot, 'model', '') or ''),
            error=str(error),
        )
    except Exception as exc:
        logger.warning(
            '[Dispatch] Failed to suppress route-missing model %s/%s: %s',
            getattr(slot, 'provider_id', '') or '?',
            getattr(slot, 'model', '') or '?', exc)


def _unix_time_ns() -> int:
    precise = getattr(time, 'time_ns', None)
    if callable(precise):
        return int(precise())
    return int(float(time.time()) * 1_000_000_000)
