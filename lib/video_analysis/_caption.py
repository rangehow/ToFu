"""lib/video_analysis/_caption.py — the visual storyboard (vision-slot narration)."""

from __future__ import annotations

import os

from lib.error_envelope._rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.model_info import video_frame_budget

logger = get_logger(__name__)


def _empty(status: str) -> dict:
    return {'text': '', 'status': status, 'model': ''}


def storyboard_enabled() -> bool:
    return bool(_rust_call('va_parse_bool_flag', {'raw': os.environ.get('TOFU_VIDEO_STORYBOARD', '1'), 'default': True}))


def _vision_slot_models() -> list[str]:
    try:
        from lib.llm_dispatch.factory import get_dispatcher
        dispatcher = get_dispatcher()
        dispatcher.initialize()
    except Exception as e:
        logger.warning('[VideoStoryboard] dispatcher unavailable: %s', e)
        return []
    from lib.llm_dispatch.provider_pin import get_pinned_provider
    slots = [
        {'model': getattr(s, 'logical_model', '') or s.model, 'provider_id': s.provider_id,
         'has_vision': 'vision' in (getattr(s, 'capabilities', None) or set()), 'score': s.score()}
        for s in dispatcher.slots
    ]
    return _rust_call('va_rank_vision_slots', {'slots': slots, 'pinned_provider': get_pinned_provider() or ''}, sanitize=True)


def storyboard_for_frames(frames: list[dict], *, name: str = 'video', duration_s: float = 0.0,
                          owner_user_id: int | None = None, tenant_id: str | None = None) -> dict:
    if not storyboard_enabled():
        return _empty('disabled')
    if not frames:
        return _empty('no_frames')
    if owner_user_id is not None:
        import lib.model_routing as routing
        from lib.llm_dispatch.provider_pin import provider_pin
        route_group = None
        try:
            _model, route_group = routing.mint_capability_slot_group(
                routing.ModelRoutingRepository(), routing.OwnerBoundary.create(owner_user_id, tenant_id),
                'vision', owner_tag=f'video-storyboard:{owner_user_id}', max_candidates=8,
            )
            with provider_pin(route_group.pin_id):
                return storyboard_for_frames(frames, name=name, duration_s=duration_s)
        except routing.ModelRoutingError as exc:
            logger.warning('[VideoStoryboard] owner route unavailable: %s', exc)
            return _empty('no_vision_slot' if exc.kind == 'model_route_unavailable' else 'failed')
        finally:
            routing.dispose_routed_slot_group(route_group)
    models = _vision_slot_models()
    if not models:
        logger.info('[VideoStoryboard] no vision slot configured — skipping')
        return _empty('no_vision_slot')
    avg_bytes = int(_rust_call('va_storyboard_avg_bytes', {'frames': frames}, sanitize=True))
    budget = video_frame_budget(models[0], avg_frame_bytes=avg_bytes)
    plan = _rust_call('va_storyboard_plan', {'frame_count': len(frames), 'raw_budget': budget})
    if not plan['ok']:
        return _empty(plan['status'])
    texts: list[str] = []
    model = ''
    try:
        from lib.llm_dispatch import dispatch_chat
        for start, end in plan['batch_ranges']:
            blocks = _rust_call('va_storyboard_build_batch', {'frames': frames[start:end], 'name': name, 'duration_s': float(duration_s)}, sanitize=True)
            content, usage = dispatch_chat([{'role': 'user', 'content': blocks}], capability='vision', temperature=0, max_tokens=plan['output_tokens'], log_prefix='[VideoStoryboard]')
            parsed = _rust_call('va_storyboard_parse_batch', {'content': content, 'usage': usage, 'prev_model': model}, sanitize=True)
            texts.append(parsed['text'])
            model = parsed['model']
    except Exception as error:
        logger.warning('[VideoStoryboard] complete narration failed: %s', error)
        return _empty('failed')
    text = '\n\n'.join(texts)
    logger.info('[VideoStoryboard] %d frames in %d batches → %d chars via %s', len(frames), len(texts), len(text), model or '?')
    return {'text': text, 'status': 'ok', 'model': model}
