"""Commit translation overlays to the authoritative turn projection."""

from __future__ import annotations

import time
from typing import Any, Callable, Mapping

from lib.knowledge import _rust_bridge
from lib.llm.diagnostic_timing import timed_call, timed_stage
from lib.log import get_logger
from lib.storage.errors import StorageError
from lib.turn_lifecycle import LifecycleConflict, get_turn, update_turn_projection

logger = get_logger(__name__)
_call = _rust_bridge.call
_MAX_PROJECTION_ATTEMPTS = 6
_MAX_STORAGE_ATTEMPTS = 6
TRANSLATION_UNAVAILABLE_REASONS = frozenset({'timeout', 'no_slot'})


def _tag(key: Any) -> list[Any]:
    return ['i', key] if isinstance(key, int) and not isinstance(key, bool) else ['s', str(key)]


def _extract_referenced_segment_maps(
    projection: Mapping[str, Any],
    translations_by_round: Mapping[Any, Any] | None,
    segment_sources: Mapping[Any, Any] | None,
) -> tuple[list[list[Any]] | None, list[list[Any]] | None]:
    """Read only segment keys present in ``projection['segments']`` (lazy-view safe)."""
    segments = projection.get('segments') if translations_by_round else None
    if not isinstance(segments, list):
        return None, None
    t_out: dict[Any, Any] = {}
    s_out: dict[Any, Any] | None = {} if segment_sources is not None else None

    def _probe(key: Any) -> Any:
        if key in t_out:
            return t_out[key]
        if key in translations_by_round:
            t_out[key] = translations_by_round[key]
            return t_out[key]
        return None

    for seg in segments:
        if not isinstance(seg, dict):
            continue
        st = seg.get('type')
        key = val = None
        if st == 'thinking':
            bid = seg.get('blockId')
            if bid:
                key, val = bid, _probe(bid)
        elif st == 'text' and not seg.get('deliverable'):
            bid = seg.get('blockId')
            if bid:
                key, val = bid, _probe(bid)
            if val is None and seg.get('llmRound') is not None:
                rn = seg['llmRound']
                key, val = rn, _probe(rn)
                if val is None:
                    key, val = str(rn), _probe(str(rn))
        if (s_out is not None and isinstance(val, str) and val.strip()
                and key is not None and key not in s_out and key in segment_sources):
            s_out[key] = segment_sources[key]
    return (
        [[_tag(k), v] for k, v in t_out.items()],
        ([[_tag(k), v] for k, v in s_out.items()] if s_out is not None else None),
    )


def _is_retryable_storage_error(exc: BaseException) -> bool:
    if not isinstance(exc, StorageError):
        return False
    return bool(_call('translate_commit_retry_plan', {
        'mode': 'storage', 'retryable': bool(exc.retryable), 'code': str(exc.code or ''), 'attempt': 0,
    })['is_retryable'])


def _with_storage_retry(operation: Callable[[], Any], *, description: str) -> Any:
    for attempt in range(_MAX_STORAGE_ATTEMPTS):
        try:
            return timed_call('storage_attempt', operation)
        except StorageError as exc:
            plan = _call('translate_commit_retry_plan', {
                'mode': 'storage', 'retryable': bool(exc.retryable),
                'code': str(exc.code or ''), 'attempt': attempt,
            })
            if not plan['should_retry']:
                raise
            logger.warning('[Translate] %s storage attempt %d/%d failed (%s: %s); retrying in %.1fs',
                           description, attempt + 1, plan['max_attempts'], exc.code, exc, plan['delay'])
            timed_call('storage_backoff', time.sleep, plan['delay'])
    raise AssertionError('storage retry loop must return or raise')


def _cas_update_turn(
    conversation_id: str, turn_id: str, *, user_id: Any,
    transform: Callable[[dict[str, Any]], tuple[dict[str, Any], bool]],
    description: str, invalidation_label: str,
    require_settled: bool = False, return_turn: bool = False,
    on_committed: Callable[[dict[str, Any]], None] | None = None,
) -> dict[str, Any]:
    def _attempt() -> dict[str, Any]:
        latest_conflict: LifecycleConflict | None = None
        for attempt in range(_MAX_PROJECTION_ATTEMPTS):
            turn = get_turn(conversation_id, turn_id, user_id=user_id)
            if require_settled and turn.get('status') in {'pending', 'running', 'waiting_for_user'}:
                raise LifecycleConflict('turn_in_progress', 'Translation overlays require a settled Turn')
            projection, changed = transform(turn)
            if not changed:
                return turn if return_turn else {'turn': turn, 'conversationRevision': None}
            try:
                result = update_turn_projection(
                    conversation_id, turn_id, projection=projection,
                    expected_projection_revision=turn['projectionRevision'],
                    user_id=user_id, preserve_activity=True,
                )
            except LifecycleConflict as exc:
                if exc.code != 'stale_projection':
                    raise
                latest_conflict = exc
                plan = _call('translate_commit_retry_plan', {'mode': 'cas', 'attempt': attempt})
                if plan['should_retry']:
                    timed_call('storage_backoff', time.sleep, plan['delay'])
                continue
            try:
                from lib.conversations import notify_conv_changed
                notify_conv_changed(conversation_id, rev=result.get('conversationRevision'), user_id=user_id)
            except Exception as exc:
                logger.debug('[Translate] %s failed conv=%s turn=%s: %s', invalidation_label, conversation_id, turn_id[:8], exc)
            if on_committed is not None:
                on_committed(result)
            return result['turn'] if return_turn else result
        assert latest_conflict is not None
        raise latest_conflict

    return _with_storage_retry(_attempt, description=description)


def _stamp_segment_translations(
    projection: dict[str, Any], translations_by_round: Mapping[Any, Any] | None,
    *, segment_sources: Mapping[Any, Any] | None = None,
) -> int:
    t_entries, s_entries = _extract_referenced_segment_maps(projection, translations_by_round, segment_sources)
    if not t_entries:
        return 0
    res = _call('translate_commit_stamp_segments', {'projection': projection, 'translations': t_entries, 'sources': s_entries})
    segments = projection.get('segments')
    if isinstance(segments, list):
        for idx, translated in res['patches']:
            segments[idx]['translatedText'] = translated
    return int(res['stamped'])


def _merge_translation(
    projection: Mapping[str, Any], *, field: str | None, translated_text: str, model: str | None,
    segment_translations: Mapping[Any, Any] | None, segment_sources: Mapping[Any, Any] | None = None,
) -> tuple[dict[str, Any], bool]:
    t_entries, s_entries = _extract_referenced_segment_maps(projection, segment_translations, segment_sources)
    res = _call('translate_commit_merge', {
        'projection': dict(projection), 'field': field, 'translated_text': translated_text,
        'model': model, 'translations': t_entries, 'sources': s_entries,
    })
    if res['stamped']:
        logger.debug('[Translate] stamped %d narration segment(s)', res['stamped'])
    return res['projection'], bool(res['changed'])


@timed_stage('storage_commit')
def commit_translation_to_turn(
    conversation_id: str, turn_id: str, field: str | None, translated_text: str, *,
    user_id: Any, model: str | None = None,
    segment_translations: Mapping[Any, Any] | None = None,
    segment_sources: Mapping[Any, Any] | None = None,
) -> dict[str, Any] | None:
    if not conversation_id:
        raise ValueError('conversation_id is required')
    if not turn_id:
        raise ValueError('turn_id is required')
    if user_id in (None, ''):
        raise ValueError('user_id is required')
    if field is None and not segment_translations:
        return None
    return _cas_update_turn(
        conversation_id, turn_id, user_id=user_id, require_settled=True,
        description='translation commit', invalidation_label='invalidation publish',
        transform=lambda turn: _merge_translation(
            turn.get('projection') or {}, field=field, translated_text=translated_text,
            model=model, segment_translations=segment_translations, segment_sources=segment_sources,
        ),
        on_committed=lambda r: logger.info(
            '[Translate] committed field=%s conv=%s turn=%s revision=%s',
            field or 'segments', conversation_id, turn_id[:8], r.get('conversationRevision'),
        ),
    )


def _normalized_verdict(projection: Mapping[str, Any], mode: str) -> bool:
    from lib.turn_projection_patch import normalize_projection_document
    return bool(_call('translate_commit_verdict_predicates', {
        'mode': mode, 'projection': normalize_projection_document(projection),
    }))


def content_guard_refusal_recorded(projection: Mapping[str, Any]) -> bool:
    return _normalized_verdict(projection, 'content_guard_refusal')


def translation_unavailable_recorded(projection: Mapping[str, Any]) -> bool:
    return _normalized_verdict(projection, 'translation_unavailable')


def mark_turn_translation_failed(
    conversation_id: str, turn_id: str, *, user_id: Any, reason: str, error: str,
) -> dict[str, Any] | None:
    def _transform(turn: dict[str, Any]) -> tuple[dict[str, Any], bool]:
        p = _call('translate_commit_plan_failure', {
            'projection': dict(turn.get('projection') or {}), 'reason': reason, 'error': error, 'now_ts': int(time.time()),
        })
        return p['projection'], bool(p['changed'])

    return _cas_update_turn(
        conversation_id, turn_id, user_id=user_id, transform=_transform,
        description='translation failure mark', invalidation_label='failure-mark invalidation',
        on_committed=lambda _r: logger.warning('[Translate] recorded failure verdict conv=%s turn=%s reason=%s', conversation_id, turn_id[:8], reason),
    )


def mark_turn_translation_complete(
    conversation_id: str, turn_id: str, *, user_id: Any, reason: str = 'already_target_language',
) -> dict[str, Any] | None:
    def _transform(turn: dict[str, Any]) -> tuple[dict[str, Any], bool]:
        p = _call('translate_commit_plan_complete', {'projection': dict(turn.get('projection') or {}), 'reason': reason})
        return p['projection'], bool(p['changed'])

    return _cas_update_turn(
        conversation_id, turn_id, user_id=user_id, transform=_transform,
        description='translation mark', invalidation_label='no-op invalidation',
    )


def input_translation_verdict_recorded(projection: Mapping[str, Any]) -> bool:
    return bool(_call('translate_commit_verdict_predicates', {'mode': 'input_verdict', 'projection': dict(projection)}))


def record_input_translation_verdict(
    conversation_id: str, turn_id: str, *, authored_text: str, user_id: Any,
    translated_text: str | None = None, model: str | None = None, failure_reason: str | None = None,
) -> dict[str, Any]:
    if (translated_text is None) == (failure_reason is None):
        raise ValueError('Exactly one of translated_text or failure_reason is required')

    def _transform(turn: dict[str, Any]) -> tuple[dict[str, Any], bool]:
        p = _call('translate_commit_plan_input_verdict', {
            'projection': dict(turn.get('projection') or {}), 'authored_text': authored_text,
            'translated_text': translated_text, 'model': model, 'failure_reason': failure_reason, 'now_ts': int(time.time()),
        })
        if p['already_settled']:
            logger.info('[Translate] input verdict already settled conv=%s turn=%s', conversation_id, turn_id[:8])
            return turn.get('projection') or {}, False
        return p['projection'], True

    def _on_done(r: dict[str, Any]) -> None:
        if translated_text is not None:
            logger.info('[Translate] committed field=content conv=%s turn=%s revision=%s', conversation_id, turn_id[:8], r.get('conversationRevision'))
        else:
            logger.warning('[Translate] recorded failure verdict conv=%s turn=%s reason=%s', conversation_id, turn_id[:8], failure_reason)

    return _cas_update_turn(
        conversation_id, turn_id, user_id=user_id, transform=_transform,
        description='input translation verdict', invalidation_label='input verdict invalidation',
        return_turn=True, on_committed=_on_done,
    )


__all__ = [
    'commit_translation_to_turn', 'mark_turn_translation_complete', 'mark_turn_translation_failed',
    'input_translation_verdict_recorded', 'record_input_translation_verdict',
    '_is_retryable_storage_error', '_merge_translation', '_stamp_segment_translations',
]
