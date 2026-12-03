"""Read-time progress evidence for the Coordinator task board."""
from __future__ import annotations

from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)
_OPEN = frozenset({'pending', 'in_progress'})
_STALLED_IN_PROGRESS_PHASES = frozenset({'ready_to_dispatch', 'ended', 'delivered'})


def _phase_for_unlinked(task):
    return _rb.call('continuation', {'action': 'phase_for_unlinked', 'task': task})


def _assignment_phase(service, row, *, evidence=None):
    from .coordinator_work_evidence import _phase
    try:
        return _phase(service._view(row, settlement_only=True, diagnostic_receipts=True, evidence=evidence))
    except Exception:
        logger.debug('Task-board progress evidence unavailable for %s', row.get('id'), exc_info=True)
        return 'unknown'


def _last_evidence(repository, row, *, evidence=None):
    execution = row.get('execution') or {}
    attempt_id = execution.get('attemptId')
    owner = (row.get('grant') or {}).get('owner') if evidence is not None else getattr(repository, 'owner', None)
    attempt = turn = None
    if attempt_id:
        if not isinstance(execution.get('turnId'), str) or not execution['turnId']:
            return None
        try:
            attempt = evidence.attempt(owner, attempt_id) if evidence is not None else repository.get_attempt(attempt_id)
        except Exception:
            return None
        if isinstance(attempt, dict) and attempt.get('turnId'):
            try:
                turn = (evidence.metadata_turn(owner, row['request']['recipientId'], attempt['turnId'])
                        if evidence is not None else repository.turn_get(
                            row['request']['recipientId'], attempt['turnId'], user_id=repository.owner, include_projection=False))
            except Exception:
                turn = None
    return _rb.invoke('conversations_ext', 'extract_last_evidence_ms', row=row, attempt=attempt, turn=turn)


def _owned_assignment(row, owner, project, scope, tenant_id):
    return bool(_rb.invoke('continuation', 'owned_assignment',
        row=row, owner=int(owner), project=project, scope=scope, tenant_id=tenant_id))


def _linked_row(repository, owner, project, scope, assignment_id, tenant_id, *, witness=None):
    version = witness.before_assignment_read(repository, assignment_id) if witness is not None else None
    if witness is not None and version is None:
        return None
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
    from lib.conversations.coordinator_progress import board_task_keys
    from lib.conversations.coordinator_task_history import CoordinatorTaskHistory
    from lib.project_dispatch.repository import ProjectDispatchRepository
    from lib.project_dispatch.service import HistoryBuildCancelled, ProjectDispatchService
    cancelled = cancelled or (lambda: False)
    def check():
        if cancelled():
            raise HistoryBuildCancelled('Coordinator board read requester disconnected')
    check()
    try:
        records = CoordinatorTaskHistory(owner, project, client=client, bindings=bindings).tasks(scope['coordinatorId'])
    except Exception:
        logger.debug('Task history unavailable for board progress evidence', exc_info=True)
        records = []
    plan = _rb.invoke('conversations_ext', 'plan_progress_links',
        tasks=head['board']['tasks'], keys=board_task_keys(head), records=records,
        work_evidence=work_evidence, hydrate=bool(hydrate))
    uses, open_ids = plan['uses'], plan['openIds']
    check()
    repo = ProjectDispatchRepository(owner, project, client=client, binding_repository=bindings)
    svc = ProjectDispatchService(repo)
    resolved, batch_answers = {}, set()
    if hydrate:
        missing = [i for i in open_ids if not witness.has_assignment(i)] if witness is not None else list(open_ids)
        if missing and witness is not None and repo.storage_version == 2:
            check()
            try:
                points = repo.read_points(missing)
            except Exception:
                logger.debug('Task-board assignment batch unavailable', exc_info=True)
                points = None
            if points is not None:
                for ident in missing:
                    item = points.get(ident)
                    if item is None or not _owned_assignment(item[0], owner, project, scope, tenant_id):
                        batch_answers.add(ident)
                    else:
                        resolved[ident] = item[0]
                        witness.assignment_read(ident, item[0], item[1])
        for ident in open_ids:
            check()
            if ident not in resolved and ident not in batch_answers:
                row = _linked_row(repo, owner, project, scope, ident, tenant_id, witness=witness)
                if row is not None:
                    resolved[ident] = row
    batch = None
    if resolved:
        check()
        try:
            batch = svc.settlement_evidence(list(resolved.values()), cancelled=cancelled)
        except Exception:
            logger.debug('Task-board progress batch unavailable', exc_info=True)
    rows, observed, reused = [], {}, set()
    for item in plan['links']:
        check()
        task, aid, src, wr = item['task'], item['assignmentId'], item['source'], item['workRow']
        ev = {'taskKey': item['taskKey'], 'status': task['status'], 'phase': _phase_for_unlinked(task)}
        if aid:
            ev['assignmentId'] = aid
            if src:
                ev['source'] = src
            if hydrate and task['status'] not in _OPEN and wr and wr.get('assignmentId') == aid and wr.get('conversationId'):
                ev['conversationId'] = wr['conversationId']
            row = phase = last = None
            if hydrate and task['status'] in _OPEN:
                if aid in observed:
                    row, phase, last = observed[aid]
                    reused.add(aid)
                else:
                    row = resolved.get(aid)
                    if row is None and aid not in resolved and aid not in batch_answers:
                        row = _linked_row(repo, owner, project, scope, aid, tenant_id, witness=witness)
                    if row is not None:
                        phase = _assignment_phase(svc, row, evidence=batch) if batch is not None else _assignment_phase(svc, row)
                        last = ((_last_evidence(repo, row, evidence=batch) if batch is not None else _last_evidence(repo, row))
                                if phase != 'unknown' or not row.get('execution') else None)
                        if uses.get(aid, 0) > 1 and phase != 'unknown' and last is not None:
                            observed[aid] = (row, phase, last)
            if row is not None:
                ev['conversationId'], ev['phase'] = row['request']['recipientId'], phase
                if last is not None:
                    ev['lastEvidenceAt'] = last
            elif task['status'] in _OPEN:
                ev['phase'] = 'unknown'
        rows.append(ev)
    currents, recheck = {}, None
    for aid in reused:
        check()
        cur = _linked_row(repo, owner, project, scope, aid, tenant_id, witness=witness)
        if cur is not None:
            currents[aid] = cur
    if currents:
        check()
        try:
            recheck = svc.settlement_evidence(list(currents.values()), cancelled=cancelled)
        except Exception:
            logger.debug('Task-board progress recheck batch unavailable', exc_info=True)
    for aid in reused:
        row, phase, last = observed[aid]
        cur = currents.get(aid)
        cp = (_assignment_phase(svc, cur, evidence=recheck) if recheck is not None else _assignment_phase(svc, cur)) if cur is not None else None
        cl = (_last_evidence(repo, cur, evidence=recheck) if recheck is not None else _last_evidence(repo, cur)) if cur is not None else None
        if cur is None or cur != row or cp != phase or cl != last:
            for ev in rows:
                if ev.get('assignmentId') == aid and ev['status'] in _OPEN:
                    ev['phase'] = 'unknown'
                    ev.pop('conversationId', None); ev.pop('lastEvidenceAt', None)
    summary = _rb.invoke('continuation', 'progress_stalled_and_unverified', rows=rows)
    return rows, summary['stalled'], summary['unverified']
