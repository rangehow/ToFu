"""Compact, replay-safe patches for v2 turn projections (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping
from typing import Any

from lib._core_lib_rust_bridge import RustRpcError, call as _rust_call
from lib.plan_contract import plan_execution_document, proposed_plan_document

PROJECTION_PATCH_VERSION = 1

_PROJECTION_IDENTITY_KEYS = frozenset({
    'turnId', 'attemptId', '_turnId', '_attemptId', '_msgId', '_taskId',
    'activeTaskId', 'role', '_turnActor', '_turnKind', '_turnLaneId',
    '_turnStatus', '_turnSettlement', '_projectionRevision', '_commandPending',
    'branches',
})


def _phelper(name: str, **args: Any) -> Any:
    return _rust_call('projection.helper', {'name': name, 'args': args}, sanitize=True, strict=False)


def _normalize_origin(projection: Mapping[str, Any]) -> dict[str, Any] | None:
    return _phelper('normalize_origin', projection=dict(projection))


def _normalize_translation(projection: Mapping[str, Any]) -> dict[str, Any] | None:
    return _phelper('normalize_translation', projection=dict(projection))


def _normalize_context(projection: Mapping[str, Any]) -> dict[str, Any] | None:
    return _phelper('normalize_context', projection=dict(projection))


def _normalize_compaction(projection: Mapping[str, Any]) -> dict[str, Any] | None:
    return _phelper('normalize_compaction', projection=dict(projection))


def _normalize_image_generation(projection: Mapping[str, Any]) -> dict[str, Any] | None:
    return _phelper('normalize_image_generation', projection=dict(projection))


def _normalize_rolled_back(value: Any) -> dict[str, Any] | None:
    return _phelper('normalize_rolled_back', value=value)


def _evicted_run(before: list[Any], after: list[Any]) -> tuple[int, int]:
    start, count = _phelper('evicted_run', before=list(before), after=list(after))
    return int(start), int(count)


def _is_json_sequence(value: Any) -> bool:
    return isinstance(value, (list, tuple))


class ProjectionPatchError(ValueError):
    """A projection patch is malformed or incompatible with its base."""


PUBLIC_PROJECTION_FIELDS = frozenset({
    'content', 'thinking', 'toolRounds', 'segments', 'usage', 'usageComplete', 'apiRounds',
    'cost',
    'lastRoundUsage', 'model', 'preset', 'providerId', 'routeSnapshot',
    'thinkingDepth',
    'modifiedFiles', 'modifiedFileList', 'modifiedFilesTruncated', 'fileChanges', 'todoState',
    'waitingOn',
    'fallbackModel', 'fallbackFrom', 'fallbackReason', 'fallbackKind',
    'translatedContent', 'originalContent', 'translation', 'timestamp',
    'images', 'attachments', 'videos', 'pdfTexts', 'convRefs', 'replyQuotes',
    '_branchLanes',
    'orchestration', 'provenance', '_inboxInjects', '_peerInjects',
    '_userSteerInjects', '_bgCommandInjects', 'backgroundCommand',
    '_stallNudges', 'origin', 'contextSnapshot',
    'compaction', 'imageGeneration', 'proposedPlan', 'planExecution', 'usageRecovery',
    'activityTimeline', 'timingTrace', 'rolledBack',
})


def _bg_limits() -> tuple[int, int]:
    from lib.conversation_sync.generated_contract import OPENAPI_SCHEMAS

    props = OPENAPI_SCHEMAS['BackgroundCommandCompletion']['properties']
    return int(props['command']['maxLength']), int(props['resultPreview']['maxLength'])


def build_turn_ctx_snapshot(task_config: Mapping[str, Any]) -> dict[str, Any] | None:
    """Derive the per-turn context note from the config an input runs with."""
    return _rust_call(
        'projection.build_turn_ctx_snapshot',
        {'task_config': dict(task_config) if isinstance(task_config, Mapping) else {}},
        sanitize=True,
        strict=False,
    )


def with_turn_context_snapshot(
    projection: Any,
    config: Mapping[str, Any] | None,
) -> Any:
    """Give an input projection the context block it lacks; a supplied one wins."""
    if not isinstance(projection, Mapping):
        return projection
    res = _rust_call(
        'projection.with_turn_context_snapshot',
        {
            'projection': dict(projection),
            'config': dict(config) if isinstance(config, Mapping) else {},
        },
        sanitize=True,
        strict=False,
    )
    return res['value'] if res.get('changed') else projection


def projection_translation_state(raw: Any) -> dict[str, Any]:
    """``content`` and ``translation`` exactly as the normalized document has them."""
    return dict(
        _rust_call(
            'projection.translation_state',
            {'raw': dict(raw) if isinstance(raw, Mapping) else raw},
            sanitize=True,
            strict=False,
        )
    )


def normalize_projection_document(raw: Any) -> dict[str, Any]:
    """Return the canonical JSON document stored in a turn projection."""
    from lib import turn_activity_timeline as _tl
    from lib import turn_trace_contract as _tc

    cmd_lim, prev_lim = _bg_limits()
    return dict(
        _rust_call(
            'projection.normalize_document',
            {
                'raw': dict(raw) if isinstance(raw, Mapping) else raw,
                'bg_command_limit': cmd_lim,
                'bg_preview_limit': prev_lim,
                'max_entries': int(_tl.ACTIVITY_TIMELINE_MAX_ENTRIES),
                'max_status_entries': int(_tc.TRACE_MAX_STATUS_ENTRIES),
            },
            sanitize=True,
            strict=False,
        )
    )


def is_text_projection_patch(patch: Any) -> bool:
    """Admit only set/append_text for the two revision-fenced text roots."""
    return bool(
        _rust_call(
            'projection.is_text_patch',
            {'patch': dict(patch) if isinstance(patch, Mapping) else patch},
            sanitize=True,
            strict=False,
        )
    )


def build_projection_patch(
    before: Mapping[str, Any] | None,
    after: Mapping[str, Any] | None,
    *,
    base_revision: int,
    target_revision: int,
) -> dict[str, Any]:
    """Return a deterministic patch from ``before`` to ``after``."""
    return dict(
        _rust_call(
            'projection.build_patch',
            {
                'before': dict(before or {}),
                'after': dict(after or {}),
                'base_revision': int(base_revision),
                'target_revision': int(target_revision),
            },
            sanitize=True,
            strict=False,
        )
    )


def apply_projection_patch(
    projection: Mapping[str, Any] | None,
    raw_patch: Mapping[str, Any],
) -> dict[str, Any]:
    """Apply one versioned patch without mutating the prior projection."""
    try:
        return dict(
            _rust_call(
                'projection.apply_patch',
                {
                    'projection': dict(projection or {}),
                    'raw_patch': dict(raw_patch) if isinstance(raw_patch, Mapping) else raw_patch,
                },
                sanitize=True,
                strict=False,
            )
        )
    except RustRpcError as exc:
        if exc.error_type == 'ProjectionPatchError':
            raise ProjectionPatchError(str(exc)) from None
        raise


__all__ = [
    "PUBLIC_PROJECTION_FIELDS",
    "PROJECTION_PATCH_VERSION",
    "ProjectionPatchError",
    "apply_projection_patch",
    "build_projection_patch",
    "build_turn_ctx_snapshot",
    "is_text_projection_patch",
    "normalize_projection_document",
    "projection_translation_state",
    "with_turn_context_snapshot",
]
