# HOT_PATH — functions in this module are called per-request.
"""lib/model_info/_capabilities.py — Per-model capability probes (pure-Rust backed)."""

from __future__ import annotations

from lib.log import get_logger
from lib.model_info._family import is_claude, is_deepseek, is_gemini
from lib.model_info._openai_gpt56 import GPT56_CONTRACT  # ensure Rust GPT-5.6 contract is loaded
from lib.tool_results import _rust_bridge as _bridge

logger = get_logger(__name__)

_EFFORT_MAPS = _bridge.call('mi_effort_maps')
_GEMINI_EFFORT_MAP: dict[str, str] = dict(_EFFORT_MAPS['gemini'])
_GPT_EFFORT_MAP: dict[str, str] = dict(_EFFORT_MAPS['gpt'])
_KIMI_K3_EFFORT_MAP: dict[str, str] = dict(_EFFORT_MAPS['kimi_k3'])
_GLM52_EFFORT_MAP: dict[str, str] = dict(_EFFORT_MAPS['glm52'])
_GLM53_EFFORT_MAP: dict[str, str] = dict(_EFFORT_MAPS['glm53'])
_MUSE_SPARK_EFFORT_MAP: dict[str, str] = dict(_EFFORT_MAPS['muse_spark'])
_GROK_EFFORT_MAP: dict[str, str] = dict(_EFFORT_MAPS['grok'])
_ = GPT56_CONTRACT


def _effort(family: str, effort, thinking_enabled: bool = True, model: str = '') -> str:
    return str(
        _bridge.call(
            'mi_reasoning_effort',
            {
                'family': family,
                'effort': str(effort) if effort is not None else None,
                'thinking_enabled': bool(thinking_enabled),
                'model': str(model or ''),
            },
        )
    )


def gemini_reasoning_effort(effort, thinking_enabled: bool = True) -> str:
    return _effort('gemini', effort, thinking_enabled)


def gpt_reasoning_effort(effort, thinking_enabled: bool = True, model: str = '') -> str:
    return _effort('gpt', effort, thinking_enabled, model)


def kimi_k3_reasoning_effort(effort, thinking_enabled: bool = True) -> str:
    return _effort('kimi_k3', effort, thinking_enabled)


def glm_reasoning_effort(effort, thinking_enabled: bool = True, model: str = '') -> str:
    return _effort('glm', effort, thinking_enabled, model)


def muse_spark_reasoning_effort(effort, thinking_enabled: bool = True) -> str:
    return _effort('muse_spark', effort, thinking_enabled)


def grok_reasoning_effort(effort, thinking_enabled: bool = True) -> str:
    return _effort('grok', effort, thinking_enabled)


def model_requires_thinking_signature_replay(model: str) -> bool:
    return is_claude(model)


def model_requires_thought_signature_on_tool_calls(model: str) -> bool:
    return is_gemini(model)


_REPLAYED_HISTORY = frozenset({'replay', 'clear_thinking_false', 'keep_all'})


def _declared_preserve_history(profile):
    reasoning = profile.get('reasoning') if isinstance(profile, dict) else None
    value = reasoning.get('preserve_history') if isinstance(reasoning, dict) else None
    return value if isinstance(value, str) else None


def _maintained_preserve_history(model: str):
    from lib.model_catalog._creator_identity import creator_family, strip_routing_decoration
    from lib.model_routing.domain import ModelRef, ModelRoutingError
    from lib.model_routing.model_defaults import current_model_defaults

    creator = creator_family(model)
    if not creator:
        return None
    try:
        ref = ModelRef.from_value({
            'creator_id': creator,
            'model_id': strip_routing_decoration(model),
        })
    except ModelRoutingError:
        return None
    found = current_model_defaults().resolve(ref)
    return _declared_preserve_history(found[0]) if found else None


def model_requires_reasoning_content_replay(model: str, inference_profile=None) -> bool:
    declared = _declared_preserve_history(inference_profile)
    if declared is None and model:
        declared = _maintained_preserve_history(model)
    if declared is not None:
        return declared in _REPLAYED_HISTORY
    return is_deepseek(model)


def model_supports_vision(model: str) -> bool:
    try:
        from lib.llm_dispatch.factory import get_dispatcher
        from lib.llm_dispatch.provider_pin import get_pinned_provider
        dispatcher = get_dispatcher()
        pinned_provider = get_pinned_provider()
        for slot in dispatcher.slots:
            if pinned_provider and slot.provider_id != pinned_provider:
                continue
            logical_model = getattr(slot, 'logical_model', '') or slot.model
            if logical_model == model or slot.model == model:
                return 'vision' in slot.capabilities
    except Exception as e:
        logger.debug('[ModelInfo] Could not check dispatcher for vision cap: %s', e)

    from lib.llm_dispatch.config import DEFAULT_SLOT_CONFIGS
    slot_cfg = DEFAULT_SLOT_CONFIGS.get(model)
    if slot_cfg:
        return 'vision' in slot_cfg.get('caps', set())

    from lib.llm_dispatch.discovery import _VISION_PAT
    if _VISION_PAT.search(model):
        return True

    logger.debug('[ModelInfo] Unknown model %s — defaulting vision=True', model)
    return True
