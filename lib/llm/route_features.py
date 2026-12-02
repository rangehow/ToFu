"""Protocol-extension bindings for a selected route's declared capabilities (Rust-backed)."""
from __future__ import annotations

from collections.abc import Mapping

from lib.llm._rust_bridge import call as _rust_call

_FEATURE_PROTOCOLS = {
    'chat_cache_breakpoints': 'openai',
    'responses_programmatic': 'responses',
    'responses_multi_agent': 'responses',
    'responses_compaction': 'responses',
    'responses_websocket': 'responses',
    'responses_custom_tool': 'responses',
    'responses_allowed_tools': 'responses',
    'responses_prompt_cache': 'responses',
    'responses_cache_breakpoints': 'responses',
    'responses_safety_identifier': 'responses',
    'responses_reasoning_replay': 'responses',
    'responses_reasoning_summary': 'responses',
    'responses_reasoning_mode': 'responses',
    'responses_text_verbosity': 'responses',
    'responses_image_detail': 'responses',
    'anthropic_compaction': 'anthropic',
}
_GATEWAY_FEATURES = frozenset({
    'cache_affinity_mt_session_id',
    'cache_affinity_opencode_session',
})
SUBSCRIPTION_DIALECTS = {
    'codex': {
        'features': frozenset({
            'responses_reasoning_replay', 'responses_prompt_cache',
            'responses_reasoning_summary',
        }),
        'cache_profile': 'codex',
    },
}


def route_feature(profile, feature: str, *, protocol: str, oauth: str = '') -> bool | None:
    """Return a bounded declared binding; None means legacy/no profile only."""
    if profile is None:
        return None
    if not isinstance(profile, Mapping):
        return False
    dialects = {
        name: sorted(cfg.get('features', ()))
        for name, cfg in SUBSCRIPTION_DIALECTS.items()
        if isinstance(cfg, Mapping)
    }
    return _rust_call("wire_route_feature", {
        "profile": profile,
        "feature": feature,
        "protocol": protocol,
        "oauth": oauth,
        "subscription_dialects": dialects,
    })


def native_route_tool_profile(profile):
    """Narrow native tool projection only; the Rust loop has no custom wire."""
    return _rust_call("wire_native_route_tool_profile", {
        "profile": profile if isinstance(profile, Mapping) else None,
    })


def body_route_profile(body: Mapping):
    """Read the selected-route sidecar, including its rollout-era spelling."""
    return body.get('_route_inference_profile', body.get('_inference_profile'))
