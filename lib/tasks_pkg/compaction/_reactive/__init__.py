"""Layer 3 — emergency compaction for HTTP 400/413 overflow (Rust-backed)."""

from copy import deepcopy

from lib.log import get_logger, task_log_tag
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._archive import _archive_transcript, summary_dispatch_calls
from lib.tasks_pkg.compaction._constants import (
    _cooldown_lock, _SINGLE_RESULT_HARD_CEILING_CHARS, _summary_cooldowns,
    _WIRE_BYTE_SOFT_LIMIT, _WIRE_IMAGE_KEEP_TAIL,
)
from lib.tasks_pkg.compaction._layer1 import micro_compact
from lib.tasks_pkg.compaction._layer2 import force_compact_if_needed
from lib.tasks_pkg.compaction._tokens import (
    _estimate_total_tokens, _get_context_limit, _parse_reported_token_count, _usable_context,
)
from lib.tasks_pkg.compaction._receipt import build_compaction_receipt
from lib.tasks_pkg.compaction._reactive._measure import _estimate_wire_bytes  # noqa: F401
from lib.tasks_pkg.compaction._reactive._strip import (  # noqa: F401
    _strip_images_aggressive, _truncate_largest_message,
)
from lib.tasks_pkg.compaction._reactive._headtrunc import _head_truncate  # noqa: F401

logger = get_logger(__name__)


def _task_owner(task):
    from lib.tasks_pkg.manager import task_user_id
    return task_user_id(task)


def reactive_compact(messages: list, task: dict | None = None, *, error_text: str | None = None) -> bool:
    """Emergency compaction on HTTP 400 prompt-too-long or HTTP 413 entity-too-large."""
    from lib.tasks_pkg.compaction._handoff import has_open_tool_batch
    if (task and task.get('aborted')) or has_open_tool_batch(messages):
        return False
    from lib.tasks_pkg.compaction._summary_budget import bounded_summary_task
    from lib.tasks_pkg.compaction._ownership import compaction_owner_key
    preserve_source = bounded_summary_task(task)
    conv_id = compaction_owner_key(task)
    pfx = f'[Task {task_log_tag(task.get("id", "")) if task else "?"}]'
    reported_tokens = _parse_reported_token_count(error_text or '')
    if conv_id:
        try:
            from lib.token_counter import invalidate as _uc_invalidate
            _uc_invalidate(conv_id)
        except Exception as e:
            logger.debug('[Compact] usage_cache invalidate failed: %s', e)

    wire_before = _estimate_wire_bytes(messages)
    tokens_before_snap, msgs_before_snap = _estimate_total_tokens(messages), len(messages)
    stripped_images = truncated_chars = dropped_messages = 0
    logger.warning('%s [ReactiveCompact] Emergency compaction triggered for conv=%s (reported_tokens=%s wire_bytes=%.1fMB)',
                   pfx, conv_id or '?', f'{reported_tokens:,}' if reported_tokens else '?', wire_before / 1048576)
    _pre_reason = str(_rust_bridge.call('reactive_pre_reason', {
        'reported_tokens': int(reported_tokens) if reported_tokens is not None else None,
        'wire_before': int(wire_before), 'wire_soft_limit': int(_WIRE_BYTE_SOFT_LIMIT),
    }))
    round_num = int((task.get('round_num') if task else 0) or 0)
    archive_id, summary_meta = None, {}

    def cancelled(*, adopted: bool = False) -> bool:
        if not (task and task.get('aborted')):
            return False
        if not adopted:
            from lib.tasks_pkg.compaction._archive import cancel_compaction_archive
            cancel_compaction_archive(
                archive_id, messages, task, trigger='reactive', round_num=round_num,
                tokens_before=tokens_before_snap, msgs_before=msgs_before_snap,
                summary_usage=summary_meta.get('summary_usage'),
                summary_duration_ms=summary_meta.get('summary_duration_ms', 0))
        return True

    try:
        archive_id = _archive_transcript(
            conv_id, messages, user_id=_task_owner(task), trigger='reactive', task=task, round_num=round_num,
            tokens_before=tokens_before_snap, msgs_before=msgs_before_snap, reason=_pre_reason, emit_event=True)
    except Exception as _ar_e:
        logger.warning('%s [ReactiveCompact] Pre-snapshot archive failed: %s', pfx, _ar_e, exc_info=True)
    if cancelled():
        return False

    context_limit_hint = _get_context_limit(task)
    p0 = _rust_bridge.call('reactive_phase0_decision', {
        'tokens_before': int(tokens_before_snap), 'context_limit_hint': int(context_limit_hint),
        'wire_before': int(wire_before), 'wire_soft_limit': int(_WIRE_BYTE_SOFT_LIMIT),
        'preserve_source': bool(preserve_source),
    })
    over_wire = bool(p0['overWire'])
    if p0['shouldStrip']:
        stripped, freed = _strip_images_aggressive(messages, keep_tail=_WIRE_IMAGE_KEEP_TAIL)
        stripped_images += max(0, int(stripped or 0))
        if stripped > 0:
            logger.warning('%s [ReactiveCompact] Stripped %d old images (~%d bytes freed) trigger=%s tokens=%d/%d wire_bytes=%.1fMB (target %.1fMB)',
                           pfx, stripped, freed, str(p0['trigger']), tokens_before_snap, context_limit_hint,
                           _estimate_wire_bytes(messages) / 1048576, _WIRE_BYTE_SOFT_LIMIT / 1048576)
    if cancelled():
        return False
    if not preserve_source:
        _t_idx, _t_freed = _truncate_largest_message(messages, ceiling_chars=_SINGLE_RESULT_HARD_CEILING_CHARS)
        if _t_idx >= 0:
            truncated_chars += max(0, int(_t_freed or 0))
            logger.warning('%s [ReactiveCompact] Phase 0.5 in-place truncate freed ~%d chars from message idx=%d', pfx, _t_freed, _t_idx)
    if cancelled():
        return False
    if not preserve_source:
        micro_compact(messages, conv_id=conv_id, task=task, enable_assistant_compact=True, enable_paired_assistant_compact=True)
    if cancelled():
        return False

    with _cooldown_lock:
        _summary_cooldowns.pop(conv_id, None)
    tight_budget = max(1, int(_usable_context(_get_context_limit(task)) * 0.10))
    compacted = force_compact_if_needed(
        messages, task=task, preserve_budget_tokens=tight_budget, keep_recent_pairs=2, force=True,
        _compaction_trigger='reactive', _compaction_reason=_pre_reason, _compaction_skip_archive=True,
        _compaction_archive_id=archive_id, _compaction_round=round_num, _result_meta=summary_meta)
    if cancelled(adopted=compacted):
        return False
    phase3_updated_archive = compacted and archive_id is not None

    from lib.tasks_pkg.context_composer.checklist import carry_checklist_through_compaction
    if not preserve_source:
        carry_checklist_through_compaction(messages, task)

    wire_after_phases = _estimate_wire_bytes(messages)
    need_byte_trim = not preserve_source and over_wire and wire_after_phases > _WIRE_BYTE_SOFT_LIMIT
    if not preserve_source and not compacted and not need_byte_trim:
        logger.warning('%s [ReactiveCompact] Force compact did not trigger — attempting head truncation (reported=%s)',
                       pfx, f'{reported_tokens:,}' if reported_tokens else '?')
        dropped_messages += max(0, int(_head_truncate(messages, task, reported_token_count=reported_tokens) or 0))
        compacted = compacted or dropped_messages > 0
    if need_byte_trim:
        logger.warning('%s [ReactiveCompact] Wire bytes still over limit (%.1fMB > %.1fMB) — byte-aware head truncate',
                       pfx, wire_after_phases / 1048576, _WIRE_BYTE_SOFT_LIMIT / 1048576)
        dropped_messages += max(0, int(_head_truncate(messages, task, byte_target=_WIRE_BYTE_SOFT_LIMIT) or 0))
        compacted = compacted or dropped_messages > 0

    tokens_after, wire_after = _estimate_total_tokens(messages), _estimate_wire_bytes(messages)
    if not preserve_source:
        compacted = compacted or wire_after < wire_before

    if archive_id is not None and (not phase3_updated_archive or dropped_messages > 0):
        receipt = build_compaction_receipt(
            trigger='reactive', status='completed' if compacted else 'failed',
            strategy='preserve_source' if preserve_source else 'deterministic_recovery',
            implementation='atomic_summary_recovery' if preserve_source else 'bounded_recovery_pipeline',
            mode='provider_rejection', continuation_format='none', summary_generated=False,
            summary_usage=summary_meta.get('summary_usage'), summary_duration_ms=summary_meta.get('summary_duration_ms', 0),
            summary_rejected=bool(summary_meta.get('summaryRejected')),
            summary_rejection_reason=summary_meta.get('summaryRejectionReason', ''),
            stripped_images=stripped_images, truncated_chars=truncated_chars, dropped_messages=dropped_messages,
            wire_bytes_before=wire_before, wire_bytes_after=wire_after,
            outcome_reason=(summary_meta.get('summaryFailureReason') or summary_meta.get('reason') or 'summary_not_adopted')
            if preserve_source else _pre_reason,
        )
        summary, final_archive_updated = '', False
        try:
            from lib.agent_core.store import get_conversation_store
            store = get_conversation_store()
            if phase3_updated_archive:
                archive_scope = (task or {}).get('_archiveScope', '')
                archive_conv_id = task.get('convId') if archive_scope else conv_id
                scoped = {'archive_scope': archive_scope} if archive_scope else {}
                accepted = (store.get_compaction_archive(
                    archive_conv_id, archive_id, user_id=_task_owner(task),
                    include_messages=False, include_post_messages=False, **scoped) or {}).get('archive')
                if not isinstance(accepted, dict) or not isinstance(accepted.get('receipt'), dict):
                    raise ValueError('accepted compaction metadata unavailable')
                summary = accepted.get('summary') or ''
                recovery = receipt.get('recovery', {})
                receipt = deepcopy(accepted['receipt'])
                receipt['recovery'] = recovery
            store.update_archive_summary(
                archive_id, summary, int(tokens_after), len(messages), user_id=_task_owner(task),
                receipt=receipt, archive_scope=(task or {}).get('_archiveScope', ''),
                post_messages=deepcopy(messages) if compacted else None)
        except Exception as _bf_e:
            logger.debug('%s [ReactiveCompact] archive back-fill failed: %s', pfx, _bf_e)
        else:
            final_archive_updated = True
        if task is not None and final_archive_updated:
            try:
                from lib.agent_core.events import EventType, build_event
                from lib.tasks_pkg.manager import append_event
                append_event(task, build_event(
                    EventType.COMPACTION_DONE, archiveId=str(archive_id), convId=conv_id, trigger='reactive',
                    tokensBefore=int(tokens_before_snap), tokensAfter=int(tokens_after), tokenCountKind='estimated',
                    msgsBefore=int(msgs_before_snap), msgsAfter=len(messages),
                    reductionPct=round((1 - tokens_after / max(1, tokens_before_snap)) * 100, 1),
                    roundNum=round_num, receipt=receipt,
                    summaryDispatchCalls=summary_dispatch_calls(summary_meta.get('summary_usage'))))
            except Exception as _ev_e:
                logger.debug('%s [ReactiveCompact] compaction_done emit failed: %s', pfx, _ev_e)

    logger.info('%s [ReactiveCompact] Complete — %d messages, ~%d tokens, %.1fMB wire (was %.1fMB)',
                pfx, len(messages), tokens_after, wire_after / 1048576, wire_before / 1048576)
    return compacted


__all__ = ['reactive_compact', '_estimate_wire_bytes', '_strip_images_aggressive', '_truncate_largest_message', '_head_truncate']
