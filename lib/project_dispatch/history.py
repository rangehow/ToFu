"""Passive bounded assignment history over the selected semantic authority.

Ordering follows immutable admission sequence, not task completion time. Cursors
are owned index keys and work through legacy cutover because copied assignments
keep their original array order. A page is one index range plus point documents,
so a birth committing during its build never tears it. This module creates no
index or task.
A page also returns the loaded dispatch value its rows came from (``snapshot``);
it holds every row's reachable prerequisites, so one build evaluates dependency
states without reloading. ``RecipientOrigins`` reads catalog provenance from the
same admission order.
"""
from copy import deepcopy
from dataclasses import dataclass
import threading
from types import MappingProxyType
import weakref

from lib.storage.errors import StorageError
from lib.storage.generated_project_dispatch_contract import SPEC
from . import _rust_bridge
from .repository import CONTRACT, LIMITS, ProjectDispatchError
from .segmented import SegmentedDispatch, Snapshot, selection

PAGE_ROWS = CONTRACT['$defs']['historyPage']['properties']['assignments']['maxItems']
ID_CHARACTERS = CONTRACT['$defs']['id']['maxLength']


def page(repository, cursor=None):
    prefix = repository.key + ':indexes:assignments:order:'
    parsed = _rust_bridge.call('pd_hist_parse_cursor', {'cursor': cursor, 'prefix': prefix})
    after, reverse = parsed['after'], parsed['reverse']
    store = SegmentedDispatch(repository)
    for _ in range(LIMITS['casAttempts']):
        head = store.head() if repository.storage_version == 2 else None
        if head is None or head['value']['state']['phase'] == 'copying':
            if repository.storage_version == 2:
                # Read the bounded frozen source directly. A concurrent cutover
                # must never fall through into a full segmented history scan or
                # synthesize array positions for newly allocated sequence gaps.
                value, _, _ = store._legacy()
                if value is None:
                    latest = store.head()
                    if latest is None or latest['value']['state']['phase'] == 'copying':
                        raise StorageError('database_integrity', 'History cutover lost its source')
                    continue
                repository._check_record(value)
            else:
                value, _ = repository._load()
            rows = _rust_bridge.call('pd_hist_legacy_page', {
                'assignments': value['assignments'], 'prefix': prefix,
                'after': after, 'reverse': reverse, 'page_rows': PAGE_ROWS,
            })
        else:
            rows = store.query('list', collection='indexes', prefix='assignments:order:',
                               reverse=reverse, after_key=after, limit=PAGE_ROWS + 1)
            selected = [item['value']['id'] for item in rows[:PAGE_ROWS]]
            # A point selection is consistent per document, and listed index rows and
            # sequences never change, so a birth committing meanwhile (the only commit
            # that moves the head) cannot tear the page and is no reason to read it again.
            value, snapshot = repository._load(selection(assignments=selected, cohort=False, include_policy=False))
            if not isinstance(snapshot, Snapshot):
                continue
            documents = {row['id']: row for row in value['assignments']}
            for item in rows[:PAGE_ROWS]:
                ident = item['value']['id']
                stored = snapshot.documents.get(('assignments', ident))
                if not stored or stored['value']['sequence'] != item['value']['sequence']:
                    raise StorageError('database_integrity', 'History index lost assignment evidence')
                item['row'] = documents[ident]
        has_more = len(rows) > PAGE_ROWS
        rows = rows[:PAGE_ROWS]
        if not reverse:
            rows.reverse()
        cursors = _rust_bridge.call(
            'pd_hist_page_cursors',
            {
                'keys': [item['key'] for item in rows],
                'reverse': reverse,
                'after': after,
                'has_more': has_more,
            },
        )
        return {
            'rows': [deepcopy(item['row']) for item in rows],
            'olderCursor': cursors['olderCursor'],
            'rowOlderCursors': cursors['rowOlderCursors'],
            'newerCursor': cursors['newerCursor'],
            'snapshot': value,
        }
    raise ProjectDispatchError('Concurrent history changes; retry the same page')


def _provenance(request):
    """``(recipient, coordinator)`` of a delegated request; None for a Coordinator's own."""
    try:
        pair = _rust_bridge.call(
            'pd_hist_provenance', {'request': request, 'max_id_len': ID_CHARACTERS}
        )
    except ValueError as error:
        raise StorageError('database_integrity', str(error)) from error
    return None if pair is None else (pair[0], pair[1])


@dataclass(frozen=True)
class _Consumed:
    client: weakref.ref
    after: str
    count: int
    origins: MappingProxyType


class RecipientOrigins:
    """Recipient → original Coordinator, reading each admission once.

    A Worker's origin is the Coordinator of its oldest delegated admission.
    Requests are immutable after admission and an order index commits with its
    document, so consumed admissions never change and a read needs no snapshot
    fence: a concurrent writer cannot make it retry or fail. The head's
    assignment count is the freshness witness. Equal to the consumed count, a
    read is that one head query; larger, it reads only the newer admissions;
    smaller (a replaced history), or under another storage client, it starts
    over. A legacy-phase record is bounded by its own contract and read whole.
    Retention is one mapping per owned project read, holding each delegated
    recipient once, replaced when a later read starts over.
    """

    def __init__(self):
        self._lock = threading.Lock()
        self._consumed = {}

    def read(self, repository):
        scope = (repository.owner, repository.project)
        client = repository.client()
        with self._lock:
            stored = self._consumed.get(scope)
        store = SegmentedDispatch(repository)
        head = store.head() if repository.storage_version == 2 else None
        if head is None or head['value']['state']['phase'] == 'copying':
            value = store._legacy()[0] if repository.storage_version == 2 else repository._load()[0]
            if value is not None:
                origins = {}
                for row in value['assignments']:
                    pair = _provenance(row.get('request'))
                    if pair:
                        origins.setdefault(*pair)
                return MappingProxyType(origins)
            # Only a completed cutover reclaims the frozen source.
            head = store.head()
            if head is None or head['value']['state']['phase'] == 'copying':
                raise StorageError('database_integrity', 'History cutover lost its source')
        expected = head['value']['state']['counts']['assignments']
        consumed = stored
        if consumed is None or consumed.client() is not client or consumed.count > expected:
            consumed = _Consumed(weakref.ref(client), '', 0, MappingProxyType({}))
        after, count, added = consumed.after, consumed.count, {}
        while count < expected:
            rows = store.query('list', collection='indexes', prefix='assignments:order:',
                               after_key=after, limit=SPEC['limits']['pageRows'])
            try:
                page = [tuple(item) for item in _rust_bridge.call('pd_hist_validate_index_page', {
                    'rows': rows, 'after': after, 'max_page_rows': SPEC['limits']['pageRows'],
                }, sanitize=True)]
            except ValueError as exc:
                raise StorageError('database_integrity', str(exc)) from exc
            # One pipelined exchange per page, not one round trip per admission:
            # the cold first read of one project is on the office's page-load
            # path, where N sequential reads across several projects exhausted
            # the browser's 12 s coordination deadline (2026-11-26).
            documents = store.get_many([('assignments', ident) for _, ident, _ in page])
            for row_key, ident, sequence in page:
                found = documents[('assignments', ident)]
                if isinstance(found, StorageError):
                    raise found
                envelope = found.get('value') if isinstance(found, dict) else None
                record = envelope.get('record') if isinstance(envelope, dict) else None
                if (not isinstance(record, dict) or record.get('id') != ident
                        or envelope.get('sequence') != sequence):
                    raise StorageError('database_integrity', 'History index lost assignment evidence')
                pair = _provenance(record.get('request'))
                if pair and pair[0] not in consumed.origins:
                    added.setdefault(*pair)
                after, count = row_key, count + 1
        if consumed is stored and count == consumed.count:
            return consumed.origins
        fresh = _Consumed(weakref.ref(client), after, count,
                          MappingProxyType({**consumed.origins, **added}))
        with self._lock:
            current = self._consumed.get(scope)
            if current is stored or current.client() is not client or current.count < count:
                self._consumed[scope] = fresh
        return fresh.origins


# Shared across requests only where a composition root passes it explicitly.
PROCESS_RECIPIENT_ORIGINS = RecipientOrigins()
