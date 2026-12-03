"""Positive request-aware Worker evidence for a current task-board read."""
from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)


def unknown_evidence():
    return _rb.call('continuation', {'action': 'unknown_work_evidence'})


def _phase(view):
    return _rb.call('continuation', {'action': 'work_evidence_phase', 'view': view})


def read_evidence(owner, project, scope, head, *, client, bindings, principal, witness=None,
                  additional_witness=None, cancelled=None):
    from lib.conversations.coordinator_progress import board_task_keys
    from lib.project_dispatch.repository import ProjectDispatchRepository
    from lib.project_dispatch.segmented import SegmentedDispatch
    from lib.project_dispatch.service import HistoryBuildCancelled, ProjectDispatchService
    cancelled = cancelled or (lambda: False)
    def check():
        if cancelled():
            raise HistoryBuildCancelled('Coordinator board read requester disconnected')
    check()
    result = unknown_evidence()
    repo = ProjectDispatchRepository(owner, project, client=client, binding_repository=bindings)
    try:
        documents = {}
        check()
        request, assignments = SegmentedDispatch(repo).latest_request_page(
            evidence_documents=documents if witness is not None else None)
        check()
        if (request is None or request['coordinatorId'] != scope['coordinatorId']
                or request['bindingRevision'] != scope['bindingRevision'] or request['tenant'] != principal.tenant_id):
            return result
        result['requestId'], result['sourceTurnId'] = request['id'], request['authorizationSource']['turnId']
        filtered = _rb.invoke('mailbox_progress_ops', 'filter_work_evidence_linked',
            assignments=assignments, owner=int(owner), tenant_id=principal.tenant_id, project=project,
            scope=scope, request_id=request['id'], board_keys=list(board_task_keys(head)))
        linked = [assignments[i] for i in filtered['indices']]
        check()
        svc = ProjectDispatchService(repo)
        try:
            evidence = svc.settlement_evidence(linked, cancelled=cancelled)
        except Exception:
            logger.debug('Task-board request evidence batch unavailable', exc_info=True)
            evidence = None
        for row, task_keys in zip(linked, filtered['task_keys']):
            check()
            phase = 'unknown'
            try:
                phase = _phase(svc._view(row, settlement_only=True, diagnostic_receipts=True, evidence=evidence))
            except Exception:
                logger.debug('Task-board Worker receipt unavailable', exc_info=True)
            result['rows'].append({'assignmentId': row['id'], 'conversationId': row['request']['recipientId'],
                                   'taskKeys': task_keys, 'phase': phase})
        check()
        from .coordinator_parallel_evidence import read_additional
        if additional := read_additional(repo, scope, head, request['id'], principal, witness=additional_witness):
            result['additionalRequests'] = additional
        check()
        latest = SegmentedDispatch(repo).head()
        if latest is None or latest['value']['state']['phase'] != 'ready' or latest['value']['state'].get('latestBudgetId') != request['id']:
            return unknown_evidence()
        if witness is not None:
            check()
            sel = {('head', 'root'), ('requestBudgets', request['id'])} | {('assignments', r['assignmentId']) for r in result['rows']}
            witness.observe(repo, {i: documents[i] for i in sel})
            witness.observe(repo, {('head', 'root'): latest})
        return result
    except HistoryBuildCancelled:
        raise
    except Exception:
        logger.debug('Task-board request evidence unavailable', exc_info=True)
        return unknown_evidence()
