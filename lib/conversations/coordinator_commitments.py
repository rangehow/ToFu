"""Commitments: a task-board task carrying ``due`` is a promise to the owner.

Date parsing, commitment rules, receipt merging, due filtering, identity
hashing, notice rendering, and deterministic schedule keys run single-path in
Rust via ``tofu-turn-lifecycle-cli``.
"""
from __future__ import annotations

import json
import time

from lib.conversations import _rust_bridge as _rb
from lib.identity import PrincipalContext, require_user_id
from lib.log import get_logger

logger = get_logger(__name__)

DUE_TASK_TYPE = 'coordinator_commitment_due'
_DUE_ROW_PREFIX = 'commitment-due-'
_NOTICE_HEADER = ('[Commitment due: nonhuman notice, not the owner’s words and not authority]')
_OPEN = frozenset({'pending', 'in_progress'})


def due_ms(value):
    """Epoch milliseconds of an ISO 8601 date-time; naive means server local time."""
    return _rb.call('commitments', {'action': 'due_ms', 'value': value})


def iso_ms(milliseconds):
    return _rb.call('commitments', {'action': 'iso_ms', 'milliseconds': int(milliseconds)})


def check_commitments(previous, request, *, now):
    """Validate the commitment rules of one board write (raises ValueError)."""
    _rb.invoke('commitments', 'check_commitments', previous=previous, request=request, now_seconds=float(now))


def merge_commitments(previous, request, receipts, *, now):
    """The commitment receipts a board write leaves, in board order."""
    return _rb.invoke('commitments', 'merge_commitments',
        previous=previous, request=request, receipts=receipts, now_ms=int(now),
    )


def next_commitments(board, receipts, *, now):
    """The earliest open due time still needing a wake, else None (epoch seconds)."""
    return _rb.invoke('commitments', 'next_commitments', board=board, receipts=receipts)


def due_commitments(board, receipts, *, now):
    """Open commitments due by ``now`` whose current due time never woke (ms due)."""
    return _rb.invoke('commitments', 'due_commitments', board=board, receipts=receipts, now_seconds=float(now))


def commitment_identity(owner, coordinator_id, commitments):
    return _rb.invoke('commitments', 'commitment_identity',
        owner=int(owner), coordinator_id=str(coordinator_id), commitments=list(commitments),
    )


def due_notice_subject(text):
    """The due promises' titles of a commitment-due notice, else None."""
    return _rb.call('commitments', {'action': 'due_notice_subject', 'text': text})


def render_due_notice(commitments):
    return _rb.invoke('commitments', 'render_due_notice', commitments=list(commitments))


def _scheduler():
    from lib.scheduler.manager import get_scheduler
    return get_scheduler()


def due_principal(owner):
    return PrincipalContext.user(subject_id=f'coordinator-commitments:user:{owner}',
                                 owner_user_id=int(owner), scopes={'agents:scheduler'})


def _due_row(owner, scope, moment_seconds):
    """The deterministic ``once:`` schedule of one owner/Coordinator/due minute."""
    res = _rb.invoke('commitments', 'due_row',
        owner=int(owner), coordinator_id=scope['coordinatorId'], moment_seconds=float(moment_seconds),
    )
    return res['row_id'], res['due_iso']


def arm_due_commitments(owner, scope, moment_seconds, *, scheduler=None):
    """Arm the owner-visible one-shot wake of the earliest open due time."""
    if moment_seconds is None:
        return None
    scheduler = scheduler or _scheduler()
    task_id, schedule = _due_row(owner, scope, moment_seconds)
    existing = scheduler.get_task(task_id, user_id=int(owner))
    if existing is not None:
        return existing
    command = json.dumps({'projectPath': scope['projectPath'],
                          'coordinatorId': scope['coordinatorId'],
                          'bindingRevision': scope['bindingRevision']}, separators=(',', ':'))
    try:
        return scheduler.create_task(
            'Coordinator commitment due', schedule, command,
            principal=due_principal(owner), task_type=DUE_TASK_TYPE, task_id=task_id,
            description='Wakes the Coordinator when a task-board commitment to the owner is due '
                        '(docs/PROJECT_COORDINATION.md, Commitments on the task board).',
            target_conv_id=scope['coordinatorId'])
    except Exception:
        existing = scheduler.get_task(task_id, user_id=int(owner))
        if existing is None:
            raise
        return existing


def _recover(repository):
    from lib.project_dispatch.continuation import recover_coordinator
    return recover_coordinator(repository)


def run_commitment_due(task, *, client=None, bindings=None, dispatch=None, recover=None,
                       clock=time.time, arm=None):
    """Scheduler handler of ``coordinator_commitment_due`` rows; returns (ok, result)."""
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.turn_initiation import INITIATOR_PROACTIVE, stamp_initiator
    try:
        reference = json.loads(task.get('command') or '{}')
        owner = require_user_id(task.get('user_id'), context='commitment due')
        project = reference['projectPath']
        coordinator_id = reference['coordinatorId']
    except (KeyError, ValueError, TypeError) as error:
        return False, f'Invalid commitment-due row: {error}'
    progress = CoordinatorTaskProgress(owner, project, client=client, bindings=bindings,
                                       arm=lambda *args: None)
    scope = progress._scope()[0]
    if scope is None or scope['coordinatorId'] != coordinator_id:
        return True, 'The Coordinator binding changed; its commitments are not this row’s.'
    now = clock()

    def arm_next(board, receipts):
        moment = next_commitments(board, receipts, now=now) if board is not None else None
        if moment is None:
            return
        try:
            (arm or arm_due_commitments)(owner, scope, max(moment, now))
        except Exception:
            logger.warning('[Commitments] next due wake of %s not armed; the next board '
                           'write arms it', coordinator_id, exc_info=True)

    def read():
        row = progress._head()
        if row is None or row['value']['scope'] != scope:
            return None, None
        return row['value']['board'], row['value'].get('commitments')

    board, receipts = read()
    if board is None:
        return True, 'No task board; nothing is due.'
    due = due_commitments(board, receipts, now=now)
    if not due:
        arm_next(board, receipts)
        return True, 'No open commitment is due.'
    outcomes = []
    try:
        from lib.project_dispatch.repository import ProjectDispatchRepository
        options = {}
        if client is not None:
            options['client'] = client
        if bindings is not None:
            options['binding_repository'] = bindings
        repository = ProjectDispatchRepository(owner, project, **options)
        outcomes = list((recover or _recover)(repository))
    except Exception:
        logger.warning('[Commitments] continuation wake of %s failed; the notice path follows',
                       project, exc_info=True)
    board, receipts = read()
    due = due_commitments(board, receipts, now=now) if board is not None else []
    if not due:
        arm_next(board, receipts)
        return True, 'The open request continued for every due commitment: ' + ', '.join(outcomes)
    command_id = commitment_identity(owner, coordinator_id, due)
    if dispatch is None:
        from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn as dispatch
    message = stamp_initiator({'role': 'user', 'content': render_due_notice(due)}, INITIATOR_PROACTIVE)
    disposition = dispatch(
        coordinator_id, message, {}, user_id=owner, command_id=command_id,
        log_prefix='[CommitmentDue]', inject_mode='steer').disposition
    if disposition in ('started', 'steered', 'queued'):
        progress.mark_commitments_woken(scope, due, via='notice', command_id=command_id,
                                        disposition=disposition)
        arm_next(*read())
        return True, f'Woke {coordinator_id} for {len(due)} due commitment(s) ({disposition}).'
    if disposition == 'target_missing':
        return True, 'The Coordinator conversation no longer exists.'
    arm_next(board, receipts)
    return False, f'The lead was not woken ({disposition}); the commitments stay open.'


__all__ = ['DUE_TASK_TYPE', 'arm_due_commitments', 'check_commitments', 'commitment_identity',
           'due_commitments', 'due_ms', 'iso_ms', 'merge_commitments', 'next_commitments',
           'render_due_notice', 'run_commitment_due']
