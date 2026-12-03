"""Sidecar repository for owner-scoped orchestration definitions (Rust-backed)."""

from __future__ import annotations

import copy
from dataclasses import dataclass
import secrets
import time
from typing import Callable
import uuid

from lib.identity import require_user_id
from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.definition_version import require_definition_version
from lib.storage.client import StorageClient


def _default_id() -> str:
    return 'orch_' + secrets.token_hex(8)


@dataclass(frozen=True, slots=True)
class OrchestrationStoreMutationResult:
    entry: dict | None
    conflict: bool = False
    current_updated_at: int | None = None
    deleted: bool = False


class OrchestrationStore:
    """Complete definition repository bound to one authenticated owner."""

    def __init__(
        self, owner_user_id: int, *, tenant_id: str | None = None,
        id_factory: Callable[[], str] | None = None,
        client: Callable[..., StorageClient] | None = None,
    ):
        self.owner_user_id = require_user_id(owner_user_id, context='orchestration definition owner')
        self.tenant_id = str(tenant_id or '').strip()
        self._id_factory = id_factory or _default_id
        if client is None:
            from lib.storage import get_storage_client
            client = get_storage_client
        self._client = client

    def _boundary(self) -> dict[str, object]:
        return {'user_id': self.owner_user_id, 'tenant_id': self.tenant_id}

    def _storage(self, *, write: bool = False) -> StorageClient:
        return self._client(write=write)

    @staticmethod
    def _command_id(operation: str, orchestration_id: str) -> str:
        return f'{operation}:{orchestration_id}:{uuid.uuid4().hex}'

    def list_entries(self) -> list[dict]:
        return copy.deepcopy(self._storage().query('orchestration.definition.list', self._boundary()))

    def get_entry(self, orchestration_id: str) -> dict | None:
        if not orchestration_id:
            return None
        row = self._storage().query(
            'orchestration.definition.get', {**self._boundary(), 'orchestration_id': orchestration_id},
        )
        return None if row is None else copy.deepcopy(row)

    def get_definition(self, orchestration_id: str) -> dict | None:
        definition = (self.get_entry(orchestration_id) or {}).get('definition')
        return copy.deepcopy(definition) if isinstance(definition, dict) else None

    def create(self, definition: dict) -> dict:
        oid = self._id_factory()
        if not isinstance(oid, str) or not oid:
            raise ValueError('orchestration id factory returned an invalid id')
        row = self._storage(write=True).command(
            'orchestration.definition.create',
            {**self._boundary(), 'orchestration_id': oid, 'definition': copy.deepcopy(definition), 'now_ms': int(time.time() * 1000)},
            self._command_id('orchestration.definition.create', oid),
        )
        if not isinstance(row, dict):
            raise RuntimeError('orchestration definition create returned no entry')
        return copy.deepcopy(row)

    @staticmethod
    def _mutation_result(value: object) -> OrchestrationStoreMutationResult:
        parsed = _rust_call('service.parse_store_mutation_result', {'value': value})
        return OrchestrationStoreMutationResult(**parsed)

    def update_if_current(self, orchestration_id: str, definition: dict, *, expected_updated_at: int) -> OrchestrationStoreMutationResult:
        ver = require_definition_version(expected_updated_at, field='expected_updated_at')
        value = self._storage(write=True).command(
            'orchestration.definition.update',
            {**self._boundary(), 'orchestration_id': orchestration_id, 'definition': copy.deepcopy(definition),
             'now_ms': int(time.time() * 1000), 'expected_updated_at': ver},
            self._command_id('orchestration.definition.update', orchestration_id),
        )
        return self._mutation_result(value)

    def delete_if_current(self, orchestration_id: str, *, expected_updated_at: int) -> OrchestrationStoreMutationResult:
        ver = require_definition_version(expected_updated_at, field='expected_updated_at')
        value = self._storage(write=True).command(
            'orchestration.definition.delete',
            {**self._boundary(), 'orchestration_id': orchestration_id, 'expected_updated_at': ver},
            self._command_id('orchestration.definition.delete', orchestration_id),
        )
        return self._mutation_result(value)


__all__ = ['OrchestrationStore', 'OrchestrationStoreMutationResult']
