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

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)

_OPEN = frozenset({'pending', 'in_progress'})
_STALLED_IN_PROGRESS_PHASES = frozenset({'ready_to_dispatch', 'ended', 'delivered'})


def _phase_for_unlinked(task):
    """The phase of a row with no linked Worker, from its status and typed blocker only."""
    return _rb.call('continuation', {'action': 'phase_for_unlinked', 'task': task})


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
    """Epoch milliseconds of the newest real event of ``row``'s Attempt and Turn."""
    execution = row.get('execution') or {}
    attempt_id = execution.get('attemptId')
    owner = (row.get('grant') or {}).get('owner') if evidence is not None else getattr(repository, 'owner', None)
    attempt, turn = None, None
    if attempt_id:
        if not isinstance(execution.get('turnId'), str) or not execution['turnId']:
            return None
        try:
            attempt = (evidence.attempt(owner, attempt_id) if evidence is not None
                       else repository.get_attempt(attempt_id))
        except Exception:
            return None
        if isinstance(attempt, dict) and attempt.get('turnId'):
            try:
                turn = (evidence.metadata_turn(owner, row['request']['recipientId'], attempt['turnId'])
                        if evidence is not None else
                        repository.turn_get(row['request']['recipientId'], attempt['turnId'],
                                            user_id=repository.owner, include_projection=False))
            except Exception:
                turn = None
    return _rb.invoke('conversations_ext', 'extract_last_evidence_ms',
                      row=row, attempt=attempt, turn=turn)


def _owned_assignment(row, owner, project, scope, tenant_id):
    """Whether a row is exactly this owner, tenant, project and binding's assignment."""
    return bool(_rb.invoke('continuation', 'owned_assignment',
        row=row, owner=int(owner), project=project, scope=scope, tenant_id=tenant_id,
    ))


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
    plan = _rb.invoke('conversations_ext', 'plan_progress_links',
                      tasks=tasks, keys=keys, records=records,
                      work_evidence=work_evidence, hydrate=bool(hydrate))
    links = [(item['task'], item['taskKey'], item['assignmentId'], item['source'], item['workRow'])
             for item in plan['links']]
    uses, open_ids = plan['uses'], plan['openIds']
    check_cancelled()

    repository = ProjectDispatchRepository(owner, project, client=client, binding_repository=bindings)
    service = ProjectDispatchService(repository)
    resolved, batch_answers = {}, set()
    if hydrate:
        missing = ([ident for ident in open_ids if not witness.has_assignment(ident)]
                   if witness is not None else list(open_ids))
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
    summary = _rb.invoke('continuation', 'progress_stalled_and_unverified', rows=rows)
    return rows, summary['stalled'], summary['unverified']
