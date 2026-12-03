"""Positive older-request receipts from one existing newest admission-index page."""
from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger
from lib.storage.errors import StorageError
from lib.storage.generated_project_dispatch_contract import SPEC

logger = get_logger(__name__)
_DEFS = {'assignments': 'assignment', 'requestBudgets': 'coordinatorRequestBudget',
         'coordinatorSettlements': 'coordinatorSettlement'}


def _records(documents):
    from lib.project_dispatch.repository import _validate_stored_row
    from lib.project_dispatch.segmented import identity
    records = {}
    for (field, ident), doc in documents.items():
        if isinstance(doc, StorageError):
            raise doc
        if doc is None:
            records[field, ident] = None
            continue
        env, rec = doc['value'], doc['value']['record']
        if (identity(field, rec) != ident or type(env['sequence']) is not int or env['sequence'] < 1
                or type(doc['version']) is not int or doc['version'] < 1):
            raise ValueError('Changed parallel-request document identity')
        _validate_stored_row(rec, _DEFS[field], ident, decoded=True)
        records[field, ident] = rec
    return records


def _candidates(store, scope, head, latest_id, principal):
    from .coordinator_progress import board_task_keys
    repo = store.repo
    page = store.query('list', collection='indexes', prefix='assignments:order:',
                       after_key='', reverse=True, limit=SPEC['limits']['pageRows'])
    entry_ids = _rb.invoke('conversations_ext', 'validate_parallel_index_page',
        page=page, repo_key=repo.key, page_rows_limit=int(SPEC['limits']['pageRows']))
    documents = store.get_many(('assignments', i) for i in entry_ids)
    records = _records(documents)
    selected = _rb.invoke('conversations_ext', 'filter_parallel_candidates',
        page=page,
        doc_sequences={i: (documents['assignments', i]['value']['sequence'] if documents['assignments', i] is not None else None) for i in entry_ids},
        records={i: records['assignments', i] for i in entry_ids},
        repo_owner=int(repo.owner), repo_project=repo.project, scope=scope, latest_id=latest_id,
        tenant_id=principal.tenant_id, board_keys=list(board_task_keys(head)))
    return documents, records, [(records['assignments', i], b, a) for i, b, a in selected]


def _hydrate(store, scope, head, principal, documents, records, candidates):
    from lib.project_dispatch.service import ProjectDispatchService
    from .coordinator_progress import board_task_keys
    from .coordinator_work_evidence import _phase
    repo, keys = store.repo, set(board_task_keys(head))
    points = store.get_many(pt for _, b, s in candidates for pt in (('requestBudgets', b), ('coordinatorSettlements', s)))
    records.update(_records(points)); documents.update(points)
    svc = ProjectDispatchService(repo)
    try:
        evidence = svc.settlement_evidence([r for r, _, _ in candidates])
    except Exception:
        logger.debug('Older-request evidence batch unavailable', exc_info=True)
        evidence = None
    groups, witnesses = {}, []
    for row, budget_id, source in candidates:
        budget, settlement = records['requestBudgets', budget_id], records['coordinatorSettlements', source]
        if (budget is None or settlement is not None or budget['tenant'] != principal.tenant_id
                or budget['coordinatorId'] != scope['coordinatorId'] or budget['bindingRevision'] != scope['bindingRevision']
                or budget['authorizationSource'] != row['request']['authorizationSource']):
            continue
        value = {'binding': repo.binding, 'assignments': [row], 'requestBudgets': [budget], 'coordinatorSettlements': []}
        try:
            adm = repo._admission(row)
            repo.validate_own(adm, value=value)
            view = svc._view(row, settlement_only=True, diagnostic_receipts=True, evidence=evidence)
            phase = _phase(view)
            repo.validate_own(adm, value=value)
        except Exception:
            logger.debug('Older-request source or receipt unavailable', exc_info=True)
            continue
        if phase in ('ended', 'delivered'):
            continue
        witnesses.append((row, value, view))
        g = groups.setdefault(budget_id, {'requestId': budget_id, 'sourceTurnId': budget['authorizationSource']['turnId'], 'rows': []})
        g['rows'].append({'assignmentId': row['id'], 'conversationId': row['request']['recipientId'],
                          'taskKeys': list(dict.fromkeys(k for k in row['request']['boardTaskKeys'] if k in keys)), 'phase': phase})
    return groups, witnesses


def read_additional(repository, scope, head, latest_id, principal, *, witness=None):
    from lib.project_dispatch.segmented import SegmentedDispatch
    from lib.project_dispatch.service import ProjectDispatchService
    store = SegmentedDispatch(repository)
    try:
        documents, records, candidates = _candidates(store, scope, head, latest_id, principal)
        if not candidates:
            return []
        groups, witnesses = _hydrate(store, scope, head, principal, documents, records, candidates)
        svc = ProjectDispatchService(repository)
        def still_valid(row, value, view):
            repository.validate_own(repository._admission(row), value=value)
            return svc._view(row, settlement_only=True, diagnostic_receipts=True) == view
        if witness is None:
            if any(not still_valid(r, v, vw) for r, v, vw in witnesses) or store.get_many(documents) != documents:
                return []
        else:
            selected = set()
            for row, value, view in witnesses:
                d = row['request']['delegation']
                selected.update({('assignments', row['id']), ('requestBudgets', d['policy']['requestBudgetId']),
                                 ('coordinatorSettlements', d['attemptId'])})
                witness.checks.append(lambda row=row, value=value, view=view: still_valid(row, value, view))
            witness.observe(repository, {i: documents[i] for i in selected})
        return list(groups.values())
    except Exception:
        logger.debug('Older-request subset unavailable', exc_info=True)
        return []
