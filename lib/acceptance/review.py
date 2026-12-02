"""Common review mechanics, independent of artifact or Turn lifecycle (Rust-backed)."""

import time

from lib.error_envelope import BadRequest
from lib.server_boot._tail_bridge import call as _tail_call
from lib.storage import StorageError
from .contract import contract
from .dependencies import current_facts, project_dependencies, capture_bindings


class ReviewConflict(Exception):
    """Reload changed requirements, outputs or decisions before deciding."""


def _call_review(op, payload):
    try:
        return _tail_call(op, payload)
    except RuntimeError as exc:
        et = getattr(exc, 'error_type', '')
        if et == 'BadRequest':
            raise BadRequest(exc.message, field=exc.extra.get('field', '')) from None
        if et == 'ReviewConflict':
            raise ReviewConflict(exc.message) from None
        raise


def digest(value):
    return str(_tail_call('acceptance.digest', {'value': value}))


class ReviewRecords:
    def __init__(self, principal, namespace, targets, client, *, operation_prefix=None):
        self.principal = principal
        self.owner = principal.require_owner(context='owner review')
        self.namespace = namespace
        self.client = client
        self.operation_prefix = operation_prefix or namespace
        self.keys = _tail_call('acceptance.record_keys', {
            'owner': self.owner, 'tenant_id': principal.tenant_id, 'targets': targets,
        })

    def payload(self, kind):
        return {'namespace': self.namespace, 'key': self.keys[kind], 'user_id': self.owner}

    def read(self, kind):
        row = self.client().query('record.get', self.payload(kind))
        res = _tail_call('acceptance.verify_read', {
            'row': row, 'owner': self.owner, 'tenant_id': self.principal.tenant_id,
        })
        return res['value'], res['version']

    def put(self, kind, value, revision):
        prepared = _tail_call('acceptance.prepare_put', {
            'key': self.keys[kind], 'value': value, 'revision': revision,
            'owner': self.owner, 'tenant_id': self.principal.tenant_id,
            'max_record_bytes': contract()['x-limits']['maxRecordBytes'],
        })
        body, commit = prepared['value'], prepared['commit']
        try:
            result = self.client(write=True).command('record.put', {
                **self.payload(kind), 'value': body, 'expected_version': revision,
            }, self.operation_prefix + ':' + commit)
        except StorageError as exc:
            if exc.code == 'database_conflict':
                raise ReviewConflict('Review changed; reload before saving') from exc
            if exc.code not in {'database_timeout', 'database_busy', 'database_unavailable'}:
                raise
            committed, version = self.read(kind)
            if version != revision + 1 or committed.get('_commitDigest') != commit:
                raise
            return
        if not isinstance(result, dict) or result.get('version') != revision + 1:
            raise ValueError('Review write was not acknowledged')

    def criteria(self):
        value, revision = self.read('requirements')
        return project_criteria(value, revision)


def project_criteria(requirements, revision):
    return _tail_call('acceptance.project_criteria', {'requirements': requirements, 'revision': revision})


def generate_requirements(command, previous):
    return _call_review('acceptance.generate_requirements', {'command': command, 'previous': previous})


def project_decisions(criteria, decisions, conversation_id, principal, output_current):
    items_map = decisions.get('items', {})
    bindings = [b for item in criteria for b in items_map.get(item['id'], {}).get('factBindings', [])]
    facts = current_facts(conversation_id, principal, bindings)
    deps_by_id = {
        item['id']: project_dependencies((items_map.get(item['id']) or {}).get('factBindings', []), facts)
        for item in criteria
    }
    output_ok = {
        item['id']: bool(output_current(item, items_map[item['id']]))
        for item in criteria if items_map.get(item['id'])
    }
    return _tail_call('acceptance.project_decisions', {
        'criteria': criteria, 'decisions': decisions,
        'dependencies_by_id': deps_by_id, 'output_current_by_id': output_ok,
    })


def review_status(criteria, *, complete=True):
    return str(_tail_call('acceptance.review_status', {'criteria': criteria, 'complete': bool(complete)}))


def save_decision(review, command, criterion, evidence_fields, conversation_id):
    """Admit one owner judgment through the common evidence/CAS boundary."""
    _call_review('acceptance.prepare_decision_save', {'stage': 'pre_read', 'command': command})
    decisions, revision = review.read('decisions')
    _call_review('acceptance.prepare_decision_save', {
        'stage': 'pre_capture', 'command': command, 'criterion': criterion,
        'decisions': decisions, 'revision': revision,
    })
    facts = capture_bindings(conversation_id, review.principal, command.get('factBindings', []))
    updated = _call_review('acceptance.prepare_decision_save', {
        'stage': 'build', 'command': command, 'criterion': criterion,
        'decisions': decisions, 'revision': revision, 'evidence_fields': evidence_fields,
        'captured_facts': facts, 'reviewer': review.principal.subject_id,
        'reviewed_at_ms': int(time.time() * 1000),
    })
    review.put('decisions', updated, revision)
