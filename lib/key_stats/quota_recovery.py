"""Exact billing-stop evidence for a dispatch-owned recovery probe.

Read admission through the same store as Settings and ordinary picks. A
probe may clear only the billing stop it witnessed, never a later rejection
or an owner's override. These helpers do not schedule or send requests.
"""
from __future__ import annotations

from dataclasses import dataclass
import hashlib
import json
import math

from ._enable import (
    _FRESH_WITHIN_BATCH,
    _credential_auto_disabled,
    _has_explicit_false_override_unlocked,
    _pair_key_for,
)
from ._state import (
    _cache, _commit_decision, _ensure_fresh_unlocked, _lock, _observe_store, _stats_path,
)


@dataclass(frozen=True)
class BillingStop:
    model: str  # empty for verified account-wide HTTP 402
    receipt: object
    retry_at: float = 0.0
    provider_named: bool = False
    step: int = 0


def _stop(entry, model: str) -> BillingStop | None:
    if model:
        models = entry.get('exhausted_models') or {}
        if model not in models:
            return None
        legacy = models[model]
    elif entry.get('exhausted'):
        legacy = entry.get('exhausted_at')
    else:
        return None
    evidence = (entry.get('quota_recovery') or {}).get(model)
    if isinstance(evidence, dict) and isinstance(evidence.get('receipt'), str):
        retry_at, step = evidence.get('retry_at', 0.0), evidence.get('step', 0)
        if (isinstance(retry_at, (float, int)) and math.isfinite(retry_at)
                and type(step) is int and step >= 0):
            return BillingStop(model, evidence['receipt'], retry_at,
                               bool(evidence.get('provider_named')), step)
    return BillingStop(model, ('legacy', legacy))


def recovery_admission(provider: str, key: str, model: str, *, fresh=False
                       ) -> tuple[bool, tuple[BillingStop, ...]]:
    """Return explicit/credential admission and all of this route's billing stops.

    The positive verdict only allows the normal picker to consider a quota
    probe. It does not admit work on an unselected route or bypass a key the
    owner turned off. Auto-disabled credentials are not probed either unless
    the owner explicitly enabled them; last-resort promotion is not a probe.
    """
    pk = _pair_key_for(provider, key)
    observed = _observe_store() if fresh or not _FRESH_WITHIN_BATCH.get() else None
    with _lock:
        if observed is not None:
            _ensure_fresh_unlocked(observed)
        entry = _cache['stats'].get(pk) or {}
        allowed = (not _has_explicit_false_override_unlocked(pk)
                   and (_cache['overrides'].get(pk) is True
                        or not _credential_auto_disabled(entry)))
        stops = (_stop(entry, ''), _stop(entry, model) if model else None)
        return allowed, tuple(stop for stop in stops if stop is not None)


def finish_billing_probe(provider: str, key: str, stops: tuple[BillingStop, ...]) -> None:
    """Verified provider success releases only matching billing receipts."""
    pk = _pair_key_for(provider, key)

    def clear(stats, overrides):
        if overrides.get(pk) is False:
            return
        entry = stats.get(pk) or {}
        for stop in stops:
            # A legacy model reason is not a version, unlike a 402 observation
            # timestamp. Never retire a model stop based on body text equality.
            if ((stop.model and not isinstance(stop.receipt, str))
                    or _stop(entry, stop.model) != stop):
                continue
            if stop.model:
                models = dict(entry['exhausted_models'])
                models.pop(stop.model, None)
                entry['exhausted_models'] = models
            else:
                entry.update(exhausted=False, exhausted_at=None, probe_due=False)
            recovery = dict(entry.get('quota_recovery') or {})
            recovery.pop(stop.model, None)
            entry['quota_recovery'] = recovery

    _commit_decision(clear, day_scoped=False)


def quota_probe_flight(identity):
    """Cross-process nonwaiting flight at the credential health store's scope.

    The identity contains public IDs and a scope, never key bytes. The
    kernel releases a dead probe; no guessed lease TTL authorizes another.
    """
    from lib.oauth.identity_flight import identity_flight

    scope = json.dumps(identity, ensure_ascii=True, separators=(',', ':'))
    key = hashlib.sha256(scope.encode('ascii')).hexdigest()[:24]
    return identity_flight(_stats_path() + '.quota-probe', key, wait=False)
