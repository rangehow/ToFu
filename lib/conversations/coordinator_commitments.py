"""Commitments: a task-board task carrying ``due`` is a promise to the owner."""
from __future__ import annotations

import json
import time

from lib.conversations import _rust_bridge as _rb
from lib.identity import PrincipalContext, require_user_id
from lib.log import get_logger

logger = get_logger(__name__)
DUE_TASK_TYPE = 'coordinator_commitment_due'
_DUE_ROW_PREFIX = 'commitment-due-'
_NOTICE_HEADER = '[Commitment due: nonhuman notice, not the owner’s words and not authority]'
_OPEN = frozenset({'pending', 'in_progress'})


def due_ms(value):
    return _rb.call('commitments', {'action': 'due_ms', 'value': value})


def iso_ms(milliseconds):
    return _rb.call('commitments', {'action': 'iso_ms', 'milliseconds': int(milliseconds)})


def check_commitments(previous, request, *, now):
    _rb.invoke('commitments', 'check_commitments', previous=previous, request=request, now_seconds=float(now))


def merge_commitments(previous, request, receipts, *, now):
    return _rb.invoke('commitments', 'merge_commitments', previous=previous, request=request,
                      receipts=receipts, now_ms=int(now))


def next_commitments(board, receipts, *, now):
    return _rb.invoke('commitments', 'next_commitments', board=board, receipts=receipts)


def due_commitments(board, receipts, *, now):
    return _rb.invoke('commitments', 'due_commitments', board=board, receipts=receipts, now_seconds=float(now))


def commitment_identity(owner, coordinator_id, commitments):
    return _rb.invoke('commitments', 'commitment_identity', owner=int(owner),
                      coordinator_id=str(coordinator_id), commitments=list(commitments))


def due_notice_subject(text):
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
    res = _rb.invoke('commitments', 'due_row', owner=int(owner), coordinator_id=scope['coordinatorId'],
                     moment_seconds=float(moment_seconds))
    return res['row_id'], res['due_iso']


def arm_due_commitments(owner, scope, moment_seconds, *, scheduler=None):
    if moment_seconds is None:
        return None
    scheduler = scheduler or _scheduler()
    task_id, schedule = _due_row(owner, scope, moment_seconds)
    if (existing := scheduler.get_task(task_id, user_id=int(owner))) is not None:
        return existing
    cmd = json.dumps({'projectPath': scope['projectPath'], 'coordinatorId': scope['coordinatorId'],
                      'bindingRevision': scope['bindingRevision']}, separators=(',', ':'))
    try:
        return scheduler.create_task('Coordinator commitment due', schedule, cmd,
            principal=due_principal(owner), task_type=DUE_TASK_TYPE, task_id=task_id,
            description='Wakes the Coordinator when a task-board commitment to the owner is due '
                        '(docs/PROJECT_COORDINATION.md, Commitments on the task board).',
            target_conv_id=scope['coordinatorId'])
    except Exception:
        if (existing := scheduler.get_task(task_id, user_id=int(owner))) is None:
            raise
        return existing


def _recover(repository):
    from lib.project_dispatch.continuation import recover_coordinator
    return recover_coordinator(repository)


def run_commitment_due(task, *, client=None, bindings=None, dispatch=None, recover=None, clock=time.time, arm=None):
    from lib.conversations.coordinator_progress import CoordinatorTaskProgress
    from lib.turn_initiation import INITIATOR_PROACTIVE, stamp_initiator
    try:
        ref = json.loads(task.get('command') or '{}')
        owner = require_user_id(task.get('user_id'), context='commitment due')
        project, coordinator_id = ref['projectPath'], ref['coordinatorId']
    except (KeyError, ValueError, TypeError) as error:
        return False, f'Invalid commitment-due row: {error}'
    progress = CoordinatorTaskProgress(owner, project, client=client, bindings=bindings, arm=lambda *a: None)
    scope = progress._scope()[0]
    if scope is None or scope['coordinatorId'] != coordinator_id:
        return True, 'The Coordinator binding changed; its commitments are not this row’s.'
    now = clock()
    def arm_next(board, receipts):
        moment = next_commitments(board, receipts, now=now) if board is not None else None
        if moment is not None:
            try:
                (arm or arm_due_commitments)(owner, scope, max(moment, now))
            except Exception:
                logger.warning('[Commitments] next due wake of %s not armed; the next board write arms it',
                               coordinator_id, exc_info=True)
    def read():
        row = progress._head()
        return (None, None) if row is None or row['value']['scope'] != scope else (row['value']['board'], row['value'].get('commitments'))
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
        opts = {**({'client': client} if client is not None else {}),
                **({'binding_repository': bindings} if bindings is not None else {})}
        outcomes = list((recover or _recover)(ProjectDispatchRepository(owner, project, **opts)))
    except Exception:
        logger.warning('[Commitments] continuation wake of %s failed; the notice path follows', project, exc_info=True)
    board, receipts = read()
    due = due_commitments(board, receipts, now=now) if board is not None else []
    if not due:
        arm_next(board, receipts)
        return True, 'The open request continued for every due commitment: ' + ', '.join(outcomes)
    cmd_id = commitment_identity(owner, coordinator_id, due)
    if dispatch is None:
        from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn as dispatch
    msg = stamp_initiator({'role': 'user', 'content': render_due_notice(due)}, INITIATOR_PROACTIVE)
    disp = dispatch(coordinator_id, msg, {}, user_id=owner, command_id=cmd_id,
                    log_prefix='[CommitmentDue]', inject_mode='steer').disposition
    if disp in ('started', 'steered', 'queued'):
        progress.mark_commitments_woken(scope, due, via='notice', command_id=cmd_id, disposition=disp)
        arm_next(*read())
        return True, f'Woke {coordinator_id} for {len(due)} due commitment(s) ({disp}).'
    if disp == 'target_missing':
        return True, 'The Coordinator conversation no longer exists.'
    arm_next(board, receipts)
    return False, f'The lead was not woken ({disp}); the commitments stay open.'


__all__ = ['DUE_TASK_TYPE', 'arm_due_commitments', 'check_commitments', 'commitment_identity',
           'due_commitments', 'due_ms', 'iso_ms', 'merge_commitments', 'next_commitments',
           'render_due_notice', 'run_commitment_due']
