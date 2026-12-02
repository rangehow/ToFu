"""lib/llm_dispatch/retry_i18n.py — Dispatch-retry HUD i18n fields & budget (Rust-backed)."""

from __future__ import annotations

import json

from lib.llm_dispatch import _rust_bridge as _bridge

GATEWAY_RETRY_TOKEN = 'Upstream error'
ROUTE_UNAVAILABLE_REASON_PREFIX = 'Model route unavailable: '
RETRY_REASON_KEYS = {
    'Waiting for network recovery': 'stream.retryReason.networkRecovery',
    'Endpoint unreachable': 'stream.retryReason.endpointUnreachable',
    'Request timed out': 'stream.retryReason.requestTimedOut',
    'Waiting for model (rate-limited)': 'stream.retryReason.waitingForModel',
    'Key balance exhausted': 'stream.retryReason.keyBalanceExhausted',
    'Upstream error': 'stream.retryReason.upstreamError',
    'Waiting for model (retry backoff)': 'stream.retryReason.waitingBackoff',
    'Waiting for model (shared project limit)': 'stream.retryReason.waitingSharedProject',
    'Rate limited (429)': 'stream.retryReason.rateLimited',
    'Subscription quota reached': 'stream.retryReason.subscriptionQuotaReached',
}
COOLDOWN_WAIT_REASON_TOKENS = frozenset({
    'Waiting for network recovery',
    'Waiting for model (retry backoff)',
    'Waiting for model (shared project limit)',
})


def _sig_key(signature: tuple) -> str:
    return json.dumps(signature, ensure_ascii=False, default=str)


class RetryPhaseEventBudget:
    """Bound duplicate retry/wait phase frames via the Rust engine.

    Rust computes the exact power-of-two emit schedule and returns a bounded
    suppression lease (`skip` count or exhaustion) so high-frequency retry
    storms require only O(log N) RPC calls per signature.
    """

    MAX_SIGNATURES = 8
    MAX_EVENTS_PER_SIGNATURE = 16

    def __init__(self) -> None:
        self._handle: int | None = None
        self._gen: int = 0
        # Local Rust-granted suppression leases keyed by raw signature tuple:
        # [skip_remaining | None (exhausted), skipped_since_rpc]
        self._leases: dict[tuple, list[int | None]] = {}
        self._full: bool = False

    def _ensure_handle(self) -> int:
        gen = _bridge.daemon_generation()
        if self._handle is None or self._gen != gen:
            res = _bridge.call('retry_budget_create', {
                'max_signatures': self.MAX_SIGNATURES,
                'max_events_per_signature': self.MAX_EVENTS_PER_SIGNATURE,
            })
            self._handle = int(res['handle'])
            self._gen = _bridge.daemon_generation()
            self._leases.clear()
            self._full = False
        return self._handle

    def __del__(self) -> None:
        handle = getattr(self, '_handle', None)
        if handle is not None and _bridge is not None:
            _bridge.queue_drop('retry_budget_drop', handle, getattr(self, '_gen', 0))

    @property
    def maximum_events(self) -> int:
        return self.MAX_SIGNATURES * self.MAX_EVENTS_PER_SIGNATURE

    def _step(self, signature: tuple, *, wait_mode: bool) -> bool:
        lease = self._leases.get(signature)
        if lease is None:
            if self._full:
                return False
            advance = 0
        else:
            remaining = lease[0]
            if remaining is None:
                return False
            if remaining > 0:
                lease[0] = remaining - 1
                lease[1] = int(lease[1] or 0) + 1
                return False
            advance = int(lease[1] or 0)
            lease[1] = 0

        res = _bridge.call('retry_budget_step', {
            'handle': self._ensure_handle(),
            'signature': _sig_key(signature),
            'advance': advance,
            'wait_mode': wait_mode,
        })
        if res.get('full'):
            self._full = True
        if signature in self._leases or len(self._leases) < self.MAX_SIGNATURES:
            skip = res.get('skip')
            self._leases[signature] = [None if skip is None else int(skip), 0]
        return bool(res.get('emit'))

    def should_emit(self, signature: tuple) -> bool:
        return self._step(signature, wait_mode=False)

    def should_emit_wait(self, signature: tuple) -> bool:
        return self._step(signature, wait_mode=True)

    def complete_wait(self, signature: tuple) -> bool:
        if self._handle is None:
            return False
        return bool(_bridge.call('retry_budget_complete_wait', {
            'handle': self._ensure_handle(),
            'signature': _sig_key(signature),
        }))


def cooldown_wait_label(causes: set) -> tuple:
    res = _bridge.call('retry_cooldown_wait_label', {
        'causes': sorted(str(c) for c in (causes or ())),
    })
    return str(res[0]), int(res[1])


def retry_phase_fields(*, model: str, attempt: int, reason: str = '',
                       status_code: int = 0,
                       legacy_detail: str = '') -> dict:
    return dict(_bridge.call('retry_phase_fields', {
        'model': str(model or ''),
        'attempt': int(attempt or 0),
        'reason': str(reason or ''),
        'status_code': int(status_code or 0),
        'legacy_detail': str(legacy_detail or ''),
    }))


__all__ = [
    'RetryPhaseEventBudget',
    'GATEWAY_RETRY_TOKEN',
    'ROUTE_UNAVAILABLE_REASON_PREFIX',
    'RETRY_REASON_KEYS',
    'COOLDOWN_WAIT_REASON_TOKENS',
    'cooldown_wait_label',
    'retry_phase_fields',
]
