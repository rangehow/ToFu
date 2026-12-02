"""Owner/tenant-scoped automation records over the selected storage authority (Rust-backed)."""

from __future__ import annotations

from dataclasses import dataclass
import json
import math
import re
from typing import Callable

from lib.billing import _rust_bridge
from lib.identity import PrincipalContext
from lib.storage.errors import StorageError
from .conditions import check_json_bounds
from .contract import LIMITS, STORAGE_NAMESPACES
from .definitions import PreparedDefinition
from .errors import AutomationConflict, AutomationError

NAMESPACES = {k: STORAGE_NAMESPACES[k] for k in ('definition', 'run', 'cursor', 'target', 'active')}
MAX_RECORD_BYTES, MAX_PAGE_ROWS = LIMITS['recordBytes'], LIMITS['pageRows']


def _storage(*, write: bool = False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


@dataclass(frozen=True, slots=True)
class VersionedEntity:
    id: str
    version: int
    document_json: str

    @property
    def value(self) -> dict:
        return json.loads(self.document_json)


class AutomationRepository:
    def __init__(self, principal: PrincipalContext, *, client_factory: Callable = _storage):
        if not isinstance(principal, PrincipalContext):
            raise TypeError('Automation repository requires a principal')
        self.principal, self.owner_id, self._factory = principal, principal.require_owner(context='automation repository'), client_factory
        self._prefix = _rust_bridge.call('auto_repo_prefix', {'owner_id': self.owner_id, 'tenant': principal.tenant_id or ''}, strict=True)

    def _key(self, entity_id: str) -> str:
        if not isinstance(entity_id, str):
            raise AutomationError('invalid_entity_id', 'Invalid automation entity id')
        return _rust_bridge.call('auto_repo_key', {'prefix': self._prefix, 'entity_id': entity_id}, strict=True)

    def _decode(self, entity_id: str, row: dict | None) -> VersionedEntity | None:
        if row is None:
            return None
        try:
            res = _rust_bridge.call('auto_repo_decode', {'entity_id': entity_id, 'row': row, 'owner_id': self.owner_id, 'tenant_id': self.principal.tenant_id}, strict=True)
        except AutomationError:
            raise
        except (TypeError, ValueError) as exc:
            raise AutomationError('automation_storage_integrity', 'Invalid automation record identity') from exc
        return VersionedEntity(res['id'], res['version'], res['document_json']) if res is not None else None

    def get(self, kind: str, entity_id: str) -> VersionedEntity | None:
        self.principal.require_scope('automations:read')
        return self._decode(entity_id, self._factory().query('record.get', {'namespace': NAMESPACES[kind], 'key': self._key(entity_id), 'user_id': self.owner_id}))

    def page(self, kind: str, *, limit: int = 32, after: str = '') -> tuple[list[VersionedEntity], str]:
        self.principal.require_scope('automations:read')
        if type(limit) is not int or not 1 <= limit <= MAX_PAGE_ROWS:
            raise AutomationError('invalid_page_limit', 'Automation page limit must be 1..64')
        payload = {'namespace': NAMESPACES[kind], 'prefix': self._prefix, 'limit': limit, 'user_id': self.owner_id, **({'after_key': self._key(after)} if after else {})}
        rows = self._factory().query('record.list', payload)
        if not isinstance(rows, list) or len(rows) > limit:
            raise AutomationError('automation_storage_integrity', 'Invalid automation page')
        result = []
        for row in rows:
            if not isinstance(row, dict) or not str(row.get('key', '')).startswith(self._prefix):
                raise AutomationError('automation_storage_integrity', 'Automation page escaped its owner')
            eid = row['key'][len(self._prefix):]
            self._key(eid)
            result.append(self._decode(eid, row))
        return result, result[-1].id if len(result) == limit else ''

    def run_history(self, definition_id: str, *, limit: int = 8, before: str = '') -> tuple[list[VersionedEntity], str]:
        self.principal.require_scope('automations:read')
        self._key(definition_id)
        if type(limit) is not int or not 1 <= limit <= MAX_PAGE_ROWS:
            raise AutomationError('invalid_page_limit', 'Invalid automation history page limit')
        if before and (not isinstance(before, str) or not re.fullmatch(r'[0-9]{16}:[A-Za-z0-9][A-Za-z0-9_.-]{0,159}', before)):
            raise AutomationError('invalid_history_cursor', 'Invalid automation history cursor')
        prefix = self._prefix + definition_id + ':'
        rows = self._factory().query('record.list', {'namespace': STORAGE_NAMESPACES['history'], 'prefix': prefix, 'before_key': prefix + (before or '~'), 'limit': limit, 'user_id': self.owner_id})
        if not isinstance(rows, list) or len(rows) > limit:
            raise AutomationError('automation_storage_integrity', 'Invalid automation history page')
        result, cursors = [], []
        for row in rows:
            ptr = row.get('value') if isinstance(row, dict) else None
            if (not isinstance(ptr, dict) or ptr.get('definitionId') != definition_id or type(ptr.get('ownerId')) is not int
                    or ptr['ownerId'] != self.owner_id or ptr.get('tenantId') != self.principal.tenant_id
                    or type(ptr.get('createdAt')) not in (int, float) or not math.isfinite(ptr['createdAt']) or ptr['createdAt'] <= 0):
                raise AutomationError('automation_storage_integrity', 'Invalid owned history pointer')
            run = self.get('run', ptr.get('id'))
            if run is None or run.value['definitionId'] != definition_id or run.value['createdAt'] != ptr['createdAt']:
                raise AutomationError('automation_storage_integrity', 'History has no matching run')
            cursor = f'{int(run.value["createdAt"] * 1000):016d}:{run.id}'
            if row.get('key') != prefix + cursor:
                raise AutomationError('automation_storage_integrity', 'Invalid history index key')
            result.append(run)
            cursors.append(cursor)
        if cursors != sorted(cursors, reverse=True) or len(set(cursors)) != len(cursors):
            raise AutomationError('automation_storage_integrity', 'Invalid history ordering')
        return result, cursors[-1] if len(result) == limit else ''

    def put(self, kind: str, entity_id: str, value: dict, *, expected_version: int) -> VersionedEntity:
        if kind in {'active', 'run'}:
            raise AutomationError('automation_index_owned', 'Runs and active pointers are owned by atomic execution operations')
        self.principal.require_scope('automations:manage' if kind == 'definition' else 'automations:execute')
        if type(expected_version) is not int or expected_version < 0:
            raise AutomationError('revision_required', 'A nonnegative expected revision is required')
        check_json_bounds(value, max_depth=LIMITS['recordDepth'], max_nodes=LIMITS['recordNodes'])
        prep = _rust_bridge.call('auto_repo_prepare_put', {'kind': kind, 'prefix': self._prefix, 'entity_id': entity_id, 'owner_id': self.owner_id, 'tenant_id': self.principal.tenant_id, 'expected_version': expected_version, 'value': value}, strict=True)
        try:
            result = self._factory(write=True).command('record.put', {'namespace': NAMESPACES[kind], 'key': prep['key'], 'value': prep['document'], 'expected_version': expected_version, 'user_id': self.owner_id}, prep['command_id'])
        except StorageError as exc:
            if exc.code == 'database_conflict':
                raise AutomationConflict('Automation revision changed') from exc
            if exc.code not in {'database_timeout', 'database_unavailable', 'database_busy'}:
                raise
            committed = self._decode(entity_id, self._factory().query('record.get', {'namespace': NAMESPACES[kind], 'key': prep['key'], 'user_id': self.owner_id}))
            if committed is not None and committed.version == expected_version + 1 and committed.value.get('_commitDigest') == prep['digest']:
                return committed
            raise
        if not isinstance(result, dict) or result.get('version') != expected_version + 1:
            raise AutomationError('automation_storage_integrity', 'Automation write was not acknowledged')
        return VersionedEntity(entity_id, result['version'], prep['document_json'])

    def save_definition(self, prepared: PreparedDefinition, *, expected_version: int, now: float) -> VersionedEntity:
        definition = prepared.definition
        return self.put('definition', definition['id'], {'schemaVersion': 1, 'definition': definition, 'compiled': {'digest': prepared.digest, 'stepOrder': list(prepared.ordered_step_ids), 'actions': prepared.action_contracts}, 'updatedAt': now, 'deleted': False}, expected_version=expected_version)

    def retire_definition(self, entity: VersionedEntity, *, now: float) -> VersionedEntity:
        value = entity.value
        if value.get('ownerId') != self.owner_id or value.get('tenantId') != self.principal.tenant_id:
            raise AutomationError('automation_owner_mismatch', 'Definition is outside this repository')
        value['deleted'], value['definition']['enabled'], value['updatedAt'] = True, False, now
        return self.put('definition', entity.id, value, expected_version=entity.version)
