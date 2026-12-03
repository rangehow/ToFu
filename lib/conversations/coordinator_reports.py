"""Coordinator reports use canonical Turns plus one small attention projection."""
from __future__ import annotations

import json
import uuid
from copy import deepcopy
from functools import lru_cache
from pathlib import Path

from lib.agent_core.storage_errors import StorageError
from lib.conversations import _rust_bridge as _rb
from lib.conversations.project_coordination import ProjectCoordinationRepository
from lib.conversations.project_identity import normalize_project_path, project_channel_key
from lib.identity import require_user_id

CONTRACT = json.loads((Path(__file__).resolve().parents[2] / 'contracts/project_coordination_v1.schema.json').read_text())
POLICY = CONTRACT['reporting']


@lru_cache(maxsize=8)
def _validator(definition):
    from jsonschema import Draft202012Validator
    return Draft202012Validator({'$schema': CONTRACT['$schema'], '$defs': CONTRACT['$defs'], '$ref': '#/$defs/' + definition})


def validate_report(value, definition):
    if next(_validator(definition).iter_errors(value), None) is not None:
        raise ValueError('Invalid Coordinator report ' + definition)
    json.dumps(value, ensure_ascii=False).encode('utf-8')
    return value


def _digest(value):
    return _rb.call('project_domain', {'action': 'report_digest', 'value': value})


def _head_key(owner, project):
    return _rb.invoke('project_domain', 'report_head_key', owner=int(owner), project=project)


def _intent_key(scope, request):
    return _rb.invoke('project_domain', 'report_intent_key', scope=scope, idempotency_key=request['idempotency_key'])


class CoordinatorReports:
    def __init__(self, owner, project, *, client=None, bindings=None, append_turn=None, get_turn=None, notify=None, relay=None):
        self.owner = require_user_id(owner, context='Coordinator reports')
        if not isinstance(project, str) or not project.strip() or len(project) > 4096:
            raise ValueError('Project path is required')
        self.project = normalize_project_path(project.strip())
        self.key = _head_key(self.owner, self.project)
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self.client = client
        self.bindings = bindings if bindings is not None else ProjectCoordinationRepository(self.owner, client=client)
        self.append_turn, self.get_turn = append_turn, get_turn
        self.notify = notify if notify is not None else self._notify
        self.relay = relay

    def _scope(self, expected=None):
        binding = self.bindings.read(self.project)
        if binding['availability'] != 'available':
            if expected is not None:
                raise PermissionError('Coordinator is unavailable')
            return None, binding
        scope = {'owner': self.owner, 'projectPath': self.project,
                 'coordinatorId': binding['conversationId'], 'bindingRevision': binding['revision']}
        if expected is not None and scope != expected:
            raise PermissionError('Coordinator binding changed')
        return scope, binding

    def _record(self, namespace, key, definition):
        row = self.client().query('record.get', {'namespace': namespace, 'key': key})
        if row is not None:
            try:
                validate_report(row['value'], definition)
                _rb.invoke('domain_batch2_ops', 'validate_report_record_meta',
                    row=row, owner=int(self.owner), project=self.project, definition=definition)
            except StorageError:
                raise
            except (KeyError, TypeError, ValueError) as exc:
                raise StorageError('database_integrity', 'Invalid Coordinator report record') from exc
        return row

    def _put(self, namespace, key, value, version):
        return self.client(write=True).command('record.put', {
            'namespace': namespace, 'key': key, 'value': value, 'expected_version': version,
        }, 'coordinator-report-cas:' + uuid.uuid4().hex)

    def _delete_intent(self, key, version):
        self.client(write=True).command('record.delete', {
            'namespace': POLICY['pendingNamespace'], 'key': key, 'expected_version': version,
        }, 'coordinator-report-retire:' + uuid.uuid4().hex)

    def _retain_intent(self, scope, request):
        key, value = _intent_key(scope, request), {'scope': scope, 'request': deepcopy(request)}
        for attempt in range(POLICY['casAttempts'] + 1):
            self._scope(scope)
            row = self._record(POLICY['pendingNamespace'], key, 'reportIntent')
            if row:
                if row['value'] != value:
                    raise ValueError('Report idempotency key was reused with different content')
                return key, row
            if attempt == POLICY['casAttempts']:
                break
            try:
                self._put(POLICY['pendingNamespace'], key, value, 0)
            except StorageError as exc:
                if exc.code != 'database_conflict' and not exc.retryable:
                    raise
        raise StorageError('database_conflict', 'Report publication is concurrent; retry the same key')

    @staticmethod
    def _content(request):
        return request['title'] + '\n\n' + request['message']

    def publish(self, scope, request, *, files=(), tasks=()):
        validate_report(scope, 'reportScope')
        validate_report(request, 'reportRequest')
        if not request['title'].strip() or not request['message'].strip() or not request['idempotency_key'].strip():
            raise ValueError('Report title, message and idempotency key must not be blank')
        self._scope(scope)
        key, intent = self._retain_intent(scope, request)
        return self._deliver(key, intent, files=files, tasks=tasks)

    def _deliver(self, key, intent, *, files=(), tasks=()):
        value = intent['value']; scope, request = value['scope'], value['request']
        validate_report(value, 'reportIntent')
        if type(intent['version']) is not int or intent['version'] < 1:
            raise StorageError('database_integrity', 'Invalid report intent version')
        if key != _intent_key(scope, request):
            raise StorageError('database_integrity', 'Report intent identity changed')
        self._scope(scope)
        from lib.turn_lifecycle import LifecycleConflict, append_settled_turn
        append_turn = self.append_turn or append_settled_turn
        try:
            turn = append_turn(scope['coordinatorId'], user_id=self.owner,
                command_id='coordinator-report:' + _digest([scope, request['idempotency_key']]),
                actor='assistant', kind='coordinator_report.' + request['kind'],
                projection={'content': self._content(request), 'origin': {'initiator': 'brain'}})['turn']
        except LifecycleConflict as exc:
            if exc.code != 'database_conflict':
                raise
            self._delete_intent(key, intent['version'])
            raise ValueError('Report idempotency key conflicts with its original message') from exc
        check = _rb.invoke('domain_batch2_ops', 'validate_report_deliver_turn', scope=scope, request=request, turn=turn)
        if not check['matches']:
            self._delete_intent(key, intent['version'])
            raise ValueError('Report idempotency key conflicts with its original message')
        pointer = validate_report(check['pointer'], 'reportPointer')
        self._change_head(scope, pointer=pointer)
        from lib.conversations.lead_deliverables import notify
        notify(self.owner, scope['coordinatorId'], self.project)
        self._relay(scope, request, turn['turnId'], files, tasks)
        self._delete_intent(key, intent['version'])
        self._hint(scope['coordinatorId'])
        return {'conversationId': scope['coordinatorId'], 'turnId': turn['turnId'], 'published': True}

    def _change_head(self, scope, *, pointer=None, read_id=None):
        for _ in range(POLICY['casAttempts']):
            self._scope(scope)
            row = self._record(POLICY['headNamespace'], self.key, 'reportHead')
            res = _rb.invoke('conversations_ext', 'compute_report_head_change',
                original=row['value'] if row else None, scope=scope, pointer=pointer, read_id=read_id)
            if not res['changed']:
                return
            current = validate_report(res['current'], 'reportHead')
            try:
                self._put(POLICY['headNamespace'], self.key, current, row['version'] if row else 0)
                return
            except StorageError as exc:
                if exc.code != 'database_conflict' and not exc.retryable:
                    raise
        raise StorageError('database_conflict', 'Report attention changed; refresh before retrying')

    def latest(self, binding):
        scope = {'owner': self.owner, 'projectPath': self.project,
                 'coordinatorId': binding['conversationId'], 'bindingRevision': binding['revision']}
        row = self._record(POLICY['headNamespace'], self.key, 'reportHead')
        if not row or row['value']['scope'] != scope:
            return None
        head = row['value']
        return {**head['latest'], 'unread': head['latest']['ordinal'] > head['readOrdinal']}

    def read(self):
        scope, binding = self._scope()
        result = {'projectPath': self.project, 'conversationId': binding['conversationId'],
                  'bindingRevision': binding['revision'], 'latest': None, 'unread': False}
        if scope is None:
            return result
        row = self._record(POLICY['headNamespace'], self.key, 'reportHead')
        if not row or row['value']['scope'] != scope:
            return result
        head, pointer = row['value'], row['value']['latest']
        from lib.turn_lifecycle import LifecycleNotFound, get_turn as _default_get_turn
        try:
            turn = (self.get_turn or _default_get_turn)(scope['coordinatorId'], pointer['turnId'], user_id=self.owner)
        except LifecycleNotFound:
            turn = None
        self._scope(scope)
        if turn is None:
            return result
        limit = CONTRACT['$defs']['reportState']['properties']['latest']['anyOf'][1]['properties']['translatedTitle']['maxLength']
        fmt = _rb.invoke('conversations_ext', 'format_report_read_latest',
                         scope=scope, head=head, turn=turn, translated_limit=int(limit))
        result['latest'], result['unread'] = fmt['latest'], fmt['unread']
        return validate_report(result, 'reportState')

    def mark_read(self, request):
        validate_report(request, 'reportReadRequest')
        if normalize_project_path(request['path']) != self.project:
            raise PermissionError('Report belongs to another project')
        scope = {'owner': self.owner, 'projectPath': self.project,
                 'coordinatorId': request['conversationId'], 'bindingRevision': request['bindingRevision']}
        self._scope(scope)
        self._change_head(scope, read_id=request['turnId'])
        self._hint(scope['coordinatorId'])
        return self.read()

    def _relay(self, scope, request, turn_id, files=(), tasks=()):
        relay = self.relay
        if relay is None:
            from lib.router.relay import relay_project_report as relay
        report = {'projectPath': scope['projectPath'], 'coordinatorId': scope['coordinatorId'], 'turnId': turn_id,
                  'kind': request['kind'], 'title': request['title'], 'message': request['message'],
                  **({'files': list(files)} if files else {}),
                  **({'tasks': [dict(t) for t in tasks]} if tasks else {})}
        try:
            relay(self.owner, report, client=self.client)
        except Exception:
            from lib.log import get_logger
            get_logger(__name__).warning('Global Router report relay failed for %s', turn_id, exc_info=True)

    def _hint(self, conversation_id):
        try:
            self.notify(conversation_id)
        except Exception:
            from lib.log import get_logger
            get_logger(__name__).debug('Coordinator report push unavailable', exc_info=True)

    def _notify(self, conversation_id):
        from lib.agent_core.push import push_event
        from lib.conversations.change_notifications import notify_conv_changed
        notify_conv_changed(conversation_id, user_id=self.owner)
        push_event('project', project_channel_key(self.project),
                   {'projectKey': self.project, 'kind': 'coordinator_report'}, user_id=self.owner)


def recover_pending_reports(*, client=None, repository_factory=CoordinatorReports):
    if client is None:
        from lib.storage import get_storage_client
        client = get_storage_client()
    cursor, recovered = '', 0
    while True:
        page = client.query('record.list', {'namespace': POLICY['pendingNamespace'],
                            'prefix': '', 'after_key': cursor, 'limit': POLICY['recoveryPageSize']}, deadline=30.0)
        if not page:
            if not isinstance(page, list):
                raise StorageError('database_integrity', 'Invalid report recovery page')
            return recovered
        next_cursor = _rb.invoke('domain_batch2_ops', 'validate_report_recovery_page',
            page=page, cursor=cursor, page_size=int(POLICY['recoveryPageSize']))['next_cursor']
        cursor = next_cursor
        for row in page:
            validate_report(row['value'], 'reportIntent')
            scope = row['value']['scope']
            repo = repository_factory(scope['owner'], scope['projectPath'])
            try:
                repo._deliver(row['key'], row)
                recovered += 1
            except PermissionError:
                repo._delete_intent(row['key'], row['version'])
            except Exception:
                from lib.log import get_logger
                get_logger(__name__).warning('Coordinator report remains pending: %s', row['key'], exc_info=True)
