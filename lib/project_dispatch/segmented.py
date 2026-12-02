"""Owned segmented dispatch snapshots, delta commits and resumable v1 cutover.

Domain admission stays in ProjectDispatchRepository. Queries are passive. A
mutation first freezes v1 by its existing CAS, then copies bounded batches under
the v2 head CAS. Only a complete copy becomes writable. The frozen transport
copy is reclaimed after all evidence exists in v2; the v1 locator remains as a
small fence against old writers and for existing owner/project discovery.

A delta that creates no evidence and decided from no index walk is a document
commit: each written document's own CAS fences it and the project head is not
touched, so Workers recording occurrences never advance the head that index
walks and creations witness.
"""
from __future__ import annotations

from copy import deepcopy
from dataclasses import dataclass
import hashlib
import json
import uuid

from lib.storage.errors import StorageError
from lib.storage.generated_project_dispatch_contract import SPEC
from . import _rust_bridge

FORMAT = 'tofu.project-dispatch-cutover/v2'
FIELDS = {'assignments': 'assignments', 'batches': 'batches',
          'coordinatorSettlements': 'settlements', 'requestBudgets': 'requests',
          'scopeChanges': 'scope_changes'}
ID_FIELDS = {'coordinatorSettlements': 'sourceAttemptId', 'scopeChanges': 'changeId'}


def digest(value):
    return hashlib.sha256(json.dumps(value, ensure_ascii=False, sort_keys=True,
        separators=(',', ':'), allow_nan=False).encode()).hexdigest()


def key(identity):
    return _rust_bridge.call('pd_seg_key', {'identity': identity})


def identity(field, row):
    return row[ID_FIELDS.get(field, 'id')]


def _recovery_metadata(request):
    """Immutable selection hints; never a grant or evidence of lane readiness."""
    return _rust_bridge.call('pd_seg_recovery_metadata', {'request': request})


def _recovery_candidates(page, recipient_key, seen):
    try:
        res = _rust_bridge.call(
            'pd_seg_recovery_candidates',
            {'page': list(page), 'recipient_key': recipient_key, 'seen': list(seen)},
        )
    except ValueError as exc:
        raise StorageError('database_integrity', str(exc)) from exc
    seen.clear()
    seen.update(res['seen'])
    return iter(res['candidates'])


@dataclass
class Snapshot:
    revision: int
    head: dict
    documents: dict
    # Decided from an index walk (a cohort or full read): its commit fences the head.
    walked: bool = False


def selection(*, assignments=(), budgets=(), batches=(), sources=(), scopes=(), first_of_budgets=(),
              latest_budget=False, cohort=True, include_policy=True, dependencies=True):
    """Explicit bounded point/cohort selection; None means a streamed full read.

    ``first_of_budgets`` reads the first assignment of each named request budget
    from the head of its index, never the rest of that cohort. Without
    ``dependencies`` the selected rows' prerequisites are not read: a point
    update whose callback sees only its own row needs none of them.
    """
    return {'assignments': list(assignments), 'requestBudgets': list(budgets),
            'batches': list(batches), 'sources': list(sources),
            'scopeChanges': list(scopes), 'firstOfBudgets': list(first_of_budgets),
            'latest_budget': latest_budget, 'cohort': cohort, 'include_policy': include_policy,
            'dependencies': dependencies}


class SegmentedDispatch:
    def __init__(self, repository):
        self.repo = repository
        self.scope = {'user_id': repository.owner, 'project_path': repository.project}

    def query(self, operation, **payload):
        return self.repo.client().query('project.dispatch.' + operation, {**self.scope, **payload})

    def get_many(self, documents):
        """``query('get')`` of each ``(field, identity)`` document, read in one exchange.

        Each answer is the stored row (or None), or the StorageError its read raised.
        """
        from lib.storage.port import query_many
        documents = list(dict.fromkeys(documents))
        if not documents:
            return {}
        answers = query_many(self.repo.client(), [
            ('project.dispatch.get', {**self.scope,
                'collection': 'head' if field == 'head' and ident == 'root' else FIELDS[field],
                'id': 'root' if field == 'head' and ident == 'root' else key(ident)})
            for field, ident in documents])
        return dict(zip(documents, answers))

    def head(self):
        row = self.query('get', collection='head', id='root')
        if row is None:
            return None
        try:
            _rust_bridge.call(
                'pd_seg_validate_head',
                {
                    'row': row,
                    'owner': self.repo.owner,
                    'project': self.repo.project,
                    'spec_format': SPEC['format'],
                    'format_str': FORMAT,
                },
            )
        except ValueError as exc:
            raise StorageError('database_integrity', str(exc)) from exc
        return row

    def pages(self, prefix):
        for page in self.index_pages(prefix):
            yield from page

    def index_pages(self, prefix):
        """The index rows under ``prefix``, one list per stored page."""
        after = ''
        while True:
            page = self.query('list', collection='indexes', prefix=prefix, after_key=after,
                              limit=SPEC['limits']['pageRows'])
            try:
                checked = _rust_bridge.call('pd_seg_validate_index_page', {
                    'page': page, 'after': after, 'max_rows': SPEC['limits']['pageRows'],
                }, sanitize=True)
            except ValueError as err:
                raise StorageError('database_integrity', str(err)) from err
            if not checked['values']:
                return
            after = checked['after']
            yield checked['values']

    def latest_request_page(self, *, evidence_documents=None):
        """Passive first budget-index page; optionally retain its exact document envelopes."""
        head = self.head()
        if head is None or head['value']['state']['phase'] != 'ready':
            return None, []
        from .repository import _validate_stored_row
        ident = head['value']['state'].get('latestBudgetId')
        if not ident:
            return None, []
        document = self.get_many([('requestBudgets', ident)])['requestBudgets', ident]
        budget_document = document
        if isinstance(document, StorageError):
            raise document
        try:
            env_res = _rust_bridge.call('pd_seg_validate_doc_envelope', {
                'ident': ident, 'expected_id': ((document or {}).get('value') or {}).get('record', {}).get('id', '')
                if isinstance(((document or {}).get('value') or {}).get('record'), dict) else '',
                'envelope': (document or {}).get('value') or {},
                'err_msg': 'Invalid dispatch request document',
            }, sanitize=True)
        except ValueError as err:
            raise StorageError('database_integrity', str(err)) from err
        budget = env_res['record']
        _validate_stored_row(budget, 'coordinatorRequestBudget', ident, decoded=True)
        value = {'binding': deepcopy(self.repo.binding), **{field: [] for field in FIELDS}}
        value['requestBudgets'].append(budget)
        prefix = 'assignments:budget:' + key(budget['id']) + ':'
        page = self.query('list', collection='indexes', prefix=prefix, after_key='',
                          limit=SPEC['limits']['pageRows'])
        try:
            items = _rust_bridge.call('pd_seg_validate_budget_index_page', {
                'page': page, 'repo_key': self.repo.key, 'prefix': prefix,
                'max_rows': SPEC['limits']['pageRows'],
            }, sanitize=True)
        except ValueError as err:
            raise StorageError('database_integrity', str(err)) from err
        documents = self.get_many(('assignments', item['id']) for item in items)
        for item in items:
            document = documents['assignments', item['id']]
            if isinstance(document, StorageError):
                raise document
            env = (document or {}).get('value') or {}
            rec_id = env.get('record', {}).get('id', '') if isinstance(env.get('record'), dict) else ''
            try:
                parsed = _rust_bridge.call('pd_seg_validate_doc_envelope', {
                    'ident': item['id'], 'expected_id': rec_id, 'envelope': env,
                    'expected_seq': item['sequence'],
                    'err_msg': 'Dispatch index has dangling/changed evidence',
                }, sanitize=True)
            except ValueError as err:
                raise StorageError('database_integrity', str(err)) from err
            record = parsed['record']
            _validate_stored_row(record, 'assignment', record['id'], decoded=True)
            if not _rust_bridge.call('pd_seg_index_check_fields', {'record': record, 'budget': budget['id']}):
                raise StorageError('database_integrity', 'Dispatch index belongs to another request')
            value['assignments'].append(deepcopy(record))
        self.repo._check_record(value, segmented=True, decoded=True)
        if evidence_documents is not None:
            evidence_documents['head', 'root'] = head
            evidence_documents['requestBudgets', ident] = budget_document
            evidence_documents.update(documents)
        return budget, value['assignments']

    def _legacy(self):
        from .repository import NAMESPACE
        row = self.repo.client().query('record.get', {'namespace': NAMESPACE, 'key': self.repo.key})
        if row is None:
            return {'binding': deepcopy(self.repo.binding), 'assignments': []}, 0, None
        value = row['value']
        if isinstance(value, dict) and value.get('format') == FORMAT:
            try:
                chk = _rust_bridge.call('pd_seg_check_legacy', {
                    'value': value, 'binding': self.repo.binding, 'format_tag': FORMAT,
                }, sanitize=True)
            except ValueError as err:
                raise StorageError('database_integrity', str(err)) from err
            return chk['original'], row['version'], value
        self.repo._check_record(value)
        return value, row['version'], None

    def load(self, selected=None):
        """Read the selected evidence.

        Each document is read atomically and none is ever removed, so a point
        selection is consistent per document whatever another row's writer
        commits meanwhile. The head is read again only to witness index/count
        walks; a commit from this snapshot is fenced by the CAS it commits
        through (the head's, or each written document's own).
        """
        head = self.head()
        if head is None or head['value']['state']['phase'] == 'copying':
            value, version, marker = self._legacy()
            if value is None:
                raise StorageError('database_integrity', 'Incomplete dispatch migration lost its source')
            self.repo._check_record(value)
            return deepcopy(value), version
        state = head['value']['state']
        documents = {}
        prefetched = {}
        value = {'binding': deepcopy(self.repo.binding), **{field: [] for field in FIELDS}}

        def fetch(field, ident):
            document_key = (field, ident)
            if document_key in documents:
                return documents[document_key]
            row = (prefetched.pop(document_key) if document_key in prefetched
                   else self.query('get', collection=FIELDS[field], id=key(ident)))
            if isinstance(row, StorageError):
                raise row
            if row is not None:
                try:
                    record = _rust_bridge.call('pd_seg_validate_loaded_row', {
                        'field': field, 'ident': ident, 'row': row,
                    }, sanitize=True)
                except ValueError as err:
                    raise StorageError('database_integrity', str(err)) from err
                value[field].append(record)
            documents[document_key] = row
            return row

        def incomplete(message):
            latest = self.head()
            if latest is None or latest['version'] != head['version']:
                raise StorageError('database_conflict', 'Dispatch snapshot advanced', retryable=True)
            raise StorageError('database_integrity', message)

        def indexed_row(field, item, *, budget=None, source=None):
            found = fetch(field, item['id'])
            try:
                _rust_bridge.call('pd_seg_check_indexed_row', {
                    'found': found, 'item': item, 'budget': budget, 'source': source,
                }, sanitize=True)
            except ValueError as err:
                incomplete(str(err))

        def indexed(field, prefix, *, budget=None, source=None):
            count = 0
            for page in self.index_pages(prefix):
                prefetched.update(self.get_many(
                    (field, item['id']) for item in page
                    if (field, item['id']) not in documents and (field, item['id']) not in prefetched))
                for item in page:
                    indexed_row(field, item, budget=budget, source=source)
                    count += 1
            return count

        walked = selected is None
        if selected is None:
            for field, collection in FIELDS.items():
                if indexed(field, collection + ':order:') != state['counts'][field]:
                    incomplete('Dispatch history index is incomplete')
        else:
            selected = deepcopy(selected)
            if selected.get('latest_budget') and state.get('latestBudgetId'):
                selected['requestBudgets'].append(state['latestBudgetId'])
            prefetched.update(self.get_many(
                [(field, ident) for field in FIELDS for ident in selected.get(field, [])]))
            for field in FIELDS:
                for ident in selected.get(field, []):
                    fetch(field, ident)
            if selected.get('cohort', True):
                for ident in selected.get('requestBudgets', []):
                    walked = True
                    count = indexed('assignments', 'assignments:budget:' + key(ident) + ':', budget=ident)
                    try:
                        _rust_bridge.call('pd_seg_check_cohort_count', {
                            'count': count, 'row': documents.get(('requestBudgets', ident)), 'kind': 'budget',
                        }, sanitize=True)
                    except ValueError as err:
                        incomplete(str(err))
            for source in selected.get('sources', []):
                walked = True
                count = indexed('assignments', 'assignments:source:' + key(source) + ':', source=source)
                source_row = self.query('get', collection='source_cohorts', id=key(source))
                try:
                    _rust_bridge.call('pd_seg_check_cohort_count', {
                        'count': count, 'row': source_row, 'kind': 'source', 'source': source,
                    }, sanitize=True)
                except ValueError as err:
                    incomplete(str(err))
                fetch('coordinatorSettlements', source)
            for ident in selected.get('firstOfBudgets', []):
                # Index keys order by sequence, so the first entry is the
                # request's first row: written with it, never moved or removed.
                page = self.query('list', collection='indexes', prefix='assignments:budget:' + key(ident) + ':',
                                  after_key='', limit=1)
                if not isinstance(page, list) or len(page) > 1:
                    raise StorageError('database_integrity', 'Invalid dispatch page')
                if page:
                    indexed_row('assignments', page[0]['value'], budget=ident)
            for batch in value['batches']:
                for ident in batch['assignmentIds']:
                    fetch('assignments', ident)

        # Read only reachable historical dependencies, not every old grant.
        pending = list(value['assignments'])
        if selected is not None and not selected.get('dependencies', True):
            pending = []
        include_policy = selected is None or selected.get('include_policy', True)
        for row in pending:
            fetches = _rust_bridge.call('pd_seg_collect_dep_fetches', {
                'row': row, 'include_policy': include_policy,
            }, sanitize=True)
            for ident in fetches['assignments']:
                if ('assignments', ident) not in documents:
                    found = fetch('assignments', ident)
                    if found:
                        pending.append(found['value']['record'])
            if fetches['settlement']:
                fetch('coordinatorSettlements', fetches['settlement'])
            if fetches['budget']:
                fetch('requestBudgets', fetches['budget'])
        for field in FIELDS:
            value[field].sort(key=lambda row: documents[field, identity(field, row)]['value']['sequence'])
        # Only a creation advances the head, so it invalidates a walk alone.
        # Repositories retry from a fresh head; queries never write or change authority.
        if walked:
            current = self.head()
            if current is None or current['version'] != head['version']:
                raise StorageError('database_conflict', 'Dispatch snapshot advanced', retryable=True)
        self.repo._check_record(value, segmented=True, decoded=True)
        return value, Snapshot(head['version'], deepcopy(state), documents, walked)

    def discover(self, *, recipient_id=None):
        """Passive recovery discovery without a snapshot witness (``repository.discover``).

        Index rows and their documents commit atomically, documents are never
        removed and sequences never change, so each pair is checked alone. Rows
        a concurrent writer appends during the scan may or may not be included;
        fewer index entries than the head counted before the scan is missing
        evidence. Scoped passes materialize only selected documents.
        """
        from .repository import _validate_stored_row
        head = self.head()
        if head is None or head['value']['state']['phase'] == 'copying':
            # The frozen legacy record is one document, consistent by itself.
            value, _ = self.load()
            return (value['assignments'],
                    {row['sourceAttemptId'] for row in value.get('coordinatorSettlements', [])
                     if not row.get('stopReport') or row.get('reportTurnId')})
        counts = head['value']['state']['counts']
        recipient_key = key(recipient_id) if recipient_id is not None else None
        assignments, seen = [], set()
        for page in self.index_pages('assignments:order:'):
            selected = list(_recovery_candidates(page, recipient_key, seen))
            rows = self.get_many(('assignments', item['id']) for item in selected)
            for item in selected:
                row = rows[('assignments', item['id'])]
                if isinstance(row, StorageError):
                    raise row
                try:
                    record = _rust_bridge.call('pd_seg_validate_discover_row', {
                        'item': item, 'row': row,
                    }, sanitize=True)
                except ValueError as err:
                    raise StorageError('database_integrity', str(err)) from err
                _validate_stored_row(record, 'assignment', record['id'], decoded=True)
                if 'recovery' in item and item['recovery'] != _recovery_metadata(record['request']):
                    raise StorageError('database_integrity', 'Dispatch recovery metadata changed')
                assignments.append(record)
        settled, settlement_count = self._settled_sources()
        if len(seen) < counts['assignments'] or settlement_count < counts['coordinatorSettlements']:
            raise StorageError('database_integrity', 'Dispatch history index is incomplete')
        return assignments, settled

    def _settled_sources(self):
        settled, count = set(), 0
        for page in self.index_pages('settlements:order:'):
            stops = self.get_many(('coordinatorSettlements', item['id']) for item in page if item.get('stopReport'))
            for item in page:
                count += 1
                if item.get('stopReport'):
                    row = stops['coordinatorSettlements', item['id']]
                    if isinstance(row, StorageError):
                        raise row
                    try:
                        has_turn = _rust_bridge.call('pd_seg_validate_settled_stop', {
                            'item': item, 'row': row,
                        }, sanitize=True)
                    except ValueError as err:
                        raise StorageError('database_integrity', str(err)) from err
                    if not has_turn:
                        continue
                settled.add(item['id'])
        return settled, count

    def _changes(self, field, row, sequence, *, version=0, new=True, metadata=None):
        return _rust_bridge.call(
            'pd_seg_build_changes',
            {
                'field': field,
                'row': row,
                'sequence': sequence,
                'version': version,
                'is_new': bool(new),
                'metadata': metadata or {},
            },
        )

    def command(self, revision, head, changes, command_id=None, *, turn_witnesses=None):
        result = self.repo.client(write=True).command('project.dispatch.commit', {**self.scope,
            'expected_revision': revision, 'head': head, 'changes': changes,
            **({'turn_witnesses': turn_witnesses} if turn_witnesses else {})},
            command_id or 'project-dispatch-v2:' + uuid.uuid4().hex)
        # This commit is the storage event a pending wake of the project waits for.
        from .pending_wakes import notify_commit
        notify_commit(self.repo.owner, self.repo.project)
        return result

    def document_command(self, changes, command_id=None):
        """Update existing documents under their own CAS; the head stays untouched."""
        result = self.repo.client(write=True).command('project.dispatch.commit', {**self.scope,
            'changes': changes}, command_id or 'project-dispatch-v2:' + uuid.uuid4().hex)
        # The next commit for the pending wakes whose pass reads these documents.
        from .pending_wakes import notify_commit, written_entries
        notify_commit(self.repo.owner, self.repo.project, written_entries(changes))
        return result

    def commit(self, original, value, snapshot, *, fence_documents=(), turn_witnesses=None):
        docs_map = {f'{f}\x1f{ident}': doc for (f, ident), doc in snapshot.documents.items()}
        try:
            plan = _rust_bridge.call(
                'pd_seg_plan_commit',
                {
                    'original': original,
                    'value': value,
                    'snapshot_head': snapshot.head,
                    'snapshot_docs': docs_map,
                    'fence_docs': [[f, ident] for f, ident in fence_documents],
                },
            )
        except ValueError as exc:
            raise StorageError('database_integrity', str(exc)) from exc
        state, changes = plan['state'], plan['changes']
        for source, count in plan['source_additions'].items():
            old = self.query('get', collection='source_cohorts', id=key(source))
            changes.append({'collection': 'source_cohorts', 'id': key(source),
                'expected_version': old['version'] if old else 0,
                'value': {'sourceAttemptId': source, 'assignmentCount': (old['value']['assignmentCount'] if old else 0) + count}})
        if turn_witnesses:
            self.command(snapshot.revision, state, changes, turn_witnesses=turn_witnesses)
        elif state != snapshot.head or snapshot.walked:
            self.command(snapshot.revision, state, changes)
        elif changes:
            self.document_command(changes)

    def ensure_ready(self):
        """One explicit mutation resumes each atomic migration prefix on demand."""
        from .repository import LIMITS, NAMESPACE, ProjectDispatchError
        failures = 0
        frozen = None
        while failures < LIMITS['casAttempts']:
            try:
                current = self.head()
                if current and current['value']['state']['phase'] == 'ready':
                    return
                if frozen is None:
                    original, version, marker = self._legacy()
                    if marker is not None:
                        if original is not None:
                            self.repo._check_record(original)
                        frozen = original, version, marker
                else:
                    original, version, marker = frozen
                if marker is None:
                    marker = {'format': FORMAT, 'binding': deepcopy(self.repo.binding),
                              'sourceVersion': version, 'digest': digest(original), 'original': original}
                    self.repo.client(write=True).command('record.put', {'namespace': NAMESPACE,
                        'key': self.repo.key, 'expected_version': version, 'value': marker},
                        'project-dispatch-freeze:' + uuid.uuid4().hex)
                    continue
                try:
                    plan = _rust_bridge.call('pd_seg_ensure_ready_plan', {
                        'current': current, 'marker': marker, 'has_original': original is not None,
                        'format_tag': FORMAT, 'fields': list(FIELDS),
                    }, sanitize=True)
                except ValueError as err:
                    raise StorageError('database_integrity', str(err)) from err
                state, revision = plan['state'], plan['revision']
                if plan['action'] == 'finish':
                    if original is not None:
                        compact = {**marker, 'original': None}
                        self.repo.client(write=True).command('record.put', {'namespace': NAMESPACE,
                            'key': self.repo.key, 'expected_version': version, 'value': compact},
                            'project-dispatch-cutover:' + uuid.uuid4().hex)
                    state['phase'] = 'ready'
                    self.command(revision, state, [])
                    return
                try:
                    batch = _rust_bridge.call('pd_seg_build_migration_batch', {
                        'original': original, 'state': state, 'fields': list(FIELDS),
                        'max_changes': SPEC['limits']['commitChanges'],
                        'max_bytes': SPEC['limits']['commitBytes'] - SPEC['limits']['headBytes'],
                    })
                except ValueError as exc:
                    raise StorageError('database_integrity', str(exc)) from exc
                self.command(revision, batch['state'], batch['changes'])
            except StorageError as error:
                if error.code != 'database_conflict' and not error.retryable:
                    raise
                frozen = None
                failures += 1
        raise ProjectDispatchError('Concurrent/uncertain dispatch migration; retry the same command')
