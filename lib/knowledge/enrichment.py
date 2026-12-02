"""Consent-gated background descriptions for visual knowledge evidence."""

from __future__ import annotations

import base64
import threading
import uuid

from lib.log import get_logger

from . import _rust_bridge
from .assets import model_ready_image
from .enrichment_lane import OwnerFairEnrichmentLane
from .resource_policy import (
    knowledge_enrichment_worker_idle_seconds,
    knowledge_enrichment_workers,
)

logger = get_logger(__name__)


def _vision_models(owner_user_id: int | None = None) -> list[str]:
    """List runnable vision models without crossing an owner boundary."""
    if owner_user_id is not None:
        from lib.model_routing import (
            ModelRoutingRepository,
            OwnerBoundary,
            list_capability_routes,
        )
        routes = list_capability_routes(
            ModelRoutingRepository(), OwnerBoundary.create(owner_user_id), 'vision')
        return [route.model_id for route in routes]
    try:
        from lib.video_analysis._caption import _vision_slot_models
        return _vision_slot_models()
    except Exception as exc:
        logger.warning('[KnowledgeVision] model discovery failed: %s', exc)
        return []


def _describe(raw: bytes, mime_type: str, row: dict, *,
              owner_user_id: int | None = None) -> tuple[str, str]:
    if owner_user_id is not None:
        import lib.model_routing as routing
        from lib.llm_dispatch.provider_pin import provider_pin

        route_group = None
        try:
            _model, route_group = routing.mint_capability_slot_group(
                routing.ModelRoutingRepository(),
                routing.OwnerBoundary.create(owner_user_id),
                'vision',
                owner_tag=f'knowledge-vision:{owner_user_id}',
                max_candidates=8,
            )
            with provider_pin(route_group.pin_id):
                return _describe(raw, mime_type, row)
        finally:
            routing.dispose_routed_slot_group(route_group)

    prepared, prepared_mime = model_ready_image(raw, mime_type)
    data_url = (
        f'data:{prepared_mime};base64,'
        + base64.b64encode(prepared).decode('ascii'))
    prompt = _rust_bridge.call(
        'knowledge_enrichment_vision_prompt', {'page': int(row.get('page') or 0)})
    from lib.llm_dispatch import dispatch_stream
    from lib.llm.stream_result import require_verified_provider_stream_result
    chunks: list[str] = []
    stream_result = require_verified_provider_stream_result(dispatch_stream(
        [{'role': 'user', 'content': [
            {'type': 'image_url', 'image_url': {'url': data_url}},
            {'type': 'text', 'text': prompt},
        ]}],
        capability='vision', temperature=0, max_tokens=2200,
        log_prefix='[KnowledgeVision]', on_content=chunks.append),
        context='knowledge vision enrichment')
    parsed = _rust_bridge.call(
        'knowledge_enrichment_parse_stream_result',
        {'message': stream_result.message, 'chunks': chunks, 'usage': stream_result.usage},
        sanitize=True, nonjson_as_null=True)
    return parsed['description'], parsed['model']


def _run(user_id: int, stop_event: threading.Event) -> bool:
    """Process at most one durable asset and report whether to poll again."""
    from . import store
    from .repository import KnowledgeRepository

    repository = KnowledgeRepository(user_id)
    worker_intent_id = uuid.uuid4().hex
    if not store.visual_enrichment_enabled(user_id=user_id):
        return False
    if not _vision_models(user_id):
        repository.mark_pending_assets_no_vision(
            command_id=f'knowledge.assets.no_vision:{user_id}:{worker_intent_id}')
        logger.info('[KnowledgeVision] no configured vision slot; work deferred')
        return False
    if stop_event.is_set():
        return False
    row = repository.claim_pending_asset(
        command_id=f'knowledge.asset.claim:{user_id}:{worker_intent_id}')
    if row is None:
        return False
    asset_id = str(row['id'])

    def _update(mode: str, **extra) -> None:
        spec = _rust_bridge.call('knowledge_enrichment_build_asset_update', {
            'mode': mode, 'user_id': user_id, 'asset_id': asset_id,
            'worker_intent_id': worker_intent_id, **extra,
        }, sanitize=True, nonjson_as_null=True)
        repository.update_asset(
            asset_id, command_id=spec['command_id'], updates=spec['updates'],
            chunk_content=spec.get('chunk_content'),
            chunk_search_text=spec.get('chunk_search_text'))

    loaded = store.read_asset(asset_id, user_id=user_id)
    if loaded is None:
        _update('missing')
        return not stop_event.is_set()
    _, raw = loaded
    try:
        description, model = _describe(
            raw, str(row.get('mime_type') or ''), row, owner_user_id=user_id)
        _update('ready', row=row, description=description, model=model)
        logger.info('[KnowledgeVision] enriched asset %s via %s', asset_id, model or '?')
    except Exception as exc:
        logger.warning('[KnowledgeVision] asset %s failed: %s', asset_id, exc)
        _update('failed', error=str(exc))
    return not stop_event.is_set() and store.visual_enrichment_enabled(user_id=user_id)


_KNOWLEDGE_ENRICHMENT_WORKERS = knowledge_enrichment_workers()
_enrichment_lane = OwnerFairEnrichmentLane(
    max_workers=_KNOWLEDGE_ENRICHMENT_WORKERS,
    owner_capacity=0,
    idle_seconds=knowledge_enrichment_worker_idle_seconds(),
    processor=_run,
)


def start_visual_enrichment(*, user_id: int) -> bool:
    """Admit one owner to the shared demand-driven visual-enrichment lane."""
    from . import store
    from lib.identity import require_user_id

    owner_user_id = require_user_id(user_id, context='knowledge enrichment owner')
    if not store.visual_enrichment_enabled(user_id=owner_user_id):
        return False
    return _enrichment_lane.schedule(owner_user_id)


def resume_visual_enrichment(*, principal) -> int:
    """Resume every corpus whose owner has durably opted into vision work."""
    from .repository import visual_enrichment_owner_ids

    resumed = 0
    after_user_id = 0
    while True:
        owners = visual_enrichment_owner_ids(
            principal=principal, limit=512, after_user_id=after_user_id)
        if not owners:
            return resumed
        checked = _rust_bridge.call('knowledge_enrichment_validate_owner_page', {
            'owners': owners, 'after_user_id': after_user_id,
        })
        for owner_user_id in owners:
            resumed += bool(start_visual_enrichment(user_id=owner_user_id))
        after_user_id = int(checked['next_cursor'])


def stop_visual_enrichment(
    timeout: float = 2.0, *, user_id: int | None = None,
) -> bool:
    """Stop one owner's worker, or every worker during process shutdown."""
    return _enrichment_lane.stop(owner_user_id=user_id, timeout=timeout)


def knowledge_enrichment_snapshot() -> dict[str, int | float | bool]:
    """Expose low-cardinality resource evidence for diagnostics and tests."""
    return _enrichment_lane.snapshot()


__all__ = [
    'knowledge_enrichment_snapshot',
    'resume_visual_enrichment',
    'start_visual_enrichment',
    'stop_visual_enrichment',
]
