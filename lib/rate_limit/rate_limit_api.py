"""Token-bucket rate limiter for the public API (pure-Rust backed)."""

from __future__ import annotations

import math
import threading
import time
from dataclasses import dataclass

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)


@dataclass
class _Bucket:
    capacity: float
    tokens: float
    refill_rate: float
    last_refill: float

    def _to_dict(self) -> dict[str, float]:
        return {'capacity': self.capacity, 'tokens': self.tokens, 'refill_rate': self.refill_rate, 'last_refill': self.last_refill}

    def _step(self, action: str, now: float, n: float = 0.0) -> dict:
        res = _tail_call('rate_limit.bucket_step', {**self._to_dict(), 'action': action, 'now': float(now), 'n': float(n)})
        self.tokens, self.last_refill = float(res['tokens']), float(res['last_refill'])
        return res

    def refill(self, now: float) -> None:
        self._step('refill', now)

    def try_consume(self, n: float, now: float) -> bool:
        return bool(self._step('try_consume', now, n)['allowed'])

    def consume_force(self, n: float, now: float) -> None:
        self._step('consume_force', now, n)

    def retry_after(self, n: float, now: float) -> float:
        res = self._step('retry_after', now, n)
        return float('inf') if res['infinite'] else float(res['seconds'])


@dataclass
class RateDecision:
    allowed: bool
    reason: str = ''
    retry_after_s: float = 0.0
    rpm_limit: int = 0
    rpm_remaining: int = 0
    tpd_limit: int = 0
    tpd_remaining: int = 0


_lock = threading.Lock()
_state: dict[str, dict] = {}


def _bucket_from(d: dict) -> _Bucket:
    return _Bucket(float(d['capacity']), float(d['tokens']), float(d['refill_rate']), float(d['last_refill']))


def _decision_from(d: dict) -> RateDecision:
    retry = float('inf') if d.get('retry_after_inf') else float(d.get('retry_after_s', 0.0))
    return RateDecision(bool(d['allowed']), str(d.get('reason', '')), retry, 0, 0, int(d.get('tpd_limit', 0)), int(d.get('tpd_remaining', 0)))


def _shared_bucket_store():
    from lib.rate_limit.rate_limit_store import get_token_bucket_store
    return get_token_bucket_store()


def _bucket_retry_after(tokens: float, n: float, refill_rate: float) -> float:
    res = _tail_call('rate_limit.retry_after', {'tokens': float(tokens), 'n': float(n), 'refill_rate': float(refill_rate)})
    return float('inf') if res['infinite'] else float(res['seconds'])


def _check_request_shared(store, key_id: str, tpd: int, now: float) -> RateDecision:
    peek = store.bucket_try_consume(f'{key_id}:tpd', float(tpd), tpd / 86400.0, 0.0, now)
    res = _tail_call('rate_limit.shared_tpd_decision', {
        'tpd': tpd, 'backend_failed': peek is None,
        'fail_open': bool(getattr(store, 'fail_open', True)),
        'tokens': 0.0 if peek is None else float(peek[1]),
    })
    if res.get('log_mode'):
        logger.warning('[RateLimit] spending store unavailable; %s policy', res['log_mode'])
    return _decision_from(res)


def check_request(auth_ctx, *, request_cost: int = 1) -> RateDecision:
    if auth_ctx is not None and getattr(auth_ctx, 'via_open_mode', False):
        return check_open_mode_request(request_cost=request_cost)
    if auth_ctx is None or not auth_ctx.key_id:
        return RateDecision(allowed=True)
    tpd = max(0, int(auth_ctx.rate_limit_tpd or 0))
    if tpd == 0:
        return RateDecision(allowed=True)
    store = _shared_bucket_store()
    if store is not None:
        return _check_request_shared(store, auth_ctx.key_id, tpd, time.time())
    now = time.time()
    with _lock:
        existing = _state.get(auth_ctx.key_id)
        res = _tail_call('rate_limit.tpd_check', {
            'tpd_limit': tpd, 'now': float(now),
            'bucket': existing['tpd']._to_dict() if existing is not None else None,
        })
        _state[auth_ctx.key_id] = {'tpd': _bucket_from(res['bucket'])}
        return _decision_from(res['decision'])


def check_open_mode_request(*, request_cost: int = 1, client_ip: str | None = None) -> RateDecision:
    return RateDecision(allowed=True)


def record_tokens(key_id: str, n_tokens: int, *, rpm_limit: int = 0, tpd_limit: int = 0) -> None:
    if not key_id or n_tokens <= 0:
        return
    store = _shared_bucket_store()
    if store is not None:
        store.bucket_consume_force(
            f'{key_id}:tpd', float(n_tokens), time.time(),
            capacity=float(tpd_limit) if tpd_limit > 0 else None,
            refill_rate=(tpd_limit / 86400.0) if tpd_limit > 0 else None)
        return
    now = time.time()
    with _lock:
        existing = _state.get(key_id)
        res = _tail_call('rate_limit.tpd_record', {
            'n_tokens': int(n_tokens), 'tpd_limit': int(tpd_limit), 'now': float(now),
            'bucket': existing['tpd']._to_dict() if existing is not None else None,
        })
        if not res['noop']:
            _state[key_id] = {'tpd': _bucket_from(res['bucket'])}


def api_rate_limit_stats() -> dict[str, int]:
    with _lock:
        return {'entries': len(_state)}


def apply_headers(response, decision: RateDecision) -> None:
    if not decision or decision.tpd_limit <= 0:
        return
    try:
        inf = not math.isfinite(decision.retry_after_s)
        headers = _tail_call('rate_limit.headers_for_decision', {
            'allowed': bool(decision.allowed), 'tpd_limit': int(decision.tpd_limit),
            'tpd_remaining': int(decision.tpd_remaining),
            'retry_after_s': 0.0 if inf else float(decision.retry_after_s), 'retry_after_inf': inf,
        })
        for k, v in headers.items():
            response.headers[k] = v
    except Exception as e:
        logger.debug('[RateLimit] header injection failed: %s', e)


__all__ = ['RateDecision', 'check_request', 'check_open_mode_request', 'record_tokens', 'apply_headers', 'api_rate_limit_stats']
