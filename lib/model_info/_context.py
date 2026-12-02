"""Structured, static context-window knowledge for model ids (pure-Rust backed)."""

from __future__ import annotations

from dataclasses import dataclass

from lib.log import get_logger
from lib.model_info._openai_gpt56 import GPT56_CONTRACT  # ensure contract loaded
from lib.tool_results import _rust_bridge as _bridge

logger = get_logger(__name__)
_ = GPT56_CONTRACT


@dataclass(frozen=True)
class ContextProfile:
    window: int | None
    source: str
    exact: bool

    def as_dict(self) -> dict:
        return {'window': self.window, 'source': self.source, 'exact': self.exact}


def context_profile(model: str, provider_id: str = '') -> dict:
    raw = model or ''
    if not raw:
        return {'window': None, 'source': 'unknown', 'exact': False}
    try:
        from lib.model_registration import registered_context_profile
        registered = registered_context_profile(raw, provider_id)
    except Exception as exc:
        logger.debug('[ModelContext] registration lookup failed: %s', exc)
        registered = None
    if registered is not None:
        return registered
    return dict(_bridge.call('mi_static_context_profile', {'model': raw}))


def resolved_context_profile(model: str, provider_id: str = '') -> dict:
    profile = context_profile(model, provider_id)
    try:
        from lib.context_limits import (
            lookup_learned_context_limit,
            resolve_learned_context_limit,
        )
        learned = lookup_learned_context_limit(provider_id, model)
    except Exception as exc:
        logger.debug('[ModelContext] learned lookup failed: %s', exc)
        learned = None
    if learned is None:
        return profile
    if profile.get('window') is None:
        return {
            'window': int(learned),
            'source': 'learned:%s' % (provider_id or 'model'),
            'exact': False,
        }
    composed = resolve_learned_context_limit(
        provider_id, model, int(profile['window'])
    )
    if composed == int(profile['window']):
        return profile
    return {
        'window': int(composed),
        'source': 'learned:%s' % (provider_id or 'model'),
        'exact': False,
    }


__all__ = ['ContextProfile', 'context_profile', 'resolved_context_profile']
