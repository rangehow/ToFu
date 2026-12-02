"""Explicit-human scope removal, never permission expansion or task creation.

ProjectScopeChanges.create/list/view/retry use the dispatch repository's atomic
multi-revoke CAS. This contract owns only change/receipt evidence. Genuine source
validation is shared with dispatch; cancellation and passive originals belong to
existing attempt and ProjectMailbox owners. No scheduler, paid wake, new task
states, regrant, rework, publication or result overwrite is introduced.
"""
from __future__ import annotations

from collections.abc import Mapping
from functools import lru_cache
import json
from pathlib import Path

from jsonschema import Draft202012Validator

from lib.identity import PrincipalContext
from . import _rust_bridge
from .repository import (
    CONTRACT as _DISPATCH_CONTRACT,
    ProjectDispatchError,
    _identifier,
    evidence_owner_matches,
)

from lib.log import get_logger

logger = get_logger(__name__)

CONTRACT = json.loads((Path(__file__).resolve().parents[2] /
                       'contracts/project_scope_change_v1.schema.json').read_text())
LIMITS = CONTRACT['limits']
_MAX_ID_LEN = _DISPATCH_CONTRACT['$defs']['id']['maxLength']


def _terminal_statuses():
    from lib.conversation_sync.generated_contract import OPENAPI_SCHEMAS
    return sorted(set(OPENAPI_SCHEMAS['AttemptStatus']['enum']) - {'pending', 'running'})


@lru_cache(maxsize=16)
def _validator(name):
    return Draft202012Validator({**CONTRACT, '$ref': '#/$defs/' + name})


def validate(value, name):
    if not isinstance(value, dict) or not _validator(name).is_valid(value):
        raise ProjectDispatchError('Invalid scope change ' + name)
    try:
        size = len(json.dumps(value, ensure_ascii=False, allow_nan=False).encode('utf-8'))
    except (TypeError, ValueError, UnicodeError) as exc:
        raise ProjectDispatchError('Scope change must be finite UTF-8 JSON') from exc
    if name in ('request', 'change') and size > LIMITS['maxChangeBytes']:
        raise ProjectDispatchError('Scope change byte capacity reached')


def schema(name):
    """Inline local references for HTTP metadata and generated DTO consumers."""
    return _rust_bridge.call('pd_sc_inline_schema', {'contract': CONTRACT, 'name': name})


def request_body(name):
    return {'required': True, 'content': {'application/json': {'schema': schema(name)}}}


def query_parameters():
    return _rust_bridge.call('pd_sc_query_parameters', {'contract': CONTRACT})


def parse(name):
    from lib.request_parser import parse_body
    body = parse_body(exact=tuple(CONTRACT['$defs'][name]['properties']))
    validate(body, name)
    return body


def require_principal(repo, principal):
    if (not isinstance(principal, PrincipalContext) or principal.kind != 'user'
            or type(principal.owner_user_id) is not int or principal.owner_user_id != repo.owner):
        raise PermissionError('Scope changes require the owning human principal')
    principal.require_scope('chat')


def command_identity(repo, command_id):
    return _rust_bridge.call(
        'pd_sc_command_identity',
        {'repo_key': repo.key, 'command_id': command_id, 'max_id_len': _MAX_ID_LEN},
    )


def _find(value, identity):
    _identifier(identity)
    row = next((r for r in value.get('scopeChanges', []) if r['changeId'] == identity), None)
    if row is None:
        raise ProjectDispatchError('Scope change not found in owned project')
    return row


def append_change(repo, value, request, principal, command_id):
    """Pure CAS callback: all validations precede every grant/evidence mutation."""
    require_principal(repo, principal)
    identity = command_identity(repo, command_id)
    existing = next((r for r in value.get('scopeChanges', []) if r['changeId'] == identity), None)
    if existing is None and len(value.get('scopeChanges', [])) < LIMITS['changesPerProject']:
        repo.validate_scope_change_source(request)
    plan = _rust_bridge.call(
        'pd_sc_append_plan',
        {
            'value': value,
            'request': request,
            'owner': repo.owner,
            'tenant': principal.tenant_id,
            'subject': principal.subject_id,
            'identity': identity,
            'clock': repo.clock(),
            'max_changes': LIMITS['changesPerProject'],
            'max_id_len': _MAX_ID_LEN,
        },
    )
    if plan['replay']:
        return existing
    for recipient_id in plan['recipient_ids']:
        repo._conversation(recipient_id)
    change = plan['change']
    validate(change, 'change')
    for aid in plan['selected_ids']:
        row = repo._find(value, aid)
        row['grant'].update(revoked=True, revision=row['grant']['revision'] + 1)
    value.setdefault('scopeChanges', []).append(change)
    return change


def _check_cancellation(execution, outcome):
    validate(outcome, 'cancellation')
    _rust_bridge.call(
        'pd_sc_check_cancellation',
        {'execution': execution, 'outcome': outcome, 'terminal_statuses': _terminal_statuses()},
    )


def check_extension(repo, value):
    validate({'scopeChanges': value['scopeChanges']}, 'extension')
    for change in value['scopeChanges']:
        validate(change, 'change')
        for r in change['revocations']:
            validate(r['cancellation'], 'cancellation')
    _rust_bridge.call(
        'pd_sc_check_extension_rules',
        {
            'value': value,
            'owner': repo.owner,
            'project': repo.project,
            'terminal_statuses': _terminal_statuses(),
            'max_id_len': _MAX_ID_LEN,
        },
    )


def record_outcome(value, change_id, collection, identity, outcome):
    change = _find(value, change_id)
    if collection == 'revocations':
        validate(outcome, 'cancellation')
    elif collection == 'notifications':
        validate(outcome, 'notification')
    updated = _rust_bridge.call(
        'pd_sc_record_outcome',
        {
            'change': change,
            'collection': collection,
            'identity': identity,
            'outcome': outcome,
            'terminal_statuses': _terminal_statuses(),
            'max_id_len': _MAX_ID_LEN,
        },
    )
    change.clear()
    change.update(updated)
    return change


class ProjectScopeChanges:
    """Bounded application API; reads never cancel, notify, dispatch or spend."""
    def __init__(self, repository, *, commands=None, mailbox_factory=None, publication_lock=None):
        self.repo = repository
        self.commands = commands
        self.mailbox_factory = mailbox_factory
        self.publication_lock = publication_lock

    def _mailbox(self, recipient):
        if self.mailbox_factory is not None:
            return self.mailbox_factory(self.repo.owner, self.repo.project, recipient)
        from lib.conversations.project_messages import ProjectMailbox
        return ProjectMailbox(self.repo.owner, self.repo.project, recipient, client=self.repo.client)

    def _owned(self, change_id, principal):
        require_principal(self.repo, principal)
        change = _find({'scopeChanges': self.repo.scope_changes()}, change_id)
        if change['tenant'] != principal.tenant_id:
            raise PermissionError('Scope change tenant differs')
        return change

    def create(self, request, *, principal, command_id):
        # Existing publication lock serializes withdrawal with canonical writes.
        lock = self.publication_lock
        if lock is None:
            from lib.integration_control import _repo_lock
            lock = _repo_lock
        with lock(self.repo.project):
            change = self.repo.revoke_scope_change(request, principal=principal, command_id=command_id)
        return self.retry(change['changeId'], principal=principal)

    def list(self, *, principal, command_id=None):
        require_principal(self.repo, principal)
        identity = command_identity(self.repo, command_id) if command_id is not None else None
        return [self._view(change) for change in self.repo.scope_changes()
                if change['tenant'] == principal.tenant_id and
                (identity is None or change['changeId'] == identity)]

    def view(self, change_id, *, principal):
        return self._view(self._owned(change_id, principal))

    def _attempt(self, revocation):
        attempt = self.repo.get_attempt(revocation['execution']['attemptId'])
        is_map = isinstance(attempt, Mapping)
        _rust_bridge.call('pd_sc_validate_attempt', {
            'revocation': revocation,
            'attempt': dict(attempt) if is_map else None,
            'owner': self.repo.owner,
            'owner_matches': bool(is_map and evidence_owner_matches(attempt, self.repo.owner)),
        }, sanitize=True)
        return attempt

    def _cancel(self, revocation, change_id):
        attempt = self._attempt(revocation)
        term = _terminal_statuses()
        pre = _rust_bridge.call('pd_sc_cancel_precheck', {
            'revocation': revocation, 'status': attempt.get('status'), 'terminal_statuses': term,
        }, sanitize=True)
        if pre['done']:
            return pre['outcome']
        commands = self.commands
        if commands is None:
            from lib.conversation_sync.runtime import conversation_turn_commands
            commands = conversation_turn_commands
        outcome = commands.abort_project_attempt(
            attempt['attemptId'], self.repo.owner,
            provenance=(f"Revoked by project scope change {change_id} "
                        f"on assignment {revocation['assignmentId']}."))
        response = getattr(outcome, 'value', outcome)
        observed = self._attempt(revocation)
        return _rust_bridge.call('pd_sc_cancel_postcheck', {
            'attempt_id': attempt['attemptId'],
            'response': dict(response) if isinstance(response, Mapping) else None,
            'observed_status': observed.get('status'), 'terminal_statuses': term,
        }, sanitize=True)

    def retry(self, change_id, *, principal):
        change = self._owned(change_id, principal)
        for revocation in change['revocations']:
            if revocation['cancellation']['state'] in ('unbound', 'terminal'):
                continue
            try:
                outcome = self._cancel(revocation, change_id)
            except Exception as exc:
                logger.debug('retry failure handled: %s', type(exc).__name__)
                outcome = {'state': 'failed', 'status': '', 'error': type(exc).__name__[:256]}
            self.repo.record_scope_change_outcome(change_id, 'revocations', revocation['assignmentId'], outcome)
        source = change['request']['authorizationSource']['conversationId']
        notif_body = _rust_bridge.call('pd_sc_notification_body', {'change': change})
        for notification in change['notifications']:
            if notification['state'] == 'submitted':
                continue
            recipient = notification['recipientId']
            try:
                self.repo.validate_scope_change_notification(source, recipient)
                message = self._mailbox(recipient).submit(source, dict(notif_body), '')
                outcome = {'recipientId': recipient, 'state': 'submitted',
                           'messageId': message['id'], 'error': ''}
            except Exception as exc:
                logger.debug('retry failure handled: %s', type(exc).__name__)
                outcome = {'recipientId': recipient, 'state': 'failed', 'messageId': '',
                           'error': type(exc).__name__[:256]}
            self.repo.record_scope_change_outcome(change_id, 'notifications', recipient, outcome)
        return self.view(change_id, principal=principal)

    def _view(self, change):
        evidence = {}
        for notification in change['notifications']:
            if notification['state'] != 'submitted':
                continue
            try:
                original = self._mailbox(notification['recipientId']).get(notification['messageId'])
                if original is not None:
                    evidence[notification['recipientId']] = dict(original)
            except Exception as diagnostic_error:
                logger.debug('_view failure handled: %s', type(diagnostic_error).__name__)
        result = _rust_bridge.call('pd_sc_build_view', {
            'change': change, 'evidence_by_recipient': evidence,
        }, sanitize=True)
        validate(result, 'view')
        return result
