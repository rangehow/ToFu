"""lib/tts/_config.py — capability constant, slot selection, deployment config."""

from __future__ import annotations

import os

from lib.log import get_logger
from lib.model_info.capability_taxonomy import (
    CAPABILITY_SEMANTICS as _CAP_SEMANTICS,
    CHAT_EXCLUDED_CAPS as _CHAT_EXCLUDED_CAPS,
)
from lib.server_boot._tail_bridge import call as _tail_call

logger = get_logger(__name__)

TTS_CAP = 'tts'

assert TTS_CAP in _CHAT_EXCLUDED_CAPS, (
    'TTS_CAP must be in CHAT_EXCLUDED_CAPS (frontend picker filter)'
)
assert _CAP_SEMANTICS.get(TTS_CAP, {}).get('endpoint') == 'audio_speech', (
    "CAPABILITY_SEMANTICS['tts'].endpoint must stay 'audio_speech'"
)


def _load_tts_config() -> dict:
    try:
        from lib.config_dir import config_path as _config_path
        from lib.json_store import read_json
        cfg = read_json(_config_path('tts.json'))
        if isinstance(cfg, dict):
            return cfg
    except Exception as e:
        logger.debug('[TTS] tts.json unreadable, using defaults: %s', e)
    return {}


def _cfg() -> dict:
    from lib import tts as _facade
    return _facade._load_tts_config()


def default_voice() -> str:
    return str(_tail_call('tts.resolve_config', {'cfg': _cfg(), 'field': 'voice'}, sanitize=True))


def default_format() -> str:
    return str(_tail_call('tts.resolve_config', {'cfg': _cfg(), 'field': 'format'}, sanitize=True))


def default_speed() -> float:
    return float(_tail_call('tts.resolve_config', {'cfg': _cfg(), 'field': 'speed'}, sanitize=True))


def max_input_chars() -> int:
    return int(_tail_call('tts.resolve_config', {
        'cfg': _cfg(),
        'field': 'max_input_chars',
        'env_max': os.environ.get('TOFU_TTS_MAX_INPUT_CHARS', ''),
    }, sanitize=True))


def _tts_slots() -> list:
    try:
        from lib.llm_dispatch.factory import get_dispatcher
        dispatcher = get_dispatcher()
        dispatcher.initialize()
    except Exception as e:
        logger.warning('[TTS] dispatcher unavailable: %s', e)
        return []
    from lib.llm_dispatch.provider_pin import get_pinned_provider
    pinned_provider = get_pinned_provider() or ''
    raw_slots = list(dispatcher.slots)
    indices = _tail_call('tts.filter_sort_slots', {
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


def _owner_tts_routes(owner_user_id: int, tenant_id: str | None = None) -> list:
    from lib.model_routing import (
        ModelRoutingRepository, OPENAI_COMPATIBLE_PROTOCOLS,
        OwnerBoundary, list_capability_routes,
    )
    return list_capability_routes(
        ModelRoutingRepository(),
        OwnerBoundary.create(owner_user_id, tenant_id),
        TTS_CAP,
        required_protocols=OPENAI_COMPATIBLE_PROTOCOLS,
    )


def tts_available(*, owner_user_id: int | None = None,
                  tenant_id: str | None = None) -> bool:
    if owner_user_id is not None:
        return bool(_owner_tts_routes(owner_user_id, tenant_id))
    from lib import tts as _facade
    return bool(_facade._tts_slots())


def list_tts_models(*, owner_user_id: int | None = None,
                    tenant_id: str | None = None) -> list[dict]:
    if owner_user_id is not None:
        return [
            {'model': route.model_id, 'provider_id': route.provider_id}
            for route in _owner_tts_routes(owner_user_id, tenant_id)
        ]
    from lib import tts as _facade
    rows = [
        {
            'model': getattr(s, 'logical_model', '') or s.model,
            'provider_id': getattr(s, 'routing_provider_id', '') or s.provider_id or 'default',
        }
        for s in _facade._tts_slots()
    ]
    return _tail_call('tts.dedupe_models', {'rows': rows})
