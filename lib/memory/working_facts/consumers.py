"""Durable task dependencies in the existing owner-scoped record authority.

Pure revision-range state transitions and dependency projections are owned by
the pure-Rust `tofu-memory-cli` engine.
"""
import time

from lib.memory import _rust_bridge as _rb
from lib.memory.user_profile._context import ContextConflictError
from lib.storage import get_storage_client
from .contract import limit, validate
from .repository import FactConflict, FactRepository, FactsUnavailable, digest

NAMESPACE = 'working_fact_consumers_v1'


class ConsumerRepository(FactRepository):
    def __init__(self, conversation_id, principal, task_id):
        if not isinstance(task_id, str) or not 1 <= len(task_id) <= 128:
            raise ValueError('Invalid working fact consumer task identity')
        super().__init__(conversation_id, principal)
        self.key += ':' + digest(task_id)
        self.task_id = task_id

    def payload(self):
        return {**super().payload(), 'namespace': NAMESPACE}

    def read(self):
        value, revision = super().read()
        if revision and value.get('taskId') != self.task_id:
            raise FactsUnavailable('Working fact consumer unavailable')
        return value, revision


def _references(facts):
    return _rb.call('working-facts', {
        'action': 'validate_consumer_references',
        'facts': facts,
        'max_facts': limit('maxFacts'),
    })


def prepare(conversation_id, *, principal, task_id, facts, turn_id='', attempt_id=''):
    """Persist potential consumption before dispatch; source changes remain valid history."""
    references = _references(facts)
    for identity in (turn_id, attempt_id):
        if not isinstance(identity, str) or len(identity) > 128:
            raise ValueError('Invalid working fact execution identity')
    repository = ConsumerRepository(conversation_id, principal, task_id)
    document, version = repository.read()
    try:
        res = _rb.call('working-facts', {
            'action': 'prepare_consumer_state',
            'document': document if version else None,
            'version': version,
            'task_id': task_id,
            'turn_id': turn_id,
            'attempt_id': attempt_id,
            'references': references,
            'max_facts': limit('maxFacts'),
            'now_ms': int(time.time() * 1000),
        })
    except ContextConflictError as exc:
        raise FactConflict(str(exc)) from exc
    if res['changed']:
        repository.put(res['document'], version)


def confirm(conversation_id, *, principal, task_id, facts):
    """Confirm only previously prepared revisions; unknown delivery never self-promotes."""
    references = _references(facts)
    repository = ConsumerRepository(conversation_id, principal, task_id)
    document, version = repository.read()
    try:
        res = _rb.call('working-facts', {
            'action': 'confirm_consumer_state',
            'document': document if version else None,
            'version': version,
            'references': references,
            'now_ms': int(time.time() * 1000),
        })
    except ContextConflictError as exc:
        raise FactConflict(str(exc)) from exc
    if res['changed']:
        repository.put(res['document'], version)


def query(conversation_id, *, principal, cursor='', page_size=None):
    from .service import query_facts
    page_size = limit('consumerPageSize') if page_size is None else page_size
    validate({'cursor': cursor, 'limit': page_size}, 'WorkingFactConsumersQuery')
    scope = FactRepository(conversation_id, principal)
    prefix = scope.key + ':'
    rows = get_storage_client().query('record.list', {
        'namespace': NAMESPACE, 'prefix': prefix, 'after_key': prefix + cursor if cursor else '',
        'limit': page_size + 1, 'user_id': scope.owner})
    view = query_facts(conversation_id, principal=principal)
    current = {row['id']: row for row in view['facts']}
    consumers = []
    for row in rows[:page_size]:
        document = row['value']
        if (document.get('owner') != scope.owner or document.get('tenant') != scope.tenant
                or document.get('conversationId') != conversation_id
                or row['key'] != prefix + digest(document.get('taskId'))):
            raise FactsUnavailable('Working fact consumer unavailable')
        consumers.append(_rb.call('working-facts', {
            'action': 'project_consumer_dependencies',
            'document': document,
            'current_facts': current,
        }))
    return {'schemaVersion': 1, 'conversationId': conversation_id, 'factsRevision': view['revision'],
        'coverage': 'admitted_working_fact_context_since_enablement',
        'consumers': consumers, 'nextCursor': rows[page_size - 1]['key'][len(prefix):] if len(rows) > page_size else '',
        'semantics': 'prepared_and_provider_confirmed_dependencies_not_task_acceptance'}
