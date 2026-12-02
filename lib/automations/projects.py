"""Durable owned project bindings for automation scope, never file-write grants (Rust-backed)."""

import math
import os
from pathlib import Path
import re
import time
from types import MappingProxyType

from lib.billing import _rust_bridge
from lib.identity import PrincipalContext
from lib.storage.errors import StorageError
from .contract import STORAGE_NAMESPACES, storage_schema
from .errors import AutomationConflict, AutomationError
from .repository import AutomationRepository

_PROJECT = MappingProxyType(storage_schema()['x-project'])


def project_id(root):
    return _rust_bridge.call('auto_project_id', {'root': root}, strict=True)


def canonical_root(value, *, must_exist=False, follow_aliases=True):
    if not isinstance(value, str) or not value or '\x00' in value or len(value) > _PROJECT['rootCharacters'] or not Path(value).is_absolute():
        raise AutomationError('invalid_project_root', 'Project root must be an absolute bounded path')
    try:
        resolved = Path(value).resolve(strict=must_exist) if follow_aliases else Path(os.path.normpath(value))
        if must_exist and not resolved.is_dir():
            raise ValueError('not a directory')
    except (OSError, ValueError, RuntimeError) as exc:
        raise AutomationError('invalid_project_root', 'Project root is unavailable') from exc
    root = str(resolved)
    if len(root) > _PROJECT['rootCharacters']:
        raise AutomationError('invalid_project_root', 'Canonical project root exceeds its bound')
    return root


def project_payload(payload):
    return _rust_bridge.call('auto_project_payload', {'payload': payload}, strict=True)


def project_digest(payload):
    return _rust_bridge.call('auto_project_digest', {'payload': payload}, strict=True)


def project_record(payload, current=None):
    return _rust_bridge.call('auto_project_record', {'payload': payload, 'current': current}, strict=True)


def project_view(entity):
    v = entity.value
    return {'revision': entity.version, **{k: v[k] for k in ('id', 'root', 'label', 'active', 'createdAt', 'updatedAt')}}


def validate_binding(entity):
    if entity is not None:
        _rust_bridge.call('auto_project_validate_binding', {'entity_id': entity.id, 'version': entity.version, 'value': entity.value}, strict=True)
    return entity


class AutomationProjects:
    def __init__(self, principal, *, client_factory=None, clock=time.time):
        self.repository = AutomationRepository(principal, **({'client_factory': client_factory} if client_factory is not None else {}))
        self.principal, self.clock = principal, clock

    def binding(self, identity):
        if not isinstance(identity, str) or not re.fullmatch(r'project_[0-9a-f]{64}', identity):
            return None
        repo = self.repository
        return validate_binding(repo._decode(identity, repo._factory().query('record.get', {'namespace': STORAGE_NAMESPACES['target'], 'key': repo._key(identity), 'user_id': repo.owner_id})))

    def owns(self, principal, identity):
        if principal != self.principal:
            raise PermissionError('Project resolver principal changed')
        row = self.binding(identity)
        return row is not None and row.value['active']

    def update(self, body):
        from .management_contract import validate
        self.principal.require_scope('automations:read')
        self.principal.require_scope('automations:manage')
        validate('ProjectUpdateRequest', body)
        root = canonical_root(body['root'], must_exist=body['active'], follow_aliases=body['active'])
        repo, identity, now = self.repository, project_id(root), self.clock()
        if isinstance(now, bool) or not isinstance(now, (int, float)) or not math.isfinite(now):
            raise AutomationError('invalid_project_clock', 'Project clock is invalid')
        payload = {
            'user_id': repo.owner_id, 'tenant_id': self.principal.tenant_id or '', 'project_key': repo._key(identity),
            'expected_version': body['expectedRevision'], 'request_id': body['requestId'],
            'actor_subject_id': self.principal.subject_id, 'root': root, 'label': body['label'],
            'active': body['active'], 'now_ms': int(now * 1000),
        }
        try:
            project_payload(payload)
        except ValueError as exc:
            raise AutomationError('invalid_project_binding', str(exc)) from exc
        try:
            row = repo._factory(write=True).command('automation.project.update', payload, None)
        except StorageError as exc:
            if exc.code == 'database_conflict':
                raise AutomationConflict(str(exc)) from exc
            if exc.code not in {'database_unavailable', 'database_timeout'}:
                raise
            rb = self.binding(identity)
            if rb is None or rb.version != payload['expected_version'] + 1 or rb.value.get('command', {}).get('digest') != project_digest(payload) or rb.value['command'].get('id') != payload['request_id']:
                raise
            return project_view(rb)
        return project_view(repo._decode(identity, row))


def resolve_task_project(principal, config, *, project=None, client_factory=None):
    if not isinstance(principal, PrincipalContext):
        raise TypeError('Task project resolution requires PrincipalContext')
    root = config.get('projectPath')
    if project is None and isinstance(root, str) and not Path(root).is_absolute():
        from lib.desktop.remote import parse_remote_path
        if parse_remote_path(root) is not None:
            return None
    bindings = AutomationProjects(principal, client_factory=client_factory)
    resolved = canonical_root(root) if root else None
    identity = project_id(resolved) if resolved else None
    if project is not None:
        row = bindings.binding(project)
        if row is None or not row.value['active'] or (resolved is not None and row.value['root'] != resolved):
            raise AutomationError('automation_not_found', 'Owned task project is unavailable')
        return project
    if identity is None:
        return None
    row = bindings.binding(identity)
    return identity if row is not None and row.value['active'] else None
