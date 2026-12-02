"""Owned learned extraction rules over the selected storage authority's record CAS."""

from __future__ import annotations

from dataclasses import dataclass
from functools import cache
import json

from lib.identity import PrincipalContext
from lib.server_boot._tail_bridge import call as _tail_call
from lib.storage.errors import StorageError


class KnowledgeConflict(RuntimeError):
    """A different revision won; re-read and verify before another publication."""


@cache
def knowledge_contract():
    return _tail_call('site_knowledge.contract')


def _storage(*, write=False):
    from lib.storage import get_storage_client
    return get_storage_client(write=write)


@dataclass(frozen=True)
class KnowledgeRevision:
    version: int
    entry_json: str

    @property
    def entry(self) -> dict | None:
        return json.loads(self.entry_json)


class SiteKnowledgeRepository:
    def __init__(self, principal: PrincipalContext, *, client_id: str, profile: str,
                 client_factory=_storage):
        if not isinstance(principal, PrincipalContext):
            raise TypeError('Site knowledge requires an explicit principal')
        self.owner_id = principal.require_owner(context='site knowledge repository')
        self._scope_json = _tail_call('site_knowledge.validate_scope', {
            'owner_user_id': self.owner_id, 'tenant_id': principal.tenant_id,
            'client_id': client_id, 'profile': profile,
        })['scope_json']
        self._factory = client_factory

    def read(self, domain: str, operation: str = 'search') -> KnowledgeRevision:
        built = _tail_call('site_knowledge.build_payload', {
            'scope_json': self._scope_json, 'owner_id': self.owner_id,
            'domain': domain, 'operation': operation,
        })
        row = self._factory().query('record.get', built['payload'])
        dec = _tail_call('site_knowledge.decode_row', {'row': row, 'identity': built['identity']})
        return KnowledgeRevision(dec['version'], dec['entry_json'])

    def _commit(self, domain, entry, expected_version, operation, *, require_entry=False):
        prep = _tail_call('site_knowledge.prepare_commit', {
            'scope_json': self._scope_json, 'owner_id': self.owner_id, 'domain': domain,
            'operation': operation, 'entry': entry, 'expected_version': expected_version,
            'require_entry': require_entry,
        })
        try:
            result = self._factory(write=True).command(
                'record.put',
                {**prep['payload'], 'value': prep['value'], 'expected_version': expected_version},
                prep['command_id'],
            )
        except StorageError as error:
            if error.code == 'database_conflict':
                raise KnowledgeConflict('Site knowledge changed; verify the new revision') from error
            if error.code not in {'database_timeout', 'database_unavailable', 'database_busy'}:
                raise
            observed = self.read(domain, operation)
            if observed.version == expected_version + 1 and observed.entry_json == prep['entry_json']:
                return observed
            raise
        ack = _tail_call('site_knowledge.verify_commit_result', {
            'result': result, 'expected_version': expected_version,
        })
        return KnowledgeRevision(ack['version'], prep['entry_json'])

    def publish(self, domain: str, entry: dict, *, expected_version: int,
                operation: str = 'search') -> KnowledgeRevision:
        return self._commit(domain, entry, expected_version, operation, require_entry=True)

    def retire(self, domain: str, *, expected_version: int,
               operation: str = 'search') -> KnowledgeRevision:
        return self._commit(domain, None, expected_version, operation, require_entry=False)
