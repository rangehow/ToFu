"""lib/image_gen/_slots.py — dispatch-slot selection and provider routing."""

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

from ._errors import _IMAGE_GEN_BASE_DEFAULT

logger = get_logger(__name__)

_POLL_INTERVAL = 3
_POLL_MAX_WAIT = 180


def _size_for_openai(model: str, aspect_ratio: str, resolution: str) -> str:
    return _tail_call('image_gen.size_for_openai', {
        'model': model or '',
        'aspect_ratio': aspect_ratio or '',
        'resolution': resolution or '',
    })


def _is_friday_provider(slot) -> bool:
    if slot and slot.base_url:
        from lib.provider.gateway_profiles import gateway_trait
        return gateway_trait('image_generation_api', base_url=slot.base_url) == 'friday_async'
    return False


def _friday_base_from_slot(slot) -> str:
    return _tail_call('image_gen.friday_base_from_url', {
        'base_url': (slot.base_url or '') if slot else '',
        'default_base': _IMAGE_GEN_BASE_DEFAULT,
    })


def _api_base_from_slot(slot) -> str:
    return _tail_call('image_gen.api_base_from_url', {
        'base_url': (slot.base_url or '') if slot else '',
        'default_base': _IMAGE_GEN_BASE_DEFAULT,
    })


def _pick_image_slot(prefer_model: str = ''):
    try:
        from lib.llm_dispatch import get_dispatcher
        slot = get_dispatcher().pick_and_reserve(
            capability='image_gen',
            prefer_model=prefer_model or None,
        )
        if slot:
            return slot.api_key, slot.model, slot
    except Exception as e:
        logger.warning('[ImageGen] Dispatch pick failed: %s', e)
    return None, None, None


def _is_openai_model(model: str) -> bool:
    return _tail_call('image_gen.is_openai_model', {'model': model or ''})
