"""lib/llm_dispatch/discovery/_capabilities.py — Model capability inference (Rust-backed)."""

from __future__ import annotations

import re

from lib.llm_dispatch import _rust_bridge as _bridge
from lib.log import get_logger

logger = get_logger(__name__)

# Exported regex constants kept for callers (`lib/model_info/_capabilities.py` imports `_VISION_PAT`).
_EMBEDDING_PAT = re.compile(r'embed', re.I)
_IMAGE_GEN_PAT = re.compile(
    r'(dall-?e|[-_]image|image[-_]|imagen|seedream|cogview|kolors'
    r'|flux[-_.]?\d|stable-diffusion|sdxl|ideogram|recraft'
    r'|(?:^|[^a-z0-9])t2i(?:$|[^a-z0-9])|text-to-image)',
    re.I,
)
_THINKING_PAT = re.compile(
    r'(think|reason|\bo[1234]-|\bo[1234]\b|ernie-x'
    r'|glm[-_]?(?:4\.[5-9]|[5-9])|qwen-?3'
    r'|deepseek-?(?:v[4-9]|flash)|kimi-k3|fable)',
    re.I,
)
_VISION_PAT = re.compile(
    r'(vision|vl\b|vlm|gpt-4[.o]|gpt-5|claude.*(opus|sonnet|haiku)'
    r'|fable|gemini(?!.*lite)|qwen.*(vl|max|plus)|ernie-5\.0'
    r'|kimi-(?:k2\.[56]|k3)|deepseek-flash|glm-5v)',
    re.I,
)
_CHEAP_HINT_PAT = re.compile(r'(mini|nano|lite|turbo|small|haiku|free)', re.I)


def task_capability(model_id: str) -> str | None:
    """The non-chat task capability a model id unmistakably names, else None."""
    return _bridge.call('discovery_task_capability', {'model_id': str(model_id or '')})


def _infer_capabilities(model_id: str, model_meta: dict | None = None) -> set:
    """Infer model capabilities from its name, metadata, and pricing tiers via Rust."""
    tiers: list[str] = []
    if model_meta is None:
        from lib.llm_dispatch.config import get_pricing_tiers
        tiers = sorted(get_pricing_tiers(model_id))
    return set(_bridge.call('discovery_infer_capabilities', {
        'model_id': str(model_id or ''),
        'model_meta': model_meta,
        'pricing_tiers': tiers,
    }))


def _infer_rpm(model_id: str, capabilities: set) -> int:
    """Guess a reasonable RPM limit from model type via Rust."""
    return int(_bridge.call('discovery_infer_rpm', {
        'model_id': str(model_id or ''),
        'capabilities': sorted(capabilities or ()),
    }))


def _infer_cost(model_id: str, capabilities: set) -> float:
    """Get blended cost per 1K tokens for dispatch priority via Rust."""
    from lib.pricing import pricing_for_model
    pricing = pricing_for_model(model_id)
    return float(_bridge.call('discovery_infer_cost', {
        'model_id': str(model_id or ''),
        'capabilities': sorted(capabilities or ()),
        'pricing_input': pricing.get('input') if pricing else None,
        'pricing_output': pricing.get('output') if pricing else None,
    }))
