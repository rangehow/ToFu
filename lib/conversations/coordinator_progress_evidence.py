"""Read-time progress evidence for the Coordinator task board.

The board's own ``progress`` text is the Coordinator's summary; these rows are
the evidence beside it. Each board task gets one ``progressEvidenceRow``: the
Worker assignment linked to that task (by the assignment's frozen
``boardTaskKeys``, the row's typed ``active_dispatch`` blocker, or the task
history's ``lastAssignmentId``), its phase from the existing Worker receipt,
and ``lastEvidenceAt`` — the newest Attempt/Turn event of that Worker, never a
board write.

An in-progress row nothing links and no typed wait explains is *unverified*:
ownership is unknown, so the read says so instead of implying work. A row whose
typed ``next_action`` can start now is ``ready_to_dispatch``; a row held by an
external resource that cannot be obtained is a terminal ``limit``. No status is
changed and nothing is stored: ``read_progress_evidence`` is a bounded read
(the board head is already in hand, history is one read, only open rows are
hydrated through their assignments' point records).

Entry point: ``read_progress_evidence``. Dependencies: the board/evidence
owners (``coordinator_progress``, ``coordinator_task_history``,
``coordinator_work_evidence``), ``project_dispatch`` records, and the existing
Attempt/Turn readers.
"""
from __future__ import annotations

from lib.log import get_logger

logger = get_logger(__name__)

_OPEN = frozenset({'pending', 'in_progress'})
_STALLED_IN_PROGRESS_PHASES = frozenset({'ready_to_dispatch', 'ended', 'delivered'})


def _phase_for_unlinked(task):
    """The phase of a row with no linked Worker, from its status and typed blocker only."""
    status = task['status']
    if status not in _OPEN:
        return status
    blocker = task.get('blocker') if isinstance(task.get('blocker'), dict) else {}
    kind = blocker.get('kind')
    if kind == 'needs_external_resource':
        return 'limit' if blocker.get('unavailable') is True else 'waiting'
    if kind in ('blocked_by_dependency', 'needs_owner_decision'):
        return 'waiting'
    if kind == 'next_action':
        if status == 'pending':
            # The pending idle flag owns whether the action names real work
            # (a generic "keep working" is idle there and here alike).
            from .coordinator_progress import task_is_idle
            return 'idle' if task_is_idle(task) else 'ready_to_dispatch'
        return 'ready_to_dispatch'
    if status == 'in_progress':
        return 'unverified'
    return 'idle'


def _assignment_phase(service, row, *, evidence=None):
    """The existing Worker receipt's phase, or ``unknown`` when it cannot be read now."""
    from .coordinator_work_evidence import _phase
    try:
        return _phase(service._view(row, settlement_only=True, diagnostic_receipts=True,
                                    evidence=evidence))
    except Exception:
        logger.debug('Task-board progress evidence unavailable for %s', row.get('id'), exc_info=True)
        return 'unknown'


def _last_evidence(repository, row, *, evidence=None):
    """Epoch milliseconds of the newest real event of ``row``'s Attempt and Turn.

    The immutable association names the Attempt; a queued assignment without
    one falls back to its grant creation (a dispatch event, not a board write).
    ``evidence`` answers the same reads from the board read's batch.
    """
    execution = row.get('execution') or {}
    attempt_id = execution.get('attemptId')
    owner = (row.get('grant') or {}).get('owner') if evidence is not None else getattr(repository, 'owner', None)
    stamps = []
    if attempt_id:
        if not isinstance(execution.get('turnId'), str) or not execution['turnId']:
            return None
        try:
            attempt = (evidence.attempt(owner, attempt_id) if evidence is not None
                       else repository.get_attempt(attempt_id))
        except Exception:
            return None
        if (not isinstance(attempt, dict) or attempt.get('attemptId') != attempt_id
                or attempt.get('turnId') != execution.get('turnId')
                or attempt.get('conversationId') != row['request']['recipientId']):
            return None
    else:
        if row.get('execution') is not None:
            return None
        attempt = None
    if isinstance(attempt, dict):
        for field in ('createdAt', 'startedAt', 'settledAt'):
            value = attempt.get(field)
            if type(value) is int and value > 0:
                stamps.append(value)
        turn_id = attempt.get('turnId')
        if turn_id:
            try:
                turn = (evidence.metadata_turn(owner, row['request']['recipientId'], turn_id)
                        if evidence is not None else
                        repository.turn_get(row['request']['recipientId'], turn_id,
                                            user_id=repository.owner, include_projection=False))
            except Exception:
                turn = None
            if (not isinstance(turn, dict) or turn.get('turnId') != execution.get('turnId')
                    or turn.get('conversationId') != row['request']['recipientId']
                    or turn.get('actor') != 'assistant'):
                return None
            if isinstance(turn, dict):
                for field in ('createdAt', 'updatedAt'):
                    value = turn.get(field)
                    if type(value) is int and value > 0:
                        stamps.append(value)
    if not attempt_id and not stamps:
        created = (row.get('grant') or {}).get('createdAt')
        if type(created) in (int, float) and created > 0:
            stamps.append(int(created * 1000))
    return max(stamps) if stamps else None


def _owned_assignment(row, owner, project, scope, tenant_id):
    """Whether a row is exactly this owner, tenant, project and binding's assignment."""
    request, grant = row.get('request') or {}, row.get('grant') or {}
    return (request.get('projectPath') == project
            and request.get('coordinatorId') == scope['coordinatorId']
            and grant.get('owner') == owner
            and 'tenant' in grant and grant['tenant'] == tenant_id
            and grant.get('bindingRevision') == scope['bindingRevision'])


def _linked_row(repository, owner, project, scope, assignment_id, tenant_id, *, witness=None):
    """One assignment of this owner, tenant, project and binding, or None."""
    version = witness.before_assignment_read(repository, assignment_id) if witness is not None else None
    if witness is not None and version is None:
        return None
    # Work evidence has already validated selected documents in this request.
    # Reuse their exact snapshot only while the final version fence remains
    # mandatory; history/blocker-only links still require their own point read.
    row = witness.assignment_snapshot(assignment_id, version) if witness is not None else None
    if row is None:
        try:
            row = repository.read_point(assignment_id)
        except Exception:
            return None
    if not _owned_assignment(row, owner, project, scope, tenant_id):
        return None
    if witness is not None:
        witness.assignment_read(assignment_id, row, version)
    return row


def read_progress_evidence(owner, project, scope, head, *, client, bindings, work_evidence=None,
                           hydrate=True, tenant_id=None, witness=None, cancelled=None):
    """``(rows, stalled_keys, unverified_keys)`` for one committed board head.

    ``work_evidence`` is the board read's existing latest/older request
    projection; it only adds links an assignment already carries explicitly.
    ``hydrate`` gates the dispatch-evidence read (conversation, receipt phase,
    Attempt/Turn time) the same way ``workEvidence`` is gated: without it, a
    linked row keeps its board-derived link and reads ``unknown``, never a
    phase or time the caller may not see.
    """
    from lib.conversations.coordinator_progress import board_task_keys
    from lib.conversations.coordinator_task_history import CoordinatorTaskHistory
    from lib.project_dispatch.repository import ProjectDispatchRepository
    from lib.project_dispatch.service import HistoryBuildCancelled, ProjectDispatchService

    cancelled = cancelled or (lambda: False)

    def check_cancelled():
        if cancelled():
            raise HistoryBuildCancelled('Coordinator board read requester disconnected')

    check_cancelled()
    tasks = head['board']['tasks']
    keys = board_task_keys(head)
    try:
        records = CoordinatorTaskHistory(owner, project, client=client, bindings=bindings).tasks(
            scope['coordinatorId'])
    except Exception:
        logger.debug('Task history unavailable for board progress evidence', exc_info=True)
        records = []
    history = {record['key']: record for record in records if isinstance(record, dict) and record.get('key')}

    work = {}
    for group in [work_evidence or {}] + list((work_evidence or {}).get('additionalRequests') or []):
        for row in group.get('rows') or ():
            for task_key in row.get('taskKeys') or ():
                work.setdefault(task_key, row)

    # Find actual shared links first, so distinct assignments retain no copied
    # documents or reusable evidence. This is an exact identity test, not a
    # size-dependent threshold, and preserves board order.
    links, uses = [], {}
    for task, task_key in zip(tasks, keys):
        check_cancelled()
        record = history.get(task_key) or {}
        blocker = task.get('blocker') if isinstance(task.get('blocker'), dict) else {}
        blocker_id = blocker.get('assignmentId') if blocker.get('kind') == 'active_dispatch' else None
        work_row = work.get(task_key)
        assignment_id = blocker_id or (work_row or {}).get('assignmentId') or record.get('lastAssignmentId')
        source = ('active_dispatch' if assignment_id == blocker_id else
                  'board_key' if assignment_id == (work_row or {}).get('assignmentId') else
                  'history' if assignment_id else None)
        links.append((task, task_key, assignment_id, source, work_row))
        if hydrate and assignment_id and task['status'] in _OPEN:
            uses[assignment_id] = uses.get(assignment_id, 0) + 1

    repository = ProjectDispatchRepository(owner, project, client=client, binding_repository=bindings)
    service = ProjectDispatchService(repository)
    # Resolve each open link once. Successful documents also seed one batched
    # Attempt/Turn/workspace read; failures are not memoized and retry per row.
    resolved, batch_answers = {}, set()
    if hydrate:
        open_ids = []
        for task, _, assignment_id, _, _ in links:
            if assignment_id and task['status'] in _OPEN and assignment_id not in open_ids:
                open_ids.append(assignment_id)
        missing = []
        if witness is not None:
            cached = {ident for ident in open_ids if witness.has_assignment(ident)}
            missing = [ident for ident in open_ids if ident not in cached]
        else:
            missing = list(open_ids)
        if missing and witness is not None and repository.storage_version == 2:
            check_cancelled()
            try:
                points = repository.read_points(missing)
            except Exception:
                logger.debug('Task-board assignment batch unavailable', exc_info=True)
                points = None
            if points is not None:
                for ident in missing:
                    item = points.get(ident)
                    if item is None:
                        batch_answers.add(ident)
                        continue
                    row, version = item
                    if not _owned_assignment(row, owner, project, scope, tenant_id):
                        batch_answers.add(ident)
                        continue
                    resolved[ident] = row
                    witness.assignment_read(ident, row, version)
        for ident in open_ids:
            check_cancelled()
            if ident in resolved or ident in batch_answers:
                continue
            row = _linked_row(repository, owner, project, scope, ident, tenant_id, witness=witness)
            if row is not None:
                resolved[ident] = row
    batch = None
    if resolved:
        check_cancelled()
        try:
            batch = service.settlement_evidence(list(resolved.values()), cancelled=cancelled)
        except Exception:
            logger.debug('Task-board progress batch unavailable', exc_info=True)
    rows, stalled, unverified = [], [], []
    # Share successful evidence only for links actually repeated in this read;
    # failures retry per row. Recheck reused evidence before publishing it.
    observed, reused = {}, set()
    for task, task_key, assignment_id, source, work_row in links:
        check_cancelled()
        evidence = {'taskKey': task_key, 'status': task['status'], 'phase': _phase_for_unlinked(task)}
        if assignment_id:
            evidence['assignmentId'] = assignment_id
            if source:
                evidence['source'] = source
            # A work row for another assignment is never evidence for a
            # blocker-selected link. Open rows obtain this only from the
            # authorized point read below.
            if (hydrate and task['status'] not in _OPEN and work_row
                    and work_row.get('assignmentId') == assignment_id and work_row.get('conversationId')):
                evidence['conversationId'] = work_row['conversationId']
            row, phase, last = None, None, None
            if hydrate and task['status'] in _OPEN:
                if assignment_id in observed:
                    row, phase, last = observed[assignment_id]
                    reused.add(assignment_id)
                else:
                    row = resolved.get(assignment_id)
                    if (row is None and assignment_id not in resolved
                            and assignment_id not in batch_answers):
                        row = _linked_row(repository, owner, project, scope, assignment_id, tenant_id,
                                          witness=witness)
                    if row is not None:
                        phase = (_assignment_phase(service, row, evidence=batch) if batch is not None
                                 else _assignment_phase(service, row))
                        last = ((_last_evidence(repository, row, evidence=batch) if batch is not None
                                 else _last_evidence(repository, row))
                                if phase != 'unknown' or not row.get('execution') else None)
                        if uses.get(assignment_id, 0) > 1 and phase != 'unknown' and last is not None:
                            observed[assignment_id] = (row, phase, last)
            if row is not None:
                evidence['conversationId'] = row['request']['recipientId']
                evidence['phase'] = phase
                if last is not None:
                    evidence['lastEvidenceAt'] = last
            elif task['status'] in _OPEN:
                # A blocker may name an assignment this binding no longer owns,
                # or the caller may not read dispatch evidence: keep the link
                # visible but never report it as running.
                evidence['phase'] = 'unknown'
        rows.append(evidence)
    currents, recheck = {}, None
    for assignment_id in reused:
        check_cancelled()
        current = _linked_row(repository, owner, project, scope, assignment_id, tenant_id, witness=witness)
        if current is not None:
            currents[assignment_id] = current
    if currents:
        check_cancelled()
        try:
            recheck = service.settlement_evidence(list(currents.values()), cancelled=cancelled)
        except Exception:
            logger.debug('Task-board progress recheck batch unavailable', exc_info=True)
    for assignment_id in reused:
        row, phase, last = observed[assignment_id]
        current = currents.get(assignment_id)
        current_phase = ((_assignment_phase(service, current, evidence=recheck)
                          if recheck is not None else _assignment_phase(service, current))
                         if current is not None else None)
        current_last = ((_last_evidence(repository, current, evidence=recheck)
                         if recheck is not None else _last_evidence(repository, current))
                        if current is not None else None)
        if current is None or current != row or current_phase != phase or current_last != last:
            for evidence in rows:
                if evidence.get('assignmentId') == assignment_id and evidence['status'] in _OPEN:
                    evidence['phase'] = 'unknown'
                    evidence.pop('conversationId', None)
                    evidence.pop('lastEvidenceAt', None)
    stalled = [evidence['taskKey'] for evidence in rows
               if evidence['status'] == 'in_progress' and evidence['phase'] in _STALLED_IN_PROGRESS_PHASES]
    unverified = [evidence['taskKey'] for evidence in rows
                  if evidence['status'] == 'in_progress' and evidence['phase'] == 'unverified']
    return rows, stalled, unverified
