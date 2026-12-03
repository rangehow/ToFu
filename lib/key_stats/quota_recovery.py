"""Exact billing-stop evidence for a dispatch-owned recovery probe (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.error_envelope import _rust_bridge as _bridge

from ._enable import _FRESH_WITHIN_BATCH, _pair_key_for
from ._state import (
    _cache, _commit_decision, _ensure_fresh_unlocked, _lock, _observe_store, _stats_path,
)


@dataclass(frozen=True)
class BillingStop:
    model: str
    receipt: object
    retry_at: float = 0.0
    provider_named: bool = False
    step: int = 0


def _decode_stop(raw: dict) -> BillingStop:
    receipt = raw['receipt'] if raw.get('receipt_kind') == 'managed' else ('legacy', raw.get('legacy'))
    return BillingStop(
        raw['model'], receipt, raw.get('retry_at', 0.0),
        bool(raw.get('provider_named')), int(raw.get('step', 0)))


def _encode_stop(stop: BillingStop) -> dict:
    managed = isinstance(stop.receipt, str)
    legacy = (stop.receipt[1] if not managed and isinstance(stop.receipt, tuple)
              and len(stop.receipt) == 2 else None)
    return {
        'model': stop.model, 'receipt_kind': 'managed' if managed else 'legacy',
        'receipt': stop.receipt if managed else None, 'legacy': legacy,
        'retry_at': stop.retry_at, 'provider_named': bool(stop.provider_named),
        'step': int(stop.step),
    }


def recovery_admission(
    provider: str, key: str, model: str, *, fresh=False,
) -> tuple[bool, tuple[BillingStop, ...]]:
    pk = _pair_key_for(provider, key)
    observed = _observe_store() if fresh or not _FRESH_WITHIN_BATCH.get() else None
    with _lock:
        if observed is not None:
            _ensure_fresh_unlocked(observed)
        res = _bridge.call('ks_recovery_admission', {
            'pk': pk, 'model': model or '', 'entry': _cache['stats'].get(pk),
            'overrides': {pk: _cache['overrides'][pk]} if pk in _cache['overrides'] else {},
        })
        return bool(res['allowed']), tuple(_decode_stop(s) for s in res['stops'])


def finish_billing_probe(provider: str, key: str, stops: tuple[BillingStop, ...]) -> None:
    _commit_decision({
        'op': 'finish_billing_probe', 'pk': _pair_key_for(provider, key),
        'stops': [_encode_stop(stop) for stop in stops],
    }, day_scoped=False)


def quota_probe_flight(identity):
    from lib.oauth.identity_flight import identity_flight

    key = str(_bridge.call('ks_probe_flight_key', {'identity': identity}))
    return identity_flight(_stats_path() + '.quota-probe', key, wait=False)
