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

FORMAT = 'tofu.project-dispatch-cutover/v2'
FIELDS = {'assignments': 'assignments', 'batches': 'batches',
          'coordinatorSettlements': 'settlements', 'requestBudgets': 'requests',
          'scopeChanges': 'scope_changes'}
ID_FIELDS = {'coordinatorSettlements': 'sourceAttemptId', 'scopeChanges': 'changeId'}


def digest(value):
    return hashlib.sha256(json.dumps(value, ensure_ascii=False, sort_keys=True,
        separators=(',', ':'), allow_nan=False).encode()).hexdigest()


def key(identity):
    return hashlib.sha256(identity.encode()).hexdigest()


def identity(field, row):
    return row[ID_FIELDS.get(field, 'id')]


def _recovery_metadata(request):
    """Immutable selection hints; never a grant or evidence of lane readiness."""
    delegation = request.get('delegation') or {}
    return {'recipientKey': key(request['recipientId']),
            'continuation': bool(delegation.get('policy', {}).get('continuation'))}


def _recovery_candidates(page, recipient_key, seen):
    for item in page:
        ident = item['id']
        if ident in seen:
            raise StorageError('database_integrity', 'Duplicate dispatch assignment index')
        seen.add(ident)
        # Old index rows are unknown, not negative evidence. Coordinator
        # requests are project-wide even when this Worker pass is not.
        metadata = item.get('recovery')
        if (recipient_key is None or not isinstance(metadata, dict)
                or metadata.get('continuation') is not False
                or not isinstance(metadata.get('recipientKey'), str)
                or metadata['recipientKey'] == recipient_key):
            yield item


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
        value = row.get('value') or {}
        if (value.get('format') != SPEC['format'] or value.get('owner') != self.repo.owner
                or value.get('projectPath') != self.repo.project or not isinstance(value.get('state'), dict)
                or type(row.get('version')) is not int or row['version'] < 1):
            raise StorageError('database_integrity', 'Invalid owned dispatch head')
        state = value['state']
        if (state.get('format') != FORMAT or state.get('phase') not in ('copying', 'copied', 'ready')
                or type(state.get('nextSequence')) is not int or state['nextSequence'] < 0
                or not isinstance(state.get('counts'), dict) or set(state['counts']) != set(FIELDS)
                or any(type(count) is not int or count < 0 for count in state['counts'].values())):
            raise StorageError('database_integrity', 'Invalid dispatch migration state')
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
            if not isinstance(page, list) or len(page) > SPEC['limits']['pageRows']:
                raise StorageError('database_integrity', 'Invalid dispatch page')
            if not page:
                return
            for row in page:
                if not isinstance(row.get('key'), str) or row['key'] <= after:
                    raise StorageError('database_integrity', 'Invalid dispatch page cursor')
                after = row['key']
            yield [row['value'] for row in page]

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
        envelope = (document or {}).get('value') or {}
        budget = envelope.get('record')
        if (not isinstance(budget, dict) or budget.get('id') != ident
                or type(envelope.get('sequence')) is not int or envelope['sequence'] < 1):
            raise StorageError('database_integrity', 'Invalid dispatch request document')
        _validate_stored_row(budget, 'coordinatorRequestBudget', ident, decoded=True)
        value = {'binding': deepcopy(self.repo.binding), **{field: [] for field in FIELDS}}
        value['requestBudgets'].append(budget)
        prefix = 'assignments:budget:' + key(budget['id']) + ':'
        page = self.query('list', collection='indexes', prefix=prefix, after_key='',
                          limit=SPEC['limits']['pageRows'])
        if not isinstance(page, list) or len(page) > SPEC['limits']['pageRows']:
            raise StorageError('database_integrity', 'Invalid dispatch page')
        seen, after = set(), ''
        for entry in page:
            item = entry.get('value')
            if (not isinstance(item, dict) or not isinstance(item.get('id'), str)
                    or type(item.get('sequence')) is not int or item['sequence'] < 1
                    or item['id'] in seen
                    or entry.get('key') != self.repo.key + ':indexes:' + prefix + f"{item['sequence']:020d}"
                    or entry['key'] <= after):
                raise StorageError('database_integrity', 'Invalid dispatch budget index')
            seen.add(item['id'])
            after = entry['key']
        documents = self.get_many(('assignments', entry['value']['id']) for entry in page)
        for entry in page:
            item = entry['value']
            document = documents['assignments', item['id']]
            if isinstance(document, StorageError):
                raise document
            envelope = (document or {}).get('value') or {}
            record = envelope.get('record')
            if (not isinstance(record, dict) or record.get('id') != item['id']
                    or type(envelope.get('sequence')) is not int
                    or envelope['sequence'] != item['sequence']):
                raise StorageError('database_integrity', 'Dispatch index has dangling/changed evidence')
            _validate_stored_row(record, 'assignment', record['id'], decoded=True)
            if record['request'].get('delegation', {}).get('policy', {}).get('requestBudgetId') != budget['id']:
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
            if value.get('binding') != self.repo.binding:
                raise StorageError('database_integrity', 'Dispatch cutover owner changed')
            original = value.get('original')
            if original is not None and digest(original) != value.get('digest'):
                raise StorageError('database_integrity', 'Dispatch frozen evidence changed')
            return original, row['version'], value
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
                envelope = row.get('value') or {}
                record = envelope.get('record')
                if (not isinstance(record, dict) or identity(field, record) != ident
                        or type(envelope.get('sequence')) is not int or envelope['sequence'] < 1):
                    raise StorageError('database_integrity', 'Dispatch document identity/order changed')
                value[field].append(deepcopy(record))
            documents[document_key] = row
            return row

        def incomplete(message):
            latest = self.head()
            if latest is None or latest['version'] != head['version']:
                raise StorageError('database_conflict', 'Dispatch snapshot advanced', retryable=True)
            raise StorageError('database_integrity', message)

        def indexed_row(field, item, *, budget=None, source=None):
            found = fetch(field, item['id'])
            if not found or found['value']['sequence'] != item['sequence']:
                incomplete('Dispatch index has dangling/changed evidence')
            delegation = found['value']['record'].get('request', {}).get('delegation') or {}
            if (budget is not None and delegation.get('policy', {}).get('requestBudgetId') != budget
                    or source is not None and delegation.get('attemptId') != source):
                incomplete('Dispatch index belongs to another request')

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
                    budget = documents.get(('requestBudgets', ident))
                    expected = budget['value'].get('assignmentCount') if budget else 0
                    if type(expected) is not int or count != expected:
                        incomplete('Request allowance index is incomplete')
            for source in selected.get('sources', []):
                walked = True
                count = indexed('assignments', 'assignments:source:' + key(source) + ':', source=source)
                source_row = self.query('get', collection='source_cohorts', id=key(source))
                expected = source_row['value'].get('assignmentCount') if source_row else 0
                if (type(expected) is not int or count != expected
                        or source_row and source_row['value'].get('sourceAttemptId') != source):
                    incomplete('Source allowance index is incomplete')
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
        for row in pending:
            refs = list(row['request'].get('dependencies', []))
            if row['request'].get('reworkOf'):
                refs.append(row['request']['reworkOf'])
            for ref in refs:
                ident = ref['assignmentId']
                if ('assignments', ident) not in documents:
                    found = fetch('assignments', ident)
                    if found:
                        pending.append(found['value']['record'])
            delegation = row['request'].get('delegation') or {}
            if delegation and (selected is None or selected.get('include_policy', True)):
                fetch('coordinatorSettlements', delegation['attemptId'])
                budget = delegation['policy'].get('requestBudgetId')
                if budget:
                    fetch('requestBudgets', budget)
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
                envelope = (row or {}).get('value') or {}
                record = envelope.get('record')
                if (not isinstance(record, dict) or record.get('id') != item['id']
                        or envelope.get('sequence') != item['sequence']):
                    raise StorageError('database_integrity', 'Dispatch index has dangling/changed evidence')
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
                    record = ((row or {}).get('value') or {}).get('record') or {}
                    if record.get('sourceAttemptId') != item['id'] or not record.get('stopReport'):
                        raise StorageError('database_integrity', 'Dispatch stop report evidence is missing')
                    if not record.get('reportTurnId'):
                        continue
                settled.add(item['id'])
        return settled, count

    def _changes(self, field, row, sequence, *, version=0, new=True, metadata=None):
        ident = identity(field, row)
        collection = FIELDS[field]
        result = [{'collection': collection, 'id': key(ident), 'expected_version': version,
                   'value': {**(metadata or {}), 'sequence': sequence, 'record': deepcopy(row)}}]
        if new:
            prefixes = [collection + ':order:']
            if field == 'assignments':
                delegation = row['request'].get('delegation') or {}
                if delegation:
                    prefixes.append('assignments:source:' + key(delegation['attemptId']) + ':')
                    budget = delegation['policy'].get('requestBudgetId')
                    if budget:
                        prefixes.append('assignments:budget:' + key(budget) + ':')
            for prefix in prefixes:
                index = {'id': ident, 'sequence': sequence}
                if prefix == 'assignments:order:':
                    index['recovery'] = _recovery_metadata(row['request'])
                if field == 'coordinatorSettlements' and row.get('stopReport') and not row.get('reportTurnId'):
                    index['stopReport'] = True
                result.append({'collection': 'indexes', 'id': prefix + f'{sequence:020d}',
                               'expected_version': 0, 'value': index})
        return result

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
        state = deepcopy(snapshot.head)
        changes = []
        budget_additions, source_additions = {}, {}
        for field in FIELDS:
            old = {identity(field, row): row for row in original.get(field, [])}
            updated = {identity(field, row): row for row in value.get(field, [])}
            if old.keys() - updated.keys():
                raise StorageError('database_integrity', 'Dispatch evidence cannot be removed')
            for ident, row in updated.items():
                if old.get(ident) == row:
                    continue
                stored = snapshot.documents.get((field, ident))
                if stored:
                    if field == 'assignments' and row['request'] != old[ident]['request']:
                        raise StorageError('database_integrity', 'Dispatch assignment request is immutable')
                    sequence, version = stored['value']['sequence'], stored['version']
                else:
                    state['nextSequence'] += 1
                    state['counts'][field] += 1
                    sequence, version = state['nextSequence'], 0
                    if field == 'requestBudgets':
                        state['latestBudgetId'] = ident
                    if field == 'assignments' and (delegation := row['request'].get('delegation')):
                        source = delegation['attemptId']
                        source_additions[source] = source_additions.get(source, 0) + 1
                        budget = delegation['policy'].get('requestBudgetId')
                        if budget:
                            budget_additions[budget] = budget_additions.get(budget, 0) + 1
                metadata = stored['value'] if stored else {'assignmentCount': 0} if field == 'requestBudgets' else {}
                changes.extend(self._changes(field, row, sequence, version=version, new=stored is None, metadata=metadata))
        for budget, count in budget_additions.items():
            old = snapshot.documents.get(('requestBudgets', budget))
            if old is None:
                raise StorageError('database_integrity', 'Delegation has no owned budget document')
            existing = next((item for item in changes if item['collection'] == 'requests' and item['id'] == key(budget)), None)
            if existing is None:
                existing = {'collection': 'requests', 'id': key(budget), 'expected_version': old['version'], 'value': deepcopy(old['value'])}
                changes.append(existing)
            existing['value']['assignmentCount'] = old['value']['assignmentCount'] + count
        for source, count in source_additions.items():
            old = self.query('get', collection='source_cohorts', id=key(source))
            changes.append({'collection': 'source_cohorts', 'id': key(source),
                'expected_version': old['version'] if old else 0,
                'value': {'sourceAttemptId': source, 'assignmentCount': (old['value']['assignmentCount'] if old else 0) + count}})
        written = {(item['collection'], item['id']) for item in changes}
        for field, ident in fence_documents:
            collection, doc_id = FIELDS[field], key(ident)
            if (collection, doc_id) not in written:
                witness = snapshot.documents[field, ident]
                changes.append({'collection': collection, 'id': doc_id,
                                'expected_version': witness['version'], 'value': witness['value']})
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
                if current and current['value']['state']['legacyDigest'] != marker['digest']:
                    raise StorageError('database_integrity', 'Dispatch migration source changed')
                state = (deepcopy(current['value']['state']) if current else {
                    'format': FORMAT, 'phase': 'copying', 'legacyDigest': marker['digest'],
                    'nextSequence': 0, 'copiedRows': 0, 'counts': {field: 0 for field in FIELDS}})
                revision = current['version'] if current else 0
                if state['phase'] == 'copied':
                    # Durable v2 copies exist before the frozen transport copy
                    # is dropped. Restart at either side of this fence is safe.
                    if original is not None:
                        compact = {**marker, 'original': None}
                        self.repo.client(write=True).command('record.put', {'namespace': NAMESPACE,
                            'key': self.repo.key, 'expected_version': version, 'value': compact},
                            'project-dispatch-cutover:' + uuid.uuid4().hex)
                    state['phase'] = 'ready'
                    self.command(revision, state, [])
                    return
                if original is None:
                    raise StorageError('database_integrity', 'Dispatch import lost frozen evidence')
                records = [(field, row) for field in FIELDS for row in original.get(field, [])]
                sources = {}
                for row in original['assignments']:
                    delegation = row['request'].get('delegation') or {}
                    if delegation:
                        source = delegation['attemptId']
                        sources[source] = sources.get(source, 0) + 1
                records.extend(('source_cohorts', {'sourceAttemptId': source, 'assignmentCount': count})
                               for source, count in sources.items())
                cursor = state['copiedRows']
                if type(cursor) is not int or not 0 <= cursor <= len(records):
                    raise StorageError('database_integrity', 'Dispatch import cursor changed')
                changes, byte_count = [], 0
                while cursor < len(records):
                    field, row = records[cursor]
                    if field == 'source_cohorts':
                        proposed = [{'collection': field, 'id': key(row['sourceAttemptId']), 'expected_version': 0, 'value': row}]
                    else:
                        metadata = {}
                        if field == 'requestBudgets':
                            metadata['assignmentCount'] = sum(1 for item in original['assignments']
                                if item['request'].get('delegation', {}).get('policy', {}).get('requestBudgetId') == row['id'])
                        proposed = self._changes(field, row, state['nextSequence'] + 1, metadata=metadata)
                    size = len(json.dumps(proposed, ensure_ascii=False).encode())
                    if changes and (len(changes) + len(proposed) > SPEC['limits']['commitChanges']
                                    or byte_count + size > SPEC['limits']['commitBytes'] - SPEC['limits']['headBytes']):
                        break
                    changes.extend(proposed); byte_count += size
                    state['nextSequence'] += 1; cursor += 1
                    if field in FIELDS:
                        state['counts'][field] += 1
                    if field == 'requestBudgets':
                        state['latestBudgetId'] = row['id']
                state['copiedRows'] = cursor
                if cursor == len(records):
                    state['phase'] = 'copied'
                self.command(revision, state, changes)
            except StorageError as error:
                if error.code != 'database_conflict' and not error.retryable:
                    raise
                frozen = None
                failures += 1
        raise ProjectDispatchError('Concurrent/uncertain dispatch migration; retry the same command')
