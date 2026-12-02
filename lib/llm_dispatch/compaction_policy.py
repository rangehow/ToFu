"""Legacy native-compaction dialect capability facts (Rust-backed)."""

from __future__ import annotations

from lib.llm_dispatch import _rust_bridge as _bridge

OPENAI_RESPONSES_COMPACTION = 'openai_responses'
ANTHROPIC_MESSAGES_COMPACTION = 'anthropic_messages'


def _is_official_anthropic_api(base_url: str) -> bool:
    return str(_bridge.call('url_hostname', {'url': str(base_url or '')})) == 'api.anthropic.com'


def _supports_anthropic_compaction_model(model: str) -> bool:
    return bool(_bridge.call('compaction_native_mode', {
        'protocol': 'anthropic',
        'model': str(model or ''),
        'base_url': 'https://api.anthropic.com',
    }))


def native_compaction_mode_for_route(
    *,
    protocol: str,
    model: str,
    responses_profile: str = '',
    base_url: str = '',
    oauth: str = '',
    inference_profile=None,
) -> str:
    """Return the native compaction dialect for one concrete wire route."""
    wire = str(protocol or 'openai').strip().lower()
    oauth_kind = str(oauth or '').strip().lower()

    if inference_profile is not None:
        from lib.llm.route_features import route_feature
        if route_feature(inference_profile, 'responses_compaction',
                         protocol=wire, oauth=oauth_kind):
            return OPENAI_RESPONSES_COMPACTION
        if route_feature(inference_profile, 'anthropic_compaction',
                         protocol=wire, oauth=oauth_kind):
            return ANTHROPIC_MESSAGES_COMPACTION
        return ''

    is_official_gpt56 = False
    if wire == 'responses' and not oauth_kind:
        from lib.model_info._openai_gpt56 import is_official_gpt56_model
        is_official_gpt56 = bool(is_official_gpt56_model(str(model or '').lower()))

    return str(_bridge.call('compaction_native_mode', {
        'protocol': wire,
        'model': str(model or ''),
        'responses_profile': str(responses_profile or ''),
        'base_url': str(base_url or ''),
        'oauth': oauth_kind,
        'is_official_gpt56': is_official_gpt56,
    }))


__all__ = [
    'ANTHROPIC_MESSAGES_COMPACTION',
    'OPENAI_RESPONSES_COMPACTION',
    'native_compaction_mode_for_route',
]
