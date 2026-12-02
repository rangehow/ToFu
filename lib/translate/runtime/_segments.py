"""Segment-level translation helpers."""

from __future__ import annotations

from dataclasses import dataclass
import time
from typing import Any

from lib import translate_cache
from lib.knowledge import _rust_bridge
from lib.log import get_logger
from lib.text_lang import is_predominantly_chinese

from ..engine import _translate_freetext
from ..errors import TranslationDeadlineExhausted
from ..notranslate import _reattach_notranslate_blocks
from ..policy import translation_max_429_attempts

logger = get_logger(__name__)
_call = _rust_bridge.call

_SEGMENT_BATCH_MAX_ITEMS = 16
_SEGMENT_BATCH_MAX_CHARS = 6000
_SEGMENT_BOUNDARY_OVERHEAD_CHARS = 32
_SEGMENT_ENRICHMENT_DEADLINE_FLOOR_SECONDS = 15.0
_SEGMENT_ENRICHMENT_DEADLINE_CEILING_SECONDS = 180.0
_SEGMENT_ENRICHMENT_CHARS_PER_SECOND = 80.0


def _tag(key: Any) -> list[Any]:
    return ['i', key] if isinstance(key, int) and not isinstance(key, bool) else ['s', str(key)]


def _segment_enrichment_deadline_seconds(total_chars):
    return float(_call('translate_segment_enrichment_deadline', {'total_chars': int(total_chars)}))


class _SegmentPassBudget:
    def __init__(self, seconds):
        self.deadline_at = None if seconds is None else time.monotonic() + max(0.0, float(seconds))
        self.calls_started = self.not_dispatched = self.cut_by_deadline = 0

    def remaining(self):
        return None if self.deadline_at is None else max(0.0, self.deadline_at - time.monotonic())

    def admits_call(self, chars):
        return bool(_call('translate_segment_pass_budget_admits', {
            'remaining': self.remaining(), 'calls_started': self.calls_started, 'chars': int(chars),
        }))

    def start_call(self):
        self.calls_started += 1
        return self.remaining()


class _SegmentBatchValidationError(ValueError):
    """A provider response arrived, but damaged segment boundary markers."""


def _raise_if_aborted(abort_check) -> None:
    if abort_check is not None and abort_check():
        from lib.llm import AbortedError
        raise AbortedError('Translation segment enrichment aborted')


@dataclass(frozen=True)
class _PendingSegmentTranslation:
    key: Any
    body: str
    protected_blocks: tuple[dict, ...]


def _emit_progress(seg_map, progress_cb, log_tag):
    if progress_cb is None:
        return
    try:
        progress_cb({str(key): value for key, value in seg_map.items()})
    except Exception as exc:
        logger.debug('[Translate] segment progress_cb failed for %s: %s', log_tag, exc)


def _pending_batch_would_overflow(pending, candidate):
    return bool(_call('translate_segment_batch_would_overflow', {
        'pending_lengths': [len(item.body) for item in pending], 'candidate_len': len(candidate.body),
        'max_items': int(_SEGMENT_BATCH_MAX_ITEMS), 'max_chars': int(_SEGMENT_BATCH_MAX_CHARS),
        'overhead_chars': int(_SEGMENT_BOUNDARY_OVERHEAD_CHARS),
    }))


def _translate_singleton(entry, system_prompt, source, target, *, budget, abort_check, max_429_attempts, defer_on_shared_contention):
    try:
        translated, _usage = _translate_freetext(
            entry.body, system_prompt, source=source, target=target, abort_check=abort_check,
            overall_deadline=budget.start_call(), max_429_attempts=max_429_attempts,
            defer_on_shared_contention=defer_on_shared_contention,
        )
    except TranslationDeadlineExhausted:
        budget.cut_by_deadline += 1
        return None
    return _reattach_notranslate_blocks(str(translated or '').strip(), list(entry.protected_blocks)).strip() or None


def _translate_segment_batch(
        entries, system_prompt, source, target, *, abort_check=None,
        overall_deadline=None, max_429_attempts=None, defer_on_shared_contention=False):
    packed = _call('translate_segment_batch_pack', {
        'entries': [{'key': _tag(e.key), 'body': e.body, 'protected_blocks': list(e.protected_blocks)} for e in entries],
    })
    combined = packed['combined']
    translated, usage = _translate_freetext(
        combined, system_prompt, source=source, target=target, abort_check=abort_check,
        overall_deadline=overall_deadline, max_429_attempts=max_429_attempts,
        defer_on_shared_contention=defer_on_shared_contention,
    )
    try:
        unpacked = _call('translate_segment_batch_unpack', {
            'translated': str(translated or ''), 'boundary_markers': packed['boundary_markers'],
            'globalized': packed['globalized'],
        })
    except _SegmentBatchValidationError:
        translate_cache.remove(combined, source, target)
        raise
    for warn in unpacked['warnings']:
        logger.warning('%s', warn)
    dispatch = usage.get('_dispatch', {}) if isinstance(usage, dict) else {}
    logger.debug('[Translate] segment batch translated %d items/%d chars in one call model=%s',
                 len(entries), len(combined), dispatch.get('model') or 'unknown')
    return {pair[0][1]: pair[1] for pair in unpacked['results']}


def _translate_pending_batch(
        entries, system_prompt, source, target, log_tag, *, budget,
        abort_check=None, max_429_attempts=None, defer_on_shared_contention=False):
    if not budget.admits_call(sum(len(entry.body) for entry in entries)):
        budget.not_dispatched += len(entries)
        return {}
    if len(entries) == 1:
        restored = _translate_singleton(
            entries[0], system_prompt, source, target, budget=budget, abort_check=abort_check,
            max_429_attempts=max_429_attempts, defer_on_shared_contention=defer_on_shared_contention,
        )
        return {entries[0].key: restored} if restored else {}
    try:
        return _translate_segment_batch(
            entries, system_prompt, source, target, abort_check=abort_check,
            overall_deadline=budget.start_call(), max_429_attempts=max_429_attempts,
            defer_on_shared_contention=defer_on_shared_contention,
        )
    except _SegmentBatchValidationError as exc:
        logger.warning('[Translate] segment batch validation failed for %s; falling back to %d isolated calls: %s', log_tag, len(entries), exc)
    except TranslationDeadlineExhausted:
        budget.cut_by_deadline += len(entries)
        return {}
    except Exception as exc:
        from lib.llm import AbortedError
        if isinstance(exc, AbortedError):
            raise
        logger.warning('[Translate] optional segment batch dispatch failed for %s; skipping %d segments without isolated fan-out: %s', log_tag, len(entries), exc)
        return {}

    results = {}
    for index, entry in enumerate(entries):
        _raise_if_aborted(abort_check)
        if not budget.admits_call(len(entry.body)):
            budget.not_dispatched += len(entries) - index
            break
        try:
            restored = _translate_singleton(
                entry, system_prompt, source, target, budget=budget, abort_check=abort_check,
                max_429_attempts=max_429_attempts, defer_on_shared_contention=defer_on_shared_contention,
            )
            if restored:
                results[entry.key] = restored
        except Exception as exc:
            from lib.llm import AbortedError
            if isinstance(exc, AbortedError):
                raise
            logger.warning('[Translate] segment key=%s translate failed for %s: %s', entry.key, log_tag, exc)
    return results


def _read_turn_segments(conv_id, turn_id, *, user_id):
    try:
        from lib.turn_lifecycle import get_turn
        turn = get_turn(conv_id, turn_id, user_id=user_id)
    except Exception as e:
        logger.warning('[Translate] segment read failed conv=%s turn=%s: %s', (conv_id or '?'), (turn_id or '?')[:8], e)
        return None
    if turn.get('status') in {'pending', 'running', 'waiting_for_user'}:
        return None
    segs = (turn.get('projection') or {}).get('segments')
    return segs if isinstance(segs, list) and segs else None


def _build_segment_translation_map(conv_id, turn_id, system_prompt, source, target, *,
                                   user_id, progress_cb=None, abort_check=None, segment_sources=None):
    segs = _read_turn_segments(conv_id, turn_id, user_id=user_id)
    if not segs:
        return None
    meta = _call('translate_segment_collect_sources', {'segments': segs})
    seg_map = _translate_segments_to_map(
        segs, system_prompt, source, target, log_tag=(conv_id or '?'),
        progress_cb=progress_cb, abort_check=abort_check,
        overall_deadline=_segment_enrichment_deadline_seconds(meta['total_chars']),
        max_429_attempts=translation_max_429_attempts(), defer_on_shared_contention=True,
    )
    if segment_sources is not None and seg_map:
        collected = _call('translate_segment_collect_sources', {'segments': segs, 'seg_map_keys': [_tag(k) for k in seg_map]})
        for pair in collected['sources']:
            segment_sources[pair[0][1]] = pair[1]
    return seg_map or None


def _translate_segments_to_map(segs, system_prompt, source, target, *, log_tag='?',
                               progress_cb=None, abort_check=None, overall_deadline=None,
                               max_429_attempts=None, defer_on_shared_contention=False):
    seg_map, pending, budget = {}, [], _SegmentPassBudget(overall_deadline)

    def flush_pending():
        if not pending:
            return
        _raise_if_aborted(abort_check)
        try:
            translated = _translate_pending_batch(
                tuple(pending), system_prompt, source, target, log_tag, budget=budget,
                abort_check=abort_check, max_429_attempts=max_429_attempts,
                defer_on_shared_contention=defer_on_shared_contention,
            )
        except Exception as exc:
            from lib.llm import AbortedError
            pending.clear()
            if isinstance(exc, AbortedError):
                raise
            logger.warning('[Translate] optional segment enrichment failed for %s; keeping partial map: %s', log_tag, exc)
            return
        for entry in pending:
            if value := translated.get(entry.key):
                seg_map[entry.key] = value
                _emit_progress(seg_map, progress_cb, log_tag)
        pending.clear()

    for seg in (segs or []):
        _raise_if_aborted(abort_check)
        prep = _call('translate_segment_prepare_item', {'segment': seg})
        if not prep['eligible']:
            continue
        key, original = prep['key'][1], prep['original']
        try:
            if is_predominantly_chinese(original):
                flush_pending()
                seg_map[key] = original
                _emit_progress(seg_map, progress_cb, log_tag)
            elif not prep['has_translatable']:
                flush_pending()
                for warn in prep['warnings']:
                    logger.warning('%s', warn)
                if restored := prep['restored_protected_only']:
                    seg_map[key] = restored
                    _emit_progress(seg_map, progress_cb, log_tag)
            else:
                body, nt_blocks = prep['body'], prep['blocks']
                cached = translate_cache.get(body, source, target)
                if cached_text := (cached.get('translated') if isinstance(cached, dict) else None):
                    flush_pending()
                    if restored := _reattach_notranslate_blocks(cached_text, nt_blocks).strip():
                        seg_map[key] = restored
                        _emit_progress(seg_map, progress_cb, log_tag)
                else:
                    candidate = _PendingSegmentTranslation(key=key, body=body, protected_blocks=tuple(nt_blocks))
                    if _pending_batch_would_overflow(pending, candidate):
                        flush_pending()
                    pending.append(candidate)
        except Exception as e:
            from lib.llm import AbortedError
            if isinstance(e, AbortedError):
                raise
            logger.warning('[Translate] segment key=%s translate failed for %s: %s', key, log_tag, e)
    flush_pending()
    if skipped := budget.not_dispatched + budget.cut_by_deadline:
        logger.info('[Translate] segment enrichment budget spent for %s: %d segments skipped, not failed (%d not dispatched, %d cut at the deadline); a later pass may translate them',
                    log_tag, skipped, budget.not_dispatched, budget.cut_by_deadline)
    if seg_map:
        logger.info('[Translate] built segment translation map for %s: %d/%d segments', log_tag, len(seg_map), len(segs))
    return seg_map
