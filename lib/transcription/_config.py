"""lib/transcription/_config.py — env-driven caps, capability constants, slots."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.model_info.capability_taxonomy import (
    CAPABILITY_SEMANTICS as _CAP_SEMANTICS,
    CHAT_EXCLUDED_CAPS as _CHAT_EXCLUDED_CAPS,
)
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

TRANSCRIPTION_CAP = 'transcription'
AUDIO_CHAT_CAP = 'audio_chat'
TRANSCRIPTION_CAPS = frozenset({TRANSCRIPTION_CAP, AUDIO_CHAT_CAP})

assert TRANSCRIPTION_CAP in _CHAT_EXCLUDED_CAPS, (
    'TRANSCRIPTION_CAP must be in CHAT_EXCLUDED_CAPS (frontend picker filter)'
)
assert _CAP_SEMANTICS.get(AUDIO_CHAT_CAP, {}).get('in_chat_picker') is True, (
    'AUDIO_CHAT_CAP must remain chat-picker-visible in capability_taxonomy'
)


def _limit(kind: str, env_key: str):
    return _tail_call('transcription.resolve_limit', {
        'kind': kind, 'raw': os.environ.get(env_key, ''),
    })


def audio_byte_cap() -> int:
    return int(_limit('audio_byte_cap', 'TOFU_AUDIO_MAX_BYTES'))


def max_audio_duration_s() -> float:
    return float(_limit('max_audio_duration_s', 'TOFU_AUDIO_MAX_DURATION_S'))


def inline_audio_byte_cap() -> int:
    return int(_limit('inline_audio_byte_cap', 'TOFU_INLINE_AUDIO_MAX_BYTES'))


def silence_rms_floor() -> float:
    return float(_limit('silence_rms_floor', 'TOFU_AUDIO_SILENCE_RMS'))


def silence_peak_floor() -> float:
    return float(_limit('silence_peak_floor', 'TOFU_AUDIO_SILENCE_PEAK'))


def max_chars_per_second() -> float:
    return float(_limit('max_chars_per_second', 'TOFU_AUDIO_MAX_CPS'))


def correction_enabled() -> bool:
    return bool(_limit('correction_enabled', 'TOFU_ASR_CORRECTION'))


def _transcription_slots() -> list:
    try:
        from lib.llm_dispatch.factory import get_dispatcher
        dispatcher = get_dispatcher()
        dispatcher.initialize()
    except Exception as e:
        logger.warning('[STT] dispatcher unavailable: %s', e)
        return []
    from lib.llm_dispatch.provider_pin import get_pinned_provider
    pinned_provider = get_pinned_provider() or ''
    raw_slots = list(dispatcher.slots)
    indices = _tail_call('transcription.filter_sort_slots', {
        'pinned_provider': pinned_provider,
        'slots': [
            {
                'capabilities': list(s.capabilities or ()),
                'oauth': bool(s.oauth),
                'provider_id': s.provider_id or '',
                'score': float(s.score()),
            }
            for s in raw_slots
        ],
    })
    return [raw_slots[i] for i in indices]


def _slot_audio_mode(slot) -> str:
    return _tail_call('transcription.slot_audio_mode', {
        'capabilities': list(slot.capabilities or ()),
    })


def _owner_transcription_models(owner_user_id: int,
                                tenant_id: str | None = None) -> list[dict]:
    from lib.model_routing import (
        ModelRoutingRepository, OPENAI_CHAT_COMPATIBLE_PROTOCOLS,
        OPENAI_COMPATIBLE_PROTOCOLS, OwnerBoundary, list_capability_route_groups,
    )
    route_groups = list_capability_route_groups(
        ModelRoutingRepository(),
        OwnerBoundary.create(owner_user_id, tenant_id),
        {
            TRANSCRIPTION_CAP: OPENAI_COMPATIBLE_PROTOCOLS,
            AUDIO_CHAT_CAP: OPENAI_CHAT_COMPATIBLE_PROTOCOLS,
        },
    )
    rows = []
    for capability, mode in ((TRANSCRIPTION_CAP, 'endpoint'), (AUDIO_CHAT_CAP, 'chat')):
        for route in route_groups[capability]:
            rows.append({
                'model': route.model_id,
                'provider_id': route.provider_id,
                'mode': mode,
                'dedupe_key': route.offering_id,
            })
    return _tail_call('transcription.dedupe_models', {'rows': rows})


def transcription_available(*, owner_user_id: int | None = None,
                            tenant_id: str | None = None) -> bool:
    if owner_user_id is not None:
        return bool(_owner_transcription_models(owner_user_id, tenant_id))
    from lib import transcription as _facade
    return bool(_facade._transcription_slots())


def list_transcription_models(*, owner_user_id: int | None = None,
                              tenant_id: str | None = None) -> list[dict]:
    if owner_user_id is not None:
        return _owner_transcription_models(owner_user_id, tenant_id)
    from lib import transcription as _facade
    rows = [
        {
            'model': getattr(s, 'logical_model', '') or s.model,
            'provider_id': getattr(s, 'routing_provider_id', '') or s.provider_id or 'default',
            'mode': _facade._slot_audio_mode(s),
        }
        for s in _facade._transcription_slots()
    ]
    return _tail_call('transcription.dedupe_models', {'rows': rows})
