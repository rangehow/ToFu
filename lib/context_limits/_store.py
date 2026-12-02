"""Persistence and key helpers for learned context limits (pure-Rust backed)."""

import json
import os

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

_MIN_LEARNABLE = 4_000
_MAX_LEARNABLE = 50_000_000
_MAX_CONTEXT_LIMIT_COMPONENT_CHARS = 256
_MAX_CONTEXT_LIMIT_KEY_CHARS = _MAX_CONTEXT_LIMIT_COMPONENT_CHARS * 2 + 2
_MAX_CONTEXT_LIMIT_ENTRIES = 2048


def _facade():
    import lib.context_limits as _f
    return _f


def _key(provider_id: str | None, model: str) -> str:
    return str(_tail_call('context_limits.key', {'provider_id': provider_id, 'model': model}, sanitize=True, strict=False))


def _prune_learned_state(
    limits: dict[str, int], meta: dict[str, dict], *, max_entries: int = _MAX_CONTEXT_LIMIT_ENTRIES,
) -> tuple[dict[str, int], dict[str, dict], bool]:
    res = _tail_call('context_limits.prune_state', {'limits': limits, 'meta': meta, 'max_entries': int(max_entries)}, sanitize=True, strict=False)
    return res['limits'], res['meta'], bool(res['changed'])


def _fold_absorbed_namespaces(limits: dict, meta: dict, mapping: dict) -> tuple[dict, dict, bool]:
    res = _tail_call('context_limits.fold_namespaces', {'limits': limits, 'meta': meta, 'mapping': mapping or {}}, sanitize=True, strict=False)
    return res['limits'], res['meta'], bool(res['changed'])


def _sanitize_learned_state(limits_raw: object, meta_raw: object, mapping: dict) -> tuple[dict[str, int], dict[str, dict], bool]:
    res = _tail_call('context_limits.sanitize_state', {'limits': limits_raw, 'meta': meta_raw, 'mapping': mapping or {}}, sanitize=True, strict=False)
    return res['limits'], res['meta'], bool(res['changed'])


def _persist_sanitized_state(cfg_path: str, mapping: dict) -> None:
    from lib.json_store import update_json_atomic

    def _mutate(cfg):
        cfg = cfg if isinstance(cfg, dict) else {}
        limits, meta, _ = _sanitize_learned_state(cfg.get('model_context_limits'), cfg.get('model_context_limits_meta'), mapping)
        cfg['model_context_limits'] = limits
        cfg['model_context_limits_meta'] = meta
        return cfg

    try:
        update_json_atomic(cfg_path, _mutate, default={})
    except Exception as e:
        logger.warning('[CtxLimits] failed to persist sanitized state: %s', e)


def _load() -> tuple[dict[str, int], dict[str, dict]]:
    try:
        from lib.config_dir import config_path
        cfg_path = config_path('server_config.json')
        if os.path.isfile(cfg_path):
            with open(cfg_path) as f:
                cfg = json.load(f)
            try:
                from lib.llm_dispatch.provider_face import account_namespace_map
                mapping = account_namespace_map(cfg.get('providers') or [])
            except Exception as e:
                logger.debug('[CtxLimits] namespace fold map unavailable (non-fatal): %s', e)
                mapping = {}
            cleaned, meta, changed = _sanitize_learned_state(
                cfg.get('model_context_limits'), cfg.get('model_context_limits_meta'), mapping)
            if changed:
                logger.info('[CtxLimits] repaired/folded persisted learned context-limit state')
                _persist_sanitized_state(cfg_path, mapping)
            if cleaned:
                logger.info('[CtxLimits] Loaded %d auto-learned context limits (%d metadata rows)', len(cleaned), len(meta))
            return cleaned, meta
    except Exception as e:
        logger.warning('[CtxLimits] Failed to load learned context limits: %s', e)
    return {}, {}


def _persist():
    from lib.config_dir import config_path
    from lib.json_store import update_json_atomic

    cfg_path = config_path('server_config.json')
    f = _facade()
    learned, meta, _ = _sanitize_learned_state(f._LEARNED, f._META, {})
    f._LEARNED.clear(); f._LEARNED.update(learned)
    f._META.clear(); f._META.update(meta)

    def _mutate(cfg):
        cfg = cfg if isinstance(cfg, dict) else {}
        cfg['model_context_limits'] = dict(learned)
        cfg['model_context_limits_meta'] = dict(meta)
        return cfg

    try:
        update_json_atomic(cfg_path, _mutate, default={})
    except Exception as e:
        logger.error('[CtxLimits] Failed to persist learned context limits: %s', e, exc_info=True)
