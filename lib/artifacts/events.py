"""SSE event emission for artifact lifecycle (metadata-only payloads)."""

from __future__ import annotations

from typing import Any

from lib.error_envelope._rust_bridge import call as _call
from lib.log import get_logger

logger = get_logger(__name__)


def _build_event(artifact_meta: dict) -> dict:
    from lib.agent_core.events import EventType, build_event
    return build_event(EventType.ARTIFACT, **_call('art_event_fields', {'artifact_meta': artifact_meta}, sanitize=True))


def emit_artifact_event(task: Any, artifact_meta: dict) -> None:
    if not artifact_meta or not artifact_meta.get('id'):
        logger.debug('[Artifacts] emit_artifact_event: empty meta, skipping')
        return
    if task is None:
        logger.debug('[Artifacts] emit_artifact_event: no task, skipping (id=%s)', artifact_meta['id'][:8])
        return
    payload = _build_event(artifact_meta)
    try:
        from lib.tasks_pkg.manager import append_event
        append_event(task, payload)
    except Exception as exc:
        logger.warning('[Artifacts] emit_artifact_event failed for id=%s: %s',
                       artifact_meta['id'][:8], exc, exc_info=True)
