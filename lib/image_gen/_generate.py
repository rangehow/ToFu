"""lib/image_gen/_generate.py — public generate_image retry orchestrator."""

import time

import requests

from lib.log import get_logger
from lib.server_boot._tail_bridge import call as _tail_call

from ._chat import _generate_chat_completions
from ._errors import _IMAGE_GEN_BASE_DEFAULT, _HttpError, _RateLimitError
from ._gemini import _generate_gemini
from ._openai import _edit_openai, _generate_openai
from ._slots import (
    _api_base_from_slot,
    _friday_base_from_slot,
    _is_friday_provider,
    _is_openai_model,
    _pick_image_slot,
)

logger = get_logger(__name__)


def generate_image(
    prompt: str,
    model: str = '',
    aspect_ratio: str = '1:1',
    resolution: str = '1K',
    history: list[dict] | None = None,
    source_images: list[dict] | None = None,
    timeout: int = 120,
    max_retries: int = 3,
    on_429: 'callable | None' = None,
    max_429_attempts: int | None = None,
    abort_check: 'callable | None' = None,
    owner_user_id: int | None = None,
    tenant_id: str | None = None,
    preferred_provider_id: str = '',
) -> dict:
    if owner_user_id is not None:
        from lib.llm_dispatch.provider_pin import provider_pin
        from lib.model_routing import (
            ModelRoutingError, ModelRoutingRepository, OwnerBoundary,
            dispose_routed_slot_group, mint_capability_slot_group,
        )
        route_group = None
        try:
            routed_model, route_group = mint_capability_slot_group(
                ModelRoutingRepository(),
                OwnerBoundary.create(owner_user_id, tenant_id),
                'image_gen',
                prefer_model=model,
                preferred_provider_id=preferred_provider_id,
                owner_tag=f'image-gen:{owner_user_id}',
            )
            with provider_pin(route_group.pin_id):
                return generate_image(
                    prompt, model=routed_model, aspect_ratio=aspect_ratio,
                    resolution=resolution, history=history,
                    source_images=source_images, timeout=timeout,
                    max_retries=max_retries, on_429=on_429,
                    max_429_attempts=max_429_attempts, abort_check=abort_check,
                )
        except ModelRoutingError as exc:
            return {'ok': False, 'error': str(exc), 'error_kind': exc.kind, 'model': model}
        finally:
            dispose_routed_slot_group(route_group)

    state = _tail_call('image_gen.retry_init', {
        'max_retries': max_retries, 'max_429_attempts': max_429_attempts,
    })

    def _abort_requested() -> bool:
        if abort_check is None:
            return False
        try:
            return bool(abort_check())
        except Exception as exc:
            logger.warning('[ImageGen] abort callback failed; continuing: %s', exc)
            return False

    def _aborted(model_name: str = '') -> dict:
        return {'ok': False, 'error': 'Image generation aborted', 'model': model_name, 'aborted': True}

    while state['hard_attempts'] <= state['max_retries']:
        if _abort_requested():
            return _aborted(model)
        api_key, slot_model, slot = _pick_image_slot(prefer_model=model)
        if slot is None:
            step = _tail_call('image_gen.retry_on_no_slot', {'state': state})
            state = step['state']
            if step['action'] == 'sleep_retry':
                if _abort_requested():
                    return _aborted(model)
                time.sleep(step['sleep_s'])
                continue
            return step['result']

        is_friday = _is_friday_provider(slot)
        plan = _tail_call('image_gen.retry_plan_route', {
            'model': model, 'slot_model': slot_model or '',
            'is_friday': is_friday, 'is_edit': bool(source_images),
            'base_url': getattr(slot, 'base_url', '') or '',
            'default_base': _IMAGE_GEN_BASE_DEFAULT,
        })
        use_model = plan['use_model']
        route = plan['route']
        slot_hdrs = slot.extra_headers if slot else None

        try:
            t0 = time.time()
            if route == 'openai_edit':
                result = _edit_openai(
                    prompt, use_model, api_key, aspect_ratio, resolution, timeout,
                    source_images=source_images, friday_base=plan['friday_base'],
                    extra_headers=slot_hdrs)
            elif route == 'openai_generate':
                result = _generate_openai(
                    prompt, use_model, api_key, aspect_ratio, resolution, timeout,
                    friday_base=plan['friday_base'], extra_headers=slot_hdrs)
            elif route == 'gemini':
                result = _generate_gemini(
                    prompt, use_model, api_key, aspect_ratio, resolution, timeout,
                    history=history, source_images=source_images,
                    friday_base=plan['friday_base'], extra_headers=slot_hdrs)
            else:
                result = _generate_chat_completions(
                    prompt, use_model, api_key, aspect_ratio, resolution, timeout,
                    history=history, source_images=source_images,
                    api_base=plan['api_base'], extra_headers=slot_hdrs)
            elapsed = time.time() - t0
            if _abort_requested():
                return _aborted(use_model)

            step = _tail_call('image_gen.retry_on_result', {
                'state': state, 'result': result, 'use_model': use_model,
                'provider_id': slot.provider_id if slot else '?',
                'aspect_ratio': aspect_ratio, 'resolution': resolution,
            })
            state = step['state']
            if step['record_success'] and slot:
                slot.record_success(elapsed * 1000)
            if step['record_error'] and slot:
                slot.record_error()
            if step['action'] == 'sleep_retry':
                if _abort_requested():
                    return _aborted(use_model)
                time.sleep(step['sleep_s'])
                continue
            return step['result']

        except _RateLimitError:
            if slot:
                slot.record_error(is_rate_limit=True)
            step = _tail_call('image_gen.retry_on_429', {'state': state, 'use_model': use_model})
            state = step['state']
            if on_429:
                try:
                    on_429(step['count'])
                except Exception as cb_e:
                    logger.debug('[ImageGen] on_429 callback error: %s', cb_e)
            if _abort_requested():
                return _aborted(use_model)
            if step['action'] == 'return':
                return step['result']
            time.sleep(step['sleep_s'])
            continue

        except _HttpError as he:
            if _abort_requested():
                return _aborted(use_model)
            step = _tail_call('image_gen.retry_on_http_error', {
                'state': state, 'status_code': he.status_code,
                'body': he.body or '', 'use_model': use_model,
            })
            state = step['state']
            if slot:
                for _ in range(step['slot_penalty']):
                    slot.record_error()
            logger.error('[ImageGen] HTTP %d model=%s (%.1fs): %s',
                         he.status_code, use_model, he.elapsed, he.body)
            if step['action'] == 'sleep_retry':
                if _abort_requested():
                    return _aborted(use_model)
                time.sleep(step['sleep_s'])
                continue
            return step['result']

        except requests.exceptions.Timeout:
            if _abort_requested():
                return _aborted(use_model)
            if slot:
                slot.record_error()
            step = _tail_call('image_gen.retry_on_exception', {
                'state': state, 'use_model': use_model, 'error': f'Timeout after {timeout}s',
            })
            state = step['state']
            if step['action'] == 'retry':
                continue
            return step['result']

        except Exception as e:
            if _abort_requested():
                return _aborted(use_model)
            if slot:
                slot.record_error()
            logger.error('[ImageGen] Error hard=%d: %s', state['hard_attempts'], e, exc_info=True)
            step = _tail_call('image_gen.retry_on_exception', {
                'state': state, 'use_model': use_model, 'error': str(e),
            })
            state = step['state']
            if step['action'] == 'retry':
                continue
            return step['result']

    return {'ok': False, 'error': state['last_error']}
