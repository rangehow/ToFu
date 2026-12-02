"""Create durable compaction archives and emit their live marker (Rust-backed)."""

from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge

logger = get_logger(__name__)

MAX_COMPACTION_ARCHIVE_DOCUMENT_BYTES = 67_108_864
MAX_COMPACTION_ARCHIVE_SUMMARY_CHARACTERS = 200_000
MAX_COMPACTION_ARCHIVE_RECEIPT_BYTES = 32_768
ARCHIVE_MESSAGES_BUDGET_BYTES = (
    MAX_COMPACTION_ARCHIVE_DOCUMENT_BYTES
    - (6 * MAX_COMPACTION_ARCHIVE_SUMMARY_CHARACTERS + 2)
    - MAX_COMPACTION_ARCHIVE_RECEIPT_BYTES
)
ARCHIVE_LIST_LIMIT = 1000


def newest_compaction_archives(store, conv_id, *, user_id, count, **scoped) -> list[dict]:
    """The ``count`` newest archive metadata rows of a conversation, newest first."""
    archives = store.list_compaction_archives(conv_id, user_id=user_id, limit=ARCHIVE_LIST_LIMIT, **scoped)
    return list(reversed(archives[-count:]))


def archive_scope_presence(store, conv_id, *, user_id, archive_scope=""):
    """Observe whether the owned scope has any archive."""
    rows = store.list_compaction_archives(conv_id, user_id=user_id, archive_scope=archive_scope, limit=1)
    if not isinstance(rows, list):
        from lib.storage.errors import StorageError
        raise StorageError('database_protocol_error', 'Malformed archive scope listing')
    return 'present' if rows else 'absent'


def summary_dispatch_calls(usage) -> list[dict]:
    """Bound observed call identities only; selection is not dispatch proof."""
    return list(_rust_bridge.call('archive_dispatch_calls', {'usage': usage})) if isinstance(usage, dict) else []


def cancel_compaction_archive(archive_id, messages: list, task: dict, *,
                              trigger: str, round_num: int, tokens_before: int,
                              msgs_before: int, summary_usage: dict | None = None,
                              summary_duration_ms: int = 0) -> None:
    """Close an already-created audit row without adopting a cancelled projection."""
    if archive_id is None:
        return
    from lib.agent_core.store import get_conversation_store
    from lib.tasks_pkg.compaction._ownership import compaction_owner_key
    from lib.tasks_pkg.compaction._receipt import build_compaction_receipt
    from lib.tasks_pkg.compaction._tokens import _estimate_total_tokens
    from lib.tasks_pkg.manager import task_user_id

    tokens_after = _estimate_total_tokens(messages)
    receipt = build_compaction_receipt(
        trigger=trigger, status='cancelled', strategy='cancelled',
        implementation='owner_cancellation', continuation_format='none',
        summary_usage=summary_usage, summary_duration_ms=summary_duration_ms,
        outcome_reason='owner_cancelled_before_adoption')
    try:
        get_conversation_store().update_archive_summary(
            archive_id, '', tokens_after, len(messages),
            user_id=task_user_id(task), archive_scope=task.get('_archiveScope', ''),
            receipt=receipt, post_messages=None)
    except Exception as exc:
        logger.debug('[Compact] cancellation archive finalization failed: %s', exc)
        return
    try:
        from lib.agent_core.events import EventType, build_event
        from lib.tasks_pkg.manager import append_event
        append_event(task, build_event(
            EventType.COMPACTION_DONE, archiveId=str(archive_id),
            convId=compaction_owner_key(task), trigger=trigger,
            tokensBefore=int(tokens_before), tokensAfter=tokens_after,
            tokenCountKind='estimated', msgsBefore=int(msgs_before),
            msgsAfter=len(messages),
            reductionPct=round((1 - tokens_after / max(1, tokens_before)) * 100, 1),
            roundNum=int(round_num), receipt=receipt,
            summaryDispatchCalls=summary_dispatch_calls(summary_usage)))
    except Exception as exc:
        logger.debug('[Compact] cancellation archive event failed: %s', exc)


def fail_compaction_archive(task, archive_id, meta, cause=None):
    """Expose an uncommitted candidate and stop without adopting lossy context."""
    from lib.agent_core.events import EventType, build_event
    from lib.tasks_pkg.manager import append_event
    from lib.tasks_pkg.compaction._receipt import build_compaction_receipt
    from lib.agent_core.storage_errors import StorageError
    receipt = build_compaction_receipt(
        trigger=meta.get('trigger') or 'window', status='failed',
        strategy='unchanged', implementation='archive_commit_failed',
        outcome_reason='compaction_archive_unavailable')
    append_event(task, build_event(
        EventType.COMPACTION_DONE, archiveId=str(archive_id or ''),
        convId=task.get('convId', ''), trigger=meta.get('trigger') or 'window',
        roundNum=int(meta.get('round_num') or 0),
        tokensBefore=int(meta.get('tokens_before') or 0),
        tokensAfter=int(meta.get('tokens_before') or 0), tokenCountKind='estimated',
        msgsBefore=int(meta.get('msgs_before') or 0),
        msgsAfter=int(meta.get('msgs_before') or 0), reductionPct=0.0, receipt=receipt))
    if isinstance(cause, StorageError):
        raise cause
    raise StorageError(
        'database_unavailable',
        'Could not save compacted context; original context retained. Retry to continue.',
        retryable=True, operation_id='compaction_archive.commit',
    ) from cause


def _human_size(byte_count: int) -> str:
    return str(_rust_bridge.call('tokens_human_size', {'byte_count': int(byte_count)}))


def _archive_boundary_notice(*, total: int, omitted: int, kept: int,
                             omitted_bytes: int, snapshot_bytes: int, budget: int) -> dict:
    return _rust_bridge.call('archive_boundary_notice', {
        'total': int(total), 'omitted': int(omitted), 'kept': int(kept),
        'omitted_bytes': int(omitted_bytes), 'snapshot_bytes': int(snapshot_bytes), 'budget': int(budget),
    })


def _bounded_archive_messages(messages: list, budget: int) -> tuple[list, dict | None]:
    """Fit one pre-compaction snapshot to the archive messages budget."""
    from lib.agent_core.storage_json import encode_json_value
    sizes = [len(encode_json_value(m)) for m in messages]
    plan = _rust_bridge.call('archive_bounded_plan', {'sizes': sizes, 'budget': int(budget)})
    if plan.get('fits'):
        return messages, None
    notice = plan['notice']
    return [notice, *messages[int(plan['start']):]], notice['_compactionArchiveBoundary']


def _archive_transcript(conv_id: str, messages: list, summary: str = '', *,
                        user_id, trigger: str = 'force', task: dict | None = None,
                        round_num: int = 0, tokens_before: int = 0, tokens_after: int = 0,
                        msgs_before: int = 0, msgs_after: int = 0, reason: str = '',
                        receipt: dict | None = None, emit_event: bool = True) -> str | None:
    """Archive the pre-compaction transcript to DB and optionally emit a compaction event."""
    import time
    from lib.agent_core.store import get_conversation_store
    from lib.tasks_pkg.compaction._receipt import pending_compaction_receipt
    from lib.tasks_pkg.compaction._ownership import compaction_owner_key

    task_id = (task.get('id', '') if task else '') or ''
    model = ''
    if task:
        try:
            model = task.get('model') or (task.get('config', {}) or {}).get('model') or ''
        except Exception as _m_e:
            logger.debug('[Compact] model extract failed: %s', _m_e)
    if task is not None:
        try:
            import copy as _copy
            task.setdefault('_compaction_archives', []).append({
                'messages': _copy.deepcopy(messages), 'trigger': trigger,
                'round_num': int(round_num or 0), 'msgs_before': int(msgs_before or len(messages)),
                'msgs_after': int(msgs_after or 0),
            })
        except Exception as _rec_e:
            logger.debug('[Compact] task-local archive record failed: %s', _rec_e)

    conv_id = compaction_owner_key(task, conv_id)
    archive_scope = (task or {}).get('_archiveScope', '')
    archive_conv_id = task.get('convId') if archive_scope else conv_id
    scoped = {'archive_scope': archive_scope} if archive_scope else {}

    failure = None
    try:
        archived, boundary = _bounded_archive_messages(messages, ARCHIVE_MESSAGES_BUDGET_BYTES)
        if boundary is not None:
            logger.warning(
                '[Compact] Transcript exceeds the archive messages budget conv=%s messages=%d bytes=%d budget=%d: archiving newest %d messages',
                conv_id if conv_id else '?', boundary['totalMessages'],
                boundary['snapshotBytes'], boundary['messagesBudgetBytes'], boundary['archivedMessages'])
        archive_id = get_conversation_store().archive_transcript(
            archive_conv_id, archived, **scoped, user_id=user_id, summary=summary,
            trigger=trigger, task_id=task_id, round_num=int(round_num or 0), model=model,
            tokens_before=int(tokens_before or 0), tokens_after=int(tokens_after or 0),
            msgs_before=int(msgs_before or len(messages)), msgs_after=int(msgs_after or 0),
            reason=reason or '', receipt=receipt if receipt is not None else pending_compaction_receipt(trigger),
        )
    except Exception as exc:
        from lib.agent_core.storage_errors import describe_storage_failure
        logger.warning('[Compact] Transcript archive failed conv=%s: %s', conv_id if conv_id else '?', describe_storage_failure(exc))
        archive_id, failure = None, exc
    if archive_id is None:
        if task and task.get('_turnId') and not task.get('aborted'):
            fail_compaction_archive(task, None, {
                'trigger': trigger, 'round_num': round_num,
                'tokens_before': tokens_before, 'msgs_before': msgs_before,
            }, failure)
        return None
    logger.info('[Compact] Transcript archived conv=%s  id=%s  trigger=%s  messages=%d  tokens=%d→%d',
                conv_id if conv_id else '?', archive_id, trigger, len(messages), int(tokens_before or 0), int(tokens_after or 0))
    try:
        from lib.tasks_pkg.compaction._constants import archive_retention
        keep = archive_retention()
        if keep and conv_id:
            get_conversation_store().prune_archives(archive_conv_id, keep, user_id=user_id, **scoped)
    except Exception as e_gc:
        logger.debug('[Compact] archive prune skipped conv=%s: %s', conv_id if conv_id else '?', e_gc)
    if emit_event and task is not None and archive_id is not None:
        try:
            from lib.agent_core.events import EventType, build_event
            from lib.tasks_pkg.manager import append_event
            append_event(task, build_event(
                EventType.COMPACTION, archiveId=archive_id, convId=conv_id, trigger=trigger,
                roundNum=int(round_num or 0), tokensBefore=int(tokens_before or 0),
                tokensAfter=int(tokens_after or 0), tokenCountKind='estimated',
                msgsBefore=int(msgs_before or 0), msgsAfter=int(msgs_after or 0),
                model=model, taskModel=model,
                **({'receipt': receipt} if receipt is not None else {}),
                reason=(reason or '')[:300], snapshotKind='pre_compaction_transcript', ts=int(time.time()),
            ))
        except Exception as e_ev:
            logger.debug('[Compact] compaction SSE emit failed: %s', e_ev)
    return archive_id
