"""Owned provider configuration and immutable vault versions (Rust-backed)."""
import math
import time
import uuid

from lib import credentials_vault
from lib.automations.contract import LIMITS
from lib.automations.errors import AutomationConflict, AutomationError
from lib.automations.management_contract import validate
from lib.automations.repository import AutomationRepository
from lib.storage.errors import StorageError

from .mtskills_cli import OwnedMTSkillsCredential
from .source_records import (
    PROPERTIES, SOURCE, SOURCE_NAMESPACE, credential_content_seal, credential_scope,
    source_key, validate_source_record,
)


def _call(op, payload, *, sanitize=False):
    from lib.knowledge import _rust_bridge as _rb
    return _rb.call(op, payload, sanitize=sanitize)


def source_view(entity):
    return dict(_call('skills_auto_source_view', {
        'source_id': SOURCE['id'],
        'entity': None if entity is None else {'version': entity.version, 'value': entity.value},
    }, sanitize=True))


class AutomationSkillSources:
    def __init__(self, principal, *, client_factory=None, clock=time.time, vault=credentials_vault):
        self.repository = AutomationRepository(
            principal, **({'client_factory': client_factory} if client_factory is not None else {}))
        self.principal, self.clock, self.vault = principal, clock, vault

    def binding(self):
        repo = self.repository
        row = repo._factory().query('record.get', {
            'namespace': SOURCE_NAMESPACE,
            'key': source_key(repo.owner_id, self.principal.tenant_id), 'user_id': repo.owner_id})
        entity = repo._decode(SOURCE['id'], row)
        if entity is not None:
            try:
                validate_source_record(entity.value)
                if entity.version > LIMITS['safeIntegerMax']:
                    raise ValueError('Invalid source revision')
            except (ValueError, TypeError) as exc:
                raise AutomationError('automation_storage_integrity', 'Invalid owned source record') from exc
        return entity

    def settings(self):
        self.principal.require_scope('automations:read')
        return source_view(self.binding())

    def _cleanup_obsolete(self, entity):
        targets = _call('skills_auto_obsolete_vault_entries', {
            'domain': SOURCE['credentialScopeDomain'], 'owner_id': self.repository.owner_id,
            'tenant_id': self.principal.tenant_id or '',
            'current_ref': entity.value['credentialRef'], 'entity_version': entity.version,
            'entries': self.vault.list_entries()}, sanitize=True)
        for name in targets:
            self.vault.delete_entry(name)

    def credential(self):
        self.principal.require_scope('skills:read')
        entity = self.binding()
        if entity is None or not entity.value['active']:
            raise AutomationError('skills_provider_configuration', 'Owned skill source is inactive')
        value = entity.value
        token = self.vault.get_entry('skill.' + value['credentialRef'])
        cred = OwnedMTSkillsCredential(self.repository.owner_id, self.principal.tenant_id,
                                       value['environment'], token)
        cred.require(self.principal)
        if credential_content_seal(self.repository.owner_id, self.principal.tenant_id, token) != value['credentialSeal']:
            raise AutomationError('skills_provider_configuration', 'Owned credential version has changed')
        return entity, cred

    def update(self, body):
        for scope in ('automations:read', 'automations:manage', 'skills:install'):
            self.principal.require_scope(scope)
        if not isinstance(body, dict):
            raise AutomationError('skills_provider_configuration', 'Source configuration requires an object')
        token = body.get('credential')
        if token is not None and (not isinstance(token, str) or not 1 <= len(token) <= 8192
                                  or any(not 33 <= ord(c) <= 126 for c in token)):
            raise AutomationError('skills_provider_configuration', 'Invalid skill source credential')
        try:
            validate('SkillSourceUpdateRequest', body)
        except AutomationError as exc:
            raise AutomationError(exc.code, 'Invalid skill source configuration') from None
        repo = self.repository
        current = self.binding()
        reference = current.value['credentialRef'] if current else None
        seal = current.value['credentialSeal'] if current else None
        if 'credential' in body:
            reference = (credential_scope(repo.owner_id, self.principal.tenant_id) + '_' + uuid.uuid4().hex
                         if token is not None else None)
            seal = credential_content_seal(repo.owner_id, self.principal.tenant_id, token) if token is not None else None
        now = self.clock()
        if type(now) not in (int, float) or not math.isfinite(now):
            raise AutomationError('invalid_source_clock', 'Skill source clock is invalid')
        try:
            prep = _call('skills_auto_prepare_update', {
                'owner_id': repo.owner_id, 'tenant_id': self.principal.tenant_id or '',
                'body': {k: v for k, v in body.items() if k != 'credential'},
                'actor_subject_id': self.principal.subject_id, 'credential_ref': reference,
                'credential_seal': seal, 'now_ms': int(now * 1000), 'properties': PROPERTIES,
                'source': SOURCE, 'safe_int_max': LIMITS['safeIntegerMax'],
                'current': None if current is None else {'version': current.version, 'value': current.value},
            }, sanitize=True)
        except (ValueError, TypeError) as exc:
            raise AutomationError('skills_provider_configuration', 'Invalid owned source configuration') from exc
        if prep['is_replay']:
            return source_view(current)
        payload, digest = prep['payload'], prep['digest']
        staged = 'skill.' + reference if 'credential' in body and token is not None else None
        if current is not None:
            self._cleanup_obsolete(current)
        if staged:
            try:
                self.vault.create_entry(staged, token, note=f"as:{body['expectedRevision']}:{digest}")
            except ValueError as exc:
                raise AutomationError('skills_provider_configuration', 'Credential staging is unavailable') from exc
        try:
            row = repo._factory(write=True).command('automation.skills.source.update', payload, None)
        except StorageError as exc:
            action = _call('skills_auto_classify_storage_error', {'code': exc.code})
            if action in {'reclaim_conflict', 'reclaim_reraise'}:
                if staged:
                    self.vault.delete_entry(staged)
                if action == 'reclaim_conflict':
                    raise AutomationConflict('Skill source revision or request changed') from exc
                raise
            if action != 'readback':
                raise
            accepted = self.binding()
            if (accepted is None or accepted.version != payload['expected_version'] + 1
                    or accepted.value['command']['id'] != payload['request_id']
                    or accepted.value['command']['digest'] != digest):
                raise
        else:
            accepted = repo._decode(SOURCE['id'], row)
            if accepted is None:
                raise AutomationError('automation_storage_integrity', 'Skill source acknowledgement is missing')
            validate_source_record(accepted.value)
        if staged and staged != 'skill.' + (accepted.value['credentialRef'] or ''):
            self.vault.delete_entry(staged)
        self._cleanup_obsolete(accepted)
        return source_view(accepted)
