# HOT_PATH — functions in this module are called per-request.
"""lib/model_info/_limits.py — Auto-learned model and route token limits.

CRITICAL SHARED STATE — this module owns the SINGLE process-wide instances of
``_LEARNED_MODEL_LIMITS``, ``_LEARNED_ROUTE_LIMITS``, and ``_limits_lock``.
Pure sanitization, route-key hashing, and error-evidence parsing delegate to
the pure-Rust ``tofu-mcp-and-tooling-cli`` engine.
"""

import json
import os
import threading
from dataclasses import dataclass

from lib.log import get_logger
from lib.model_info._max_output import (
    _DEFAULT_UNKNOWN_MAX_OUTPUT,
    _MODEL_MAX_OUTPUT,
)
from lib.tool_results import _rust_bridge

logger = get_logger(__name__)

_limits_lock = threading.Lock()
_LEARNED_MODEL_LIMITS: dict[str, int] = {}
_LEARNED_ROUTE_LIMITS: dict[str, int] = {}
_MAX_MODEL_ID_CHARS = 256
_MAX_ROUTE_KEY_CHARS = 80
_MAX_LEARNED_MODEL_LIMIT = 1_000_000
_MAX_LEARNED_MODEL_ENTRIES = 2_048


def _sanitize_learned_limits(
    raw_limits,
    *,
    max_entries: int = _MAX_LEARNED_MODEL_ENTRIES,
    max_key_chars: int = _MAX_MODEL_ID_CHARS,
) -> tuple[dict[str, int], bool]:
    """Return a bounded plain-map projection of persisted model limits."""
    had_non_str_key = False
    payload_raw = raw_limits
    if isinstance(raw_limits, dict):
        filtered = {k: v for k, v in raw_limits.items() if isinstance(k, str)}
        had_non_str_key = len(filtered) != len(raw_limits)
        payload_raw = filtered
    res = _rust_bridge.call(
        'mi_sanitize_learned_limits',
        {
            'raw_limits': payload_raw,
            'max_entries': max_entries,
            'max_key_chars': max_key_chars,
        },
        sanitize=True,
    )
    cleaned = {str(k): int(v) for k, v in res['cleaned'].items()}
    changed = bool(res['changed']) or had_non_str_key or (
        isinstance(raw_limits, dict) and cleaned != raw_limits
    )
    return cleaned, changed


def _repair_persisted_limits(cfg_path: str) -> None:
    """Sanitize the file's current map under its cross-writer lock."""
    from lib.json_store import update_json_atomic

    def _mutate(cfg):
        if not isinstance(cfg, dict):
            cfg = {}
        limits, _ = _sanitize_learned_limits(cfg.get('model_limits'))
        route_limits, _ = _sanitize_learned_limits(
            cfg.get('route_model_limits'),
            max_key_chars=_MAX_ROUTE_KEY_CHARS,
        )
        cfg['model_limits'] = limits
        cfg['route_model_limits'] = route_limits
        return cfg

    update_json_atomic(cfg_path, _mutate, default={})


def _load_learned_limits() -> dict:
    """Load auto-learned model token limits from server config."""
    try:
        from lib.config_dir import config_path
        cfg_path = config_path('server_config.json')
        if os.path.isfile(cfg_path):
            with open(cfg_path) as f:
                cfg = json.load(f)
            limits, changed = _sanitize_learned_limits(cfg.get('model_limits'))
            if changed:
                try:
                    _repair_persisted_limits(cfg_path)
                except Exception as e:
                    logger.warning(
                        '[ModelInfo] Failed to repair learned limits: %s', e)
            if limits:
                logger.info('[ModelInfo] Loaded %d auto-learned model limits',
                            len(limits))
            return limits
    except Exception as e:
        logger.warning('[ModelInfo] Failed to load learned model limits: %s', e)
    return {}


_LEARNED_MODEL_LIMITS = _load_learned_limits()


def _load_learned_route_limits() -> dict[str, int]:
    """Load bounded route-scoped output limits from server config."""
    try:
        from lib.config_dir import config_path
        cfg_path = config_path('server_config.json')
        if os.path.isfile(cfg_path):
            with open(cfg_path) as handle:
                cfg = json.load(handle)
            limits, changed = _sanitize_learned_limits(
                cfg.get('route_model_limits'),
                max_key_chars=_MAX_ROUTE_KEY_CHARS,
            )
            if changed:
                _repair_persisted_limits(cfg_path)
            return limits
    except Exception as error:
        logger.warning(
            '[ModelInfo] Failed to load learned route limits: %s', error)
    return {}


_LEARNED_ROUTE_LIMITS = _load_learned_route_limits()


def _clamp_max_tokens(model: str, max_tokens: int) -> int:
    limit = _clamp_family_max_tokens(model, max_tokens)
    learned = _LEARNED_MODEL_LIMITS.get(model)
    if learned:
        limit = min(limit, learned)
    return limit


def _family_output_limit(model: str) -> int:
    for _name, (check_fn, family_limit) in _MODEL_MAX_OUTPUT.items():
        if check_fn(model):
            return family_limit(model) if callable(family_limit) else family_limit
    return _DEFAULT_UNKNOWN_MAX_OUTPUT


def _clamp_family_max_tokens(model: str, max_tokens: int) -> int:
    if not isinstance(max_tokens, int) or max_tokens <= 0:
        max_tokens = _DEFAULT_UNKNOWN_MAX_OUTPUT
    return min(max_tokens, _family_output_limit(model))


def route_output_limit(
    model: str,
    *,
    route_key: str = '',
    declared_limit: int = 0,
    wire_model: str = '',
) -> int:
    return _clamp_route_max_tokens(
        model, _family_output_limit(model), route_key=route_key,
        declared_limit=declared_limit, wire_model=wire_model)


def _clamp_route_max_tokens(
    model: str,
    max_tokens: int,
    *,
    route_key: str = '',
    declared_limit: int = 0,
    wire_model: str = '',
) -> int:
    limit = _clamp_family_max_tokens(model, max_tokens)
    learned_name = _LEARNED_MODEL_LIMITS.get(wire_model or model)
    if learned_name:
        limit = min(limit, learned_name)
    if isinstance(declared_limit, int) and declared_limit > 0:
        limit = min(limit, declared_limit)
    learned = _LEARNED_ROUTE_LIMITS.get(str(route_key or ''))
    if learned:
        limit = min(limit, learned)
    return limit


def _route_output_limit_key(
    *,
    provider_id: str,
    offering_id: str,
    deployment_id: str,
    protocol: str,
    model: str,
) -> str:
    return str(
        _rust_bridge.call(
            'mi_route_output_limit_key',
            {
                'provider_id': provider_id,
                'offering_id': offering_id,
                'deployment_id': deployment_id,
                'protocol': protocol,
                'model': model,
            },
        )
    )


def _persist_learned_entry(
    target_map: dict[str, int],
    cfg_key: str,
    entry_key: str,
    limit: int,
    *,
    max_key_chars: int,
    audit_event: str,
    audit_field: str,
    log_warning: bool = False,
) -> None:
    with _limits_lock:
        old = target_map.get(entry_key)
        if old == limit:
            return
        target_map.pop(entry_key, None)
        target_map[entry_key] = limit
        sanitized, _ = _sanitize_learned_limits(
            target_map, max_key_chars=max_key_chars)
        target_map.clear()
        target_map.update(sanitized)
        if log_warning:
            logger.warning(
                '[ModelInfo] Auto-learned max_tokens for model=%s: %d (was: %s). '
                'Persisting to config.', entry_key, limit, old or 'unknown')
        try:
            from lib.config_dir import config_path
            from lib.json_store import update_json_atomic
            cfg_path = config_path('server_config.json')

            def _mutate(cfg):
                if not isinstance(cfg, dict):
                    cfg = {}
                limits, _ = _sanitize_learned_limits(
                    cfg.get(cfg_key), max_key_chars=max_key_chars)
                limits.pop(entry_key, None)
                limits[entry_key] = limit
                limits, _ = _sanitize_learned_limits(
                    limits, max_key_chars=max_key_chars)
                cfg[cfg_key] = limits
                return cfg

            persisted = update_json_atomic(cfg_path, _mutate, default={})
            persisted_limits, _ = _sanitize_learned_limits(
                (persisted or {}).get(cfg_key), max_key_chars=max_key_chars)
            target_map.clear()
            target_map.update(persisted_limits)
        except Exception as error:
            logger.error(
                '[ModelInfo] Failed to persist %s: %s',
                cfg_key, error, exc_info=True)
    try:
        from lib.log import audit_log
        audit_log(audit_event, **{audit_field: entry_key, 'max_tokens': limit, 'previous': old})
    except Exception as audit_error:
        logger.debug('[ModelInfo] %s audit failed: %s', audit_event, audit_error)


def _learn_route_limit(route_key: str, limit: int) -> None:
    """Persist provider/Offering/Deployment/protocol-specific evidence."""
    if not (
        isinstance(route_key, str)
        and route_key
        and route_key == route_key.strip()
        and len(route_key) <= _MAX_ROUTE_KEY_CHARS
        and isinstance(limit, int)
        and not isinstance(limit, bool)
        and 1 <= limit <= _MAX_LEARNED_MODEL_LIMIT
    ):
        logger.warning('[ModelInfo] Ignoring invalid learned route limit')
        return
    _persist_learned_entry(
        _LEARNED_ROUTE_LIMITS, 'route_model_limits', route_key, limit,
        max_key_chars=_MAX_ROUTE_KEY_CHARS,
        audit_event='route_model_limit_learned', audit_field='route_key',
    )


def _learn_model_limit(model: str, limit: int, *, route_key: str = ''):
    """Auto-learn and persist a model's max_tokens limit."""
    if route_key:
        _learn_route_limit(route_key, limit)
        return
    if not (
        isinstance(model, str)
        and model
        and model == model.strip()
        and len(model) <= _MAX_MODEL_ID_CHARS
        and isinstance(limit, int)
        and not isinstance(limit, bool)
        and 1 <= limit <= _MAX_LEARNED_MODEL_LIMIT
    ):
        logger.warning(
            '[ModelInfo] Ignoring invalid learned model limit identity/value')
        return
    _persist_learned_entry(
        _LEARNED_MODEL_LIMITS, 'model_limits', model, limit,
        max_key_chars=_MAX_MODEL_ID_CHARS,
        audit_event='model_limit_learned', audit_field='model',
        log_warning=True,
    )


@dataclass(frozen=True)
class TokenLimitEvidence:
    """Normalized provider evidence for an output-token boundary."""

    field: str
    boundary: int
    inclusive: bool

    @property
    def maximum_allowed(self) -> int:
        return self.boundary if self.inclusive else self.boundary - 1


def _parse_token_limit_evidence(
    error_text: str,
    model: str,
) -> TokenLimitEvidence | None:
    """Parse inclusive/exclusive output-token bounds from provider text."""
    res = _rust_bridge.call(
        'mi_parse_token_limit_evidence',
        {'error_text': error_text or ''},
    )
    if not res:
        return None
    evidence = TokenLimitEvidence(
        field=str(res['field']),
        boundary=int(res['boundary']),
        inclusive=bool(res['inclusive']),
    )
    logger.debug(
        '[ModelInfo] Parsed output-token boundary=%d inclusive=%s maximum=%d for model=%s',
        evidence.boundary, evidence.inclusive, evidence.maximum_allowed, model)
    return evidence


def _parse_token_limit_from_error(error_text: str, model: str):
    evidence = _parse_token_limit_evidence(error_text, model)
    return evidence.maximum_allowed if evidence is not None else None
