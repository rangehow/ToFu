"""Reuse an interrupted Turn's persisted working view on Continue.

The owner-scoped compaction archive is the only persisted snapshot. It holds
accepted compactions and, for every root Turn that does not complete, the
suspended working view rewound to its last protocol-valid boundary
(``preserve_suspended_working_view``). Turn history remains authoritative.
Policy/history/tool-prefix mismatch, missing archives, unreproducible media,
unconsumed inbox carriers and cancellation fall back to full canonical replay.
Each resume reports its outcome so the Turn timeline can mark earlier
compactions it did not reuse (``report_compaction_resume``).
"""
from __future__ import annotations

from contextlib import nullcontext
from copy import deepcopy
import hashlib
import json
import time

from lib.conversation_sync.model_context_limits import (
    MAX_ENTRY_BYTES, MAX_RESUME_ARCHIVE_CANDIDATES, json_within_bytes,
)
from lib.log import get_logger
from lib.tasks_pkg.compaction import _rust_bridge
from lib.tasks_pkg.compaction._archive import newest_compaction_archives
from lib.tasks_pkg.inbox_delivery import UNVERIFIED_INBOX_DELIVERY
from lib.tasks_pkg.model_replay import policy_witness
from lib.tasks_pkg.conv_message_builder._toolcalls import _reconstruct_tool_call_messages

logger = get_logger(__name__)
# Receipt implementation of a suspended-working-view checkpoint, derived from an
# accepted compaction or standing alone; never a compaction event itself.
CHECKPOINT_IMPLEMENTATION = 'suspended_working_context'


def _digest(value):
    return str(
        _rust_bridge.call('resume_canonical_digest', {'value': value}, strict_json=True)
    )


def _history_digest(config):
    if not isinstance(config, dict):
        return None
    proof = config.get('_modelReplayHistoryProof')
    base = config.get('_modelReplayBase')
    if not isinstance(proof, dict) and not isinstance(base, list):
        return None
    return _rust_bridge.call(
        'resume_history_digest',
        {
            'config': {
                **({'_modelReplayHistoryProof': proof} if isinstance(proof, dict) else {}),
                **({'_modelReplayBase': base} if isinstance(base, list) else {}),
            }
        },
        strict_json=True,
    )


def resume_background_digest(receipts):
    """Guard authoritative late background deliveries outside the tool prefix."""
    return _digest(receipts or [])


def resume_execution_digest(content, thinking):
    """Bind suspended prose to the source Turn's canonical text lanes."""
    return _digest({'content': content or '', 'thinking': thinking or ''})


def compaction_resume_witness(task, *, rounds=None, round_count=None):
    """Describe the exact source prefix at a complete boundary of the view.

    ``round_count`` names how many of ``rounds`` the view already contains;
    a rewound suspension omits the unfinished batch and every round after it.

    Consumed steers stay in the witnessed view: the Turn keeps only their
    display preview, so a canonical rebuild would lose them. A carrier the
    provider has not consumed is salvaged to the queue or redelivered from its
    durable row, so restoring it would deliver it twice.
    """
    if (not isinstance(task, dict) or task.get('aborted') or not task.get('_turnId')
            or task.get(UNVERIFIED_INBOX_DELIVERY) or task.get('_turnVisibleRunTurnIds')):
        return None
    config = task.get('config') or {}
    if any(config.get(key) for key in ('flowId', 'flowBuiltin', 'flowDefinition')):
        return None
    history = _history_digest(config)
    if history is None:
        return None
    if rounds is None:
        from lib.tasks_pkg.manager._persist import _merge_tool_rounds
        rounds = _merge_tool_rounds(task)
    count = len(rounds) if round_count is None else round_count
    # Media needs no witness field: restore proves each retained image against
    # current authority before the snapshot can replace fresh history.
    return {'version': 1, 'turnId': task['_turnId'],
            'policyDigest': policy_witness(config), 'historyDigest': history,
            'backgroundDigest': resume_background_digest(task.get('_bgCommandInjects')),
            'toolRoundCount': count,
            'toolPrefixDigest': _digest(
                _reconstruct_tool_call_messages(list(rounds[:count])) or [])}


def _is_compaction_receipt(receipt):
    """A standalone checkpoint carries no summary; everything else compacted."""
    return 'summary' in receipt or receipt.get('implementation') != CHECKPOINT_IMPLEMENTATION


def _witness_mismatch(witness, receipt, config, rounds, history):
    """Name the first fresh source this Turn's archive no longer matches."""
    count = witness.get('toolRoundCount') if isinstance(witness, dict) else None
    actual_prefix_digest = (
        _digest(_reconstruct_tool_call_messages(list(rounds[:count])) or [])
        if type(count) is int and 0 <= count <= len(rounds)
        else None
    )
    return _rust_bridge.call(
        'resume_witness_mismatch',
        {
            'witness': witness,
            'receipt': receipt,
            'policy_digest': policy_witness(config),
            'history_digest': history,
            'expected_bg_digest': config.get(
                '_resumeBackgroundDigest', resume_background_digest([])
            ),
            'expected_exec_digest': config.get('_resumeExecutionDigest'),
            'rounds_len': len(rounds),
            'actual_tool_prefix_digest': actual_prefix_digest,
        },
    )


def restore_compacted_resume(task, config, rounds, *, fresh_messages=(), current_messages=()):
    """Return detached archived context plus uncovered rounds, or None.

    At most eight metadata entries and one accepted bounded post snapshot are
    used. Every read passes the authenticated owner to the selected repository.
    The caller keeps the full rounds for display/accounting and side-effect
    recovery; only the model projection is replaced. Captured image bytes in
    the snapshot must be reproducible from ``current_messages`` (the fresh
    authoritative projection) or from their recorded sources. The outcome is
    kept in ``task['_compactionResumeOutcome']`` for the resume report.
    """
    projected, reason, archive = _restore_compacted_resume(
        task, config, rounds, fresh_messages, current_messages)
    task['_compactionResumeOutcome'] = {'reason': reason, 'archiveId': archive}
    return projected


def validated_archive_post_messages(item, expected_receipt):
    """Validate a hydrated archive against the receipt used to select it."""
    from lib.conversation_sync.model_context_limits import MAX_MESSAGES

    if not isinstance(item, dict) or not expected_receipt:
        return None
    post = item.get('postMessages')
    if not isinstance(post, list) or not 0 < len(post) <= MAX_MESSAGES or not json_within_bytes(post, MAX_ENTRY_BYTES):
        return None
    ok = _rust_bridge.call(
        'resume_validate_post_messages',
        {
            'item': item,
            'expected_receipt': expected_receipt,
            'max_messages': int(MAX_MESSAGES),
            'max_entry_bytes': int(MAX_ENTRY_BYTES),
        },
    )
    return post if ok else None


def _choose_resume_archive(archives, read_receipt, task, config, rounds, history, *, measure=None):
    """Choose the first compatible receipt; only serving supplies a meter."""

    reason = None
    for metadata in archives:
        if task.get('aborted'):
            return None, 'ineligible'
        if metadata.get('resultStatus') != 'completed':
            continue
        receipt = read_receipt(metadata['id'])
        witness = receipt.get('resumeWitness') or {}
        if witness.get('version') != 1 or witness.get('turnId') != task.get('_turnId'):
            continue
        with (measure('resume_view_witness') if measure else nullcontext()):
            mismatch = _witness_mismatch(witness, receipt, config, rounds, history)
        if not mismatch:
            return (metadata['id'], receipt, witness), None
        # The newest witnessed archive of this Turn names the cause.
        reason = reason or mismatch
    return None, reason or 'no_witness'


def _verified_archive_view(item, receipt, task, current_messages, owner, *, detached=False):
    post = validated_archive_post_messages(item, receipt)
    if post is None:
        return None, 'unavailable'
    from lib.tasks_pkg.compaction._continuity import read_continuity
    read_continuity(post, task)
    if detached:
        return post, None  # Caller refused all retained media/source references.
    from lib.tasks_pkg.model_images import retained_images_reproducible
    if not retained_images_reproducible(post, current_messages=current_messages, user_id=owner):
        return None, 'media_unavailable'
    return post, None


def _detached_archive_records(items, conversation_id):
    if (not isinstance(items, list) or len(items) > MAX_RESUME_ARCHIVE_CANDIDATES
            or not json_within_bytes(items, MAX_ENTRY_BYTES)):
        return None
    return _rust_bridge.call(
        'resume_detached_records',
        {
            'items': items,
            'conversation_id': str(conversation_id or ''),
            'max_candidates': int(MAX_RESUME_ARCHIVE_CANDIDATES),
            'max_entry_bytes': int(MAX_ENTRY_BYTES),
        },
    )


def select_retained_text_archive(items, config, rounds, *, conversation_id, user_id, turn_id):
    """Normal archive choice from detached snapshot inputs, without media IO or adoption."""
    by_id = _detached_archive_records(items, conversation_id)
    if by_id == {}:
        return 'verified_absent', None
    history = _history_digest(config)
    if by_id is None or not history or config.get('toolHistory'):
        return 'indeterminate', None
    task = {'convId': conversation_id, '_turnId': turn_id, '_userId': user_id}
    try:
        archives = [item['archive'] for item in by_id.values()]
        choice, _ = _choose_resume_archive(archives, lambda key: by_id[key]['archive']['receipt'],
                                          task, config, rounds, history)
        if choice is not None:
            key, receipt, _ = choice
            item = by_id[key]
            # This seam cannot prove media from external sources. A matching
            # but unusable record is not skipped by ordinary restoration.
            from lib.tasks_pkg.message_semantics import has_nested_model_media
            post = item['postMessages']
            if (isinstance(post, list) and not has_nested_model_media(post)
                    and _rust_bridge.call('resume_is_pure_text_post', {'post': post})
                    and _verified_archive_view(item, receipt, task, (), user_id, detached=True)[0] is not None):
                # Neither storage encoding size nor derived display metadata
                # identifies a retained execution view.
                return 'selected', {'archiveId': key, 'receipt': receipt, 'postMessages': post}
    except (KeyError, TypeError, AttributeError, ValueError):
        pass  # Malformed evidence never proves absence.
    return 'indeterminate', None


def _restore_compacted_resume(task, config, rounds, fresh_messages, current_messages):
    from lib.observability import measure_task_startup
    if (task.get('aborted') or config.get('toolHistory') or fresh_messages is None
            or any(not isinstance(message, dict) for message in fresh_messages)):
        return None, 'ineligible', None
    with measure_task_startup('resume_view_witness'):
        history = _history_digest(config)
    if history is None:
        return None, 'ineligible', None
    try:
        from lib.agent_core.store import get_conversation_store
        from lib.tasks_pkg.manager import task_user_id
        owner, conversation = task_user_id(task), task.get('convId')
        if not conversation:
            return None, 'ineligible', None
        store = get_conversation_store()
        with measure_task_startup('resume_view_read'):
            archives = newest_compaction_archives(
                store, conversation, user_id=owner, count=MAX_RESUME_ARCHIVE_CANDIDATES)
        def read_receipt(archive_id):
            with measure_task_startup('resume_view_read'):
                item = store.get_compaction_archive(
                    conversation, archive_id, user_id=owner,
                    include_messages=False, include_post_messages=False)
            return ((item or {}).get('archive') or {}).get('receipt') or {}

        choice, reason = _choose_resume_archive(archives, read_receipt, task, config, rounds, history,
                                                measure=measure_task_startup)
        if choice is None:
            return None, reason, None
        archive_id, receipt, witness = choice
        with measure_task_startup('resume_view_read'):
            item = store.get_compaction_archive(
                conversation, archive_id, user_id=owner,
                include_messages=False, include_post_messages=True)
        with measure_task_startup('resume_view_verify'):
            post, refusal = _verified_archive_view(item, receipt, task, current_messages, owner)
            if refusal:
                return None, refusal, None
            from lib.tasks_pkg.message_input_receipts import historical_swarm_context
            count = witness['toolRoundCount']
            projected = historical_swarm_context(
                post, binding=task.get('_swarmMessageBinding'))
            projected.extend(_reconstruct_tool_call_messages(list(rounds[count:])) or [])

        # Hydration proves this tail follows unchanged current input.
        # Tool-prefix evidence alone cannot authorize dropping fresh
        # guidance, Composer carriers or non-tool prose.
        for message in fresh_messages:
            # Only Composer-owned content-addressed carriers may already
            # be present. Equal human/assistant occurrences stay distinct.
            if message.get('_contextComposer') and message in projected:
                continue
            projected.append(deepcopy(message))
        if task.get('aborted'):
            return None, 'ineligible', None
        if _is_compaction_receipt(receipt):
            task['_acceptedCompactionReceipt'] = deepcopy(receipt)
        if receipt.get('implementation') == CHECKPOINT_IMPLEMENTATION:
            # A later interruption supersedes this checkpoint and the
            # Turn's completion retires it.
            task['_resumedCheckpointArchiveId'] = archive_id
        task['_compactionResumeStatus'] = 'restored'
        logger.info('[CompactionResume] conv=%s archive=%s covered=%d suffix=%d messages=%d',
                    conversation, archive_id, count, len(rounds) - count, len(projected))
        return projected, 'restored', archive_id
    except Exception as exc:
        logger.debug('[CompactionResume] unavailable: %s', type(exc).__name__)
        return None, 'unavailable', None


def report_compaction_resume(task, config, rounds):
    """Publish whether this resumed attempt reused its predecessors' context.

    ``sourceAttemptIds`` names the earlier attempts of this Turn whose model
    view the resume replaces: the accepted resume source plus every producer
    of a retained checkpoint round. The Turn timeline marks their accepted
    compactions that no longer shape the context; the report changes neither
    the model view nor execution recovery. Observability never aborts resume.
    """
    from lib.tool_results.tool_round_identity import execution_identity
    outcome = task.get('_compactionResumeOutcome') or {}
    reason = outcome.get('reason') or 'ineligible'
    current = task.get('_attemptId') or ''
    source = config.get('_resumeSource')
    lineage = dict.fromkeys(
        attempt for attempt, _ in map(execution_identity, [
            source if isinstance(source, dict) else None, *rounds])
        if attempt and attempt != current)
    try:
        from lib.agent_core.events import EventType, build_event
        from lib.tasks_pkg.manager import append_event
        append_event(task, build_event(
            EventType.COMPACTION_RESUME,
            convId=str(task.get('convId') or ''),
            restored=reason == 'restored',
            reason=reason,
            sourceAttemptIds=list(lineage),
            **({'archiveId': str(outcome['archiveId'])} if outcome.get('archiveId') else {}),
            ts=int(time.time()),
        ))
    except Exception as exc:
        logger.warning('[CompactionResume] report unavailable: %s', type(exc).__name__)


def _closed_working_view(messages, rounds, *, compacted=False):
    """Return ``(view, settled_round_count)`` at the last protocol-valid boundary."""
    from lib.tool_results.tool_round_replay import (
        is_delegated_execution_receipt, scan_replayable_tool_round_prefix)
    prefix = scan_replayable_tool_round_prefix(rounds)
    res = _rust_bridge.call('resume_closed_view_plan', {
        'messages': [
            {
                'role': m.get('role'),
                **({'tool_calls': [{'id': c.get('id')} for c in (m.get('tool_calls') or []) if isinstance(c, dict)]}
                   if m.get('tool_calls') else {}),
                **({'tool_call_id': m.get('tool_call_id')} if m.get('tool_call_id') else {}),
            }
            if isinstance(m, dict) else {}
            for m in messages
        ],
        'round_call_ids': [r.get('toolCallId') if isinstance(r, dict) else None for r in rounds],
        'blocked_pos': prefix.blocked_position,
        'prefix_positions': list(prefix.positions),
        'prefix_call_ids': [r.get('toolCallId') if isinstance(r, dict) else None for r in prefix.rounds],
        'prefix_delegated': [bool(is_delegated_execution_receipt(r)) for r in prefix.rounds],
        'compacted': bool(compacted),
    })
    if not res.get('valid'):
        return None
    return list(messages[:int(res['viewEnd'])]), int(res['count'])


def _resumable_root_turn(task):
    from lib.tasks_pkg.invocation import is_child_invocation
    return (bool(task.get('_turnId')) and not is_child_invocation(task)
            and not task.get('_archiveScope'))


def _turn_completed(task):
    from lib.turn_verdict import derive_turn_verdict, task_terminal_evidence
    return derive_turn_verdict(task_terminal_evidence(task)).status.value == 'completed'


def _without_repeatable_cut_batch(task, messages, rounds, *, restart_settled):
    """Drop a repeatable restart-cut last batch from the view and its rounds.

    The resume command drops the same occurrences from its replay
    (``command_service._without_repeatable_restart_cut``), so the witnessed
    view ends at the request that produced the batch. Returns None when the
    batch is not the view's last tool span: such a view could never match.
    """
    if not restart_settled:
        return messages, rounds
    from lib.conversation_sync.worker_recovery import isolated_worktree
    from lib.tools.restart_effect_class import repeatable_restart_cut_batch, without_positions
    batch = repeatable_restart_cut_batch(
        rounds, worktree=isolated_worktree({'config': task.get('config') or {}}))
    if not batch:
        return messages, rounds
    start = _rust_bridge.call('resume_without_repeatable_cut', {
        'messages': [
            {
                'role': m.get('role'),
                **({'tool_calls': [{'id': c.get('id')} for c in (m.get('tool_calls') or []) if isinstance(c, dict)]}
                   if m.get('tool_calls') else {}),
                **({'tool_call_id': m.get('tool_call_id')} if m.get('tool_call_id') else {}),
            }
            if isinstance(m, dict) else {}
            for m in messages
        ],
        'batch_call_ids': [str(rounds[index]['toolCallId']) for index in batch],
    })
    if start is None:
        return None
    return list(messages[:int(start)]), without_positions(rounds, batch)


def durable_turn_text(task):
    """The settled Turn's text lanes, which the resume compares (``_resumeExecutionDigest``)."""
    from lib import turn_lifecycle as turns
    from lib.tasks_pkg.manager import task_user_id
    turn = turns.get_turn(task['convId'], task['_turnId'], user_id=task_user_id(task))
    projection = (turn or {}).get('projection') or {}
    return projection.get('content'), projection.get('thinking')


def preserve_suspended_working_view(task, *, turn_text=None, restart_settled=None):
    """Save an interrupted root Turn's working view through the archive owner.

    Continue restores it before composing context, so the resumed request
    keeps every context carrier, steer and tool result the interrupted one
    carried, and only genuinely changed context is appended at the resume
    point. A view derived from an accepted compaction keeps that audit
    immutable; either way this checkpoint adds no model call and never
    represents a compaction event. Fresh Turn, history, policy, tool and
    background witnesses still govern every restore. Each save is a new,
    newest archive (restore scans only the newest few) and retires every
    checkpoint it supersedes, so a conversation holds one live view.
    """
    if (task.get('_suspendedCompactionSaved') or not _resumable_root_turn(task)
            or _turn_completed(task)):
        return
    messages = task.get('messages')
    if not isinstance(messages, list):
        return
    receipt = task.get('_acceptedCompactionReceipt')
    compacted = isinstance(receipt, dict) and bool(receipt.get('summary', {}).get('accepted'))
    from lib.tasks_pkg.compaction._handoff import is_compaction_handoff
    if compacted:
        if not any(is_compaction_handoff(message) for message in messages):
            return
    elif not task.get('_messages_include_current_run'):
        # Without the loop's write-back these are the Turn's input messages.
        _not_saved(task, 'input_messages_only')
        return
    from lib.tasks_pkg.manager._persist import _merge_tool_rounds
    from lib.conversation_sync.model_context_limits import MAX_ENTRY_BYTES, MAX_MESSAGES
    from lib.tasks_pkg.manager import task_user_id
    if restart_settled is None:
        from lib.turn_verdict import PAUSE_ABORT_REASONS
        restart_settled = task.get('_abort_reason') in PAUSE_ABORT_REASONS
    trimmed = _without_repeatable_cut_batch(task, messages, _merge_tool_rounds(task),
                                            restart_settled=restart_settled)
    if trimmed is None:
        _not_saved(task, 'restart_cut_batch_not_last')
        return
    messages, rounds = trimmed
    boundary = _closed_working_view(messages, rounds, compacted=compacted)
    if boundary is None:
        _not_saved(task, 'no_protocol_boundary')
        return
    view, count = boundary
    if not view or len(view) > MAX_MESSAGES:
        _not_saved(task, 'message_count_out_of_bounds')
        return
    size = sum(len(part.encode('utf-8')) for part in json.JSONEncoder(
        ensure_ascii=False).iterencode(view))
    if size > MAX_ENTRY_BYTES:
        _not_saved(task, 'over_continuation_bytes')
        return
    # Suspension is the caller's completed boundary; it does not authorize
    # model dispatch, tool replay or mutation of the retained abort signal.
    witnessed_task = {**task, 'aborted': False}
    witness = compaction_resume_witness(witnessed_task, rounds=rounds, round_count=count)
    if witness is None:
        _not_saved(task, 'no_resume_witness')
        return
    from lib.agent_core.store import get_conversation_store
    owner = task_user_id(task)
    store = get_conversation_store()
    # This snapshot reuses an accepted handoff when there is one; no summary
    # cost is billed and a standalone checkpoint carries no summary at all.
    checkpoint_receipt = deepcopy(receipt) if compacted else {'status': 'completed'}
    # Bind the view to the Turn text the resume compares: a lost event
    # delivery leaves that text behind the live task's, and comparing the live
    # text voided the view exactly when a fresh rebuild costs most.
    witness['executionDigest'] = resume_execution_digest(
        *(turn_text(task) if callable(turn_text) else turn_text if turn_text is not None
          else (task.get('content'), task.get('thinking'))))
    checkpoint_receipt['resumeWitness'] = witness
    checkpoint_receipt['implementation'] = CHECKPOINT_IMPLEMENTATION
    checkpoint_receipt['trigger'] = 'checkpoint'
    archive = task.get('_suspendedCompactionArchiveId')
    if not archive:
        # The view is the payload; the archive keeps no second source copy.
        # It stays pending (never restorable) until its view is written.
        archive = store.archive_transcript(task['convId'], [], user_id=owner,
            trigger='checkpoint', task_id=task['id'],
            receipt=_checkpoint_receipt('pending'))
        if not archive:
            raise RuntimeError('Suspended working context archive unavailable')
        task['_suspendedCompactionArchiveId'] = archive
    store.update_archive_summary(archive, '', 0, len(view), user_id=owner,
        receipt=checkpoint_receipt, post_messages=deepcopy(view))
    task['_suspendedCompactionSaved'] = True
    _retire_superseded_checkpoints(store, task, owner, keep=archive)
    from lib.tasks_pkg.compaction._constants import archive_retention
    keep = archive_retention()
    if keep:
        store.prune_archives(task['convId'], keep, user_id=owner)


def _not_saved(task, reason):
    logger.info('[CompactionResume] conv=%s turn=%s checkpoint not saved: %s',
                task.get('convId'), task.get('_turnId'), reason)


def _checkpoint_receipt(status):
    return {'status': status, 'implementation': CHECKPOINT_IMPLEMENTATION,
            'trigger': 'checkpoint'}


def _retire(store, archive, owner):
    """Empty one checkpoint; its metadata row follows ordinary retention."""
    store.update_archive_summary(archive, '', 0, 0, user_id=owner,
        receipt=_checkpoint_receipt('retired'), post_messages=[])


def _retire_superseded_checkpoints(store, task, owner, *, keep):
    """Retire every live checkpoint among the restore candidates but ``keep``.

    The newest checkpoint is the only one Continue can still need. Each save
    retires its predecessors while they are still among the newest
    candidates, so at most one view per conversation keeps its bytes.
    """
    stale = {task.get('_resumedCheckpointArchiveId')} - {None, keep}
    for metadata in newest_compaction_archives(
            store, task['convId'], user_id=owner, count=MAX_RESUME_ARCHIVE_CANDIDATES):
        if metadata.get('id') == keep or metadata.get('resultStatus') != 'completed':
            continue
        item = store.get_compaction_archive(
            task['convId'], metadata['id'], user_id=owner,
            include_messages=False, include_post_messages=False)
        receipt = ((item or {}).get('archive') or {}).get('receipt') or {}
        if receipt.get('implementation') == CHECKPOINT_IMPLEMENTATION:
            stale.add(metadata['id'])
    for archive in stale:
        _retire(store, archive, owner)


def retire_suspended_working_view(task):
    """Empty the checkpoint a completed Turn restored; nothing can resume it."""
    archive = task.get('_resumedCheckpointArchiveId')
    if (not archive or task.get('_suspendedCompactionRetired')
            or not _resumable_root_turn(task) or not _turn_completed(task)):
        return
    from lib.agent_core.store import get_conversation_store
    from lib.tasks_pkg.manager import task_user_id
    _retire(get_conversation_store(), archive, task_user_id(task))
    task['_suspendedCompactionRetired'] = True
