"""Canonical model-registration contract (pure-Rust backed)."""

from __future__ import annotations

import copy
import math
import threading
from typing import Any

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call
from lib.log import get_logger


logger = get_logger(__name__)


class ModelRegistrationError(ValueError):
    """A model entry does not satisfy the canonical registration contract."""


_registry_lock = threading.RLock()
_registered_models: dict[tuple[str, str], dict] = {}


def _json_safe(obj: Any) -> Any:
    if isinstance(obj, float) and not math.isfinite(obj):
        return 'NaN' if math.isnan(obj) else ('Infinity' if obj > 0 else '-Infinity')
    if isinstance(obj, dict):
        return {k: _json_safe(v) for k, v in obj.items()}
    if isinstance(obj, (list, tuple, set)):
        return [_json_safe(v) for v in obj]
    return obj


def _mr_call(op: str, payload: dict):
    try:
        return _rust_call(op, _json_safe(payload), sanitize=False, strict=True)
    except RustRpcError as exc:
        if exc.error_type == 'ModelRegistrationError':
            raise ModelRegistrationError(exc.message) from None
        raise
    except ValueError as exc:
        raise ModelRegistrationError(str(exc)) from exc


def _normalize_pricing(raw: Any) -> dict | None:
    return _mr_call('model_reg.normalize_pricing', {'raw': raw})


def normalize_model_entry(entry: dict, *, reject_legacy_cost: bool = False) -> dict:
    """Return a canonical, JSON-serializable copy of one model entry."""
    if not isinstance(entry, dict):
        raise ModelRegistrationError('model entry must be an object')
    inferred_caps = None
    if entry.get('capabilities_auto'):
        model_id = str(entry.get('model_id') or entry.get('id') or '').strip()
        if model_id:
            from lib.llm_dispatch.discovery import _infer_capabilities
            inferred_caps = list(_infer_capabilities(model_id))
    return dict(_mr_call('model_reg.normalize_entry', {
        'entry': entry,
        'reject_legacy_cost': bool(reject_legacy_cost),
        'inferred_caps': inferred_caps,
    }))


def _identity_ids(entry: dict) -> list[str]:
    """Logical and wire ids that must share provider-scoped metadata."""
    model_id = entry['model_id']
    try:
        from lib.llm_dispatch.model_entry import resolve_request_ids
        wire_ids = resolve_request_ids(entry)
    except Exception as exc:
        logger.debug('request-id resolution failed for %s: %s', model_id, exc)
        wire_ids = [model_id]
    return list(dict.fromkeys([model_id, *wire_ids]))


def register_model(entry: dict, *, provider_id: str = '',
                   reject_legacy_cost: bool = False) -> dict:
    """Validate and register one model through the shared application seam."""
    normalized = normalize_model_entry(
        entry, reject_legacy_cost=reject_legacy_cost)
    provider_key = str(provider_id or '').strip()
    with _registry_lock:
        for identity in _identity_ids(normalized):
            _registered_models[(provider_key, identity)] = copy.deepcopy(normalized)

    pricing = normalized.get('pricing')
    if isinstance(pricing, dict):
        identities = _identity_ids(normalized)
        if provider_key:
            from lib.pricing import set_provider_pricing
            for identity in identities:
                set_provider_pricing(provider_key, identity, pricing)
        else:
            from lib.pricing import MODEL_PRICING
            for identity in identities:
                MODEL_PRICING[identity] = copy.deepcopy(pricing)
    return normalized


def clear_provider_models(provider_id: str) -> None:
    provider_key = str(provider_id or '').strip()
    with _registry_lock:
        stale = [key for key in _registered_models if key[0] == provider_key]
        for key in stale:
            _registered_models.pop(key, None)
    if provider_key:
        from lib.pricing import clear_provider_pricing
        clear_provider_pricing(provider_key)


def registered_context_profile(model_id: str, provider_id: str = '') -> dict | None:
    keys = ((str(provider_id or ''), model_id), ('', model_id))
    with _registry_lock:
        row = next((_registered_models.get(key) for key in keys
                    if _registered_models.get(key) is not None), None)
        if not row or row.get('context_window') is None:
            return None
        return {
            'window': int(row['context_window']),
            'source': str(row.get('context_window_source') or 'model_registration'),
            'exact': bool(row.get('context_window_exact', True)),
        }


def routing_cost_per_1k(entry: dict, *, provider_id: str = '',
                        wire_model_id: str = '',
                        legacy_fallback: float | None = None) -> float:
    """Derive the private dispatch heuristic from actual pricing."""
    model_id = wire_model_id or str(entry.get('model_id') or '')
    info = None
    try:
        from lib.pricing import DEFAULT_USD_CNY_RATE, lookup_pricing
        info = lookup_pricing(model_id, provider_id, prompt_tokens=0)
    except Exception as exc:
        logger.debug('pricing lookup failed for %s: %s', model_id, exc)
        DEFAULT_USD_CNY_RATE = 7.24
    if not info and isinstance(entry.get('pricing'), dict):
        info = entry['pricing']
    return float(_mr_call('model_reg.routing_cost_per_1k', {
        'info': info,
        'usd_cny_rate': float(DEFAULT_USD_CNY_RATE),
        'legacy_fallback': legacy_fallback,
    }))


def canonicalize_providers(providers: list, *, reject_legacy_cost: bool = False,
                           activate: bool = True) -> list:
    out = copy.deepcopy(providers if isinstance(providers, list) else [])
    for provider_index, provider in enumerate(out):
        if not isinstance(provider, dict):
            raise ModelRegistrationError(
                f'providers[{provider_index}] must be an object')
        provider_id = str(provider.get('id') or provider.get('key')
                          or provider.get('brand') or '')
        if activate and provider_id:
            clear_provider_models(provider_id)
        models = provider.get('models') or []
        if not isinstance(models, list):
            raise ModelRegistrationError(
                f'providers[{provider_index}].models must be an array')
        normalizer = register_model if activate else normalize_model_entry
        provider['models'] = [
            (normalizer(model, provider_id=provider_id,
                        reject_legacy_cost=reject_legacy_cost)
             if activate else normalizer(
                 model, reject_legacy_cost=reject_legacy_cost))
            for model in models
        ]
    return out


__all__ = [
    'ModelRegistrationError',
    'canonicalize_providers',
    'clear_provider_models',
    'normalize_model_entry',
    'register_model',
    'registered_context_profile',
    'routing_cost_per_1k',
]
