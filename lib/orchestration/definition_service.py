"""Application service for stored orchestration definitions (Rust-backed)."""

from __future__ import annotations

from typing import Callable, TypeVar

from lib.orchestration._rust_bridge import call as _rust_call
from lib.orchestration.definition_inspection import PreparedDefinition, inspect_definition, prepare_definition
from lib.orchestration.definition_resolution import resolve_definition
from lib.orchestration.definition_results import DefinitionDeleteResult, DefinitionWriteResult, ResolvedDefinition
from lib.orchestration.definition_store_port import (
    OrchestrationDefinitionStorePort,
    bind_orchestration_definition_store,
)
from lib.orchestration.errors import DefinitionServiceError
from lib.orchestration.service_call import orchestration_dependency_call

_ResultT = TypeVar('_ResultT')


def _repository_call(operation: str, callback: Callable[[], _ResultT]) -> _ResultT:
    return orchestration_dependency_call(
        callback, error_type=DefinitionServiceError,
        message=f'failed to {operation} orchestration definitions',
    )


class OrchestrationDefinitionService:
    """Application interface for stored authoring definitions."""

    def __init__(self, repository: OrchestrationDefinitionStorePort):
        self._repository = bind_orchestration_definition_store(repository)

    @classmethod
    def for_owner(cls, owner_user_id: int, *, tenant_id: str | None = None):
        from lib.orchestration.store import OrchestrationStore
        return cls(OrchestrationStore(owner_user_id, tenant_id=tenant_id))

    def list_entries(self) -> list[dict]:
        return _repository_call('list', self._repository.list_entries)

    def list_summaries(self) -> list[dict]:
        return _rust_call('service.sort_definition_summaries', {'entries': self.list_entries()})

    def get_entry(self, orchestration_id: str) -> dict | None:
        return _repository_call('read', lambda: self._repository.get_entry(orchestration_id))

    def get_definition(self, orchestration_id: str) -> dict | None:
        return _repository_call('read', lambda: self._repository.get_definition(orchestration_id))

    def resolve(self, *, inline: dict | None = None, builtin: str = '',
                stored_id: str = '', require_inline_nodes: bool = False) -> ResolvedDefinition:
        return resolve_definition(
            inline=inline, builtin=builtin, stored_id=stored_id,
            load_stored=self.get_definition, require_inline_nodes=require_inline_nodes,
        )

    def create(self, definition: dict) -> DefinitionWriteResult:
        prepared = prepare_definition(definition)
        entry = (
            _repository_call('create', lambda: self._repository.create(prepared.definition))
            if prepared.definition is not None else None
        )
        return DefinitionWriteResult(entry, prepared.inspection)

    def update(self, orchestration_id: str, definition: dict, *, expected_updated_at: int) -> DefinitionWriteResult:
        prepared = prepare_definition(definition)
        if prepared.definition is None:
            return DefinitionWriteResult(None, prepared.inspection)
        stored = _repository_call('update', lambda: self._repository.update_if_current(
            orchestration_id, prepared.definition, expected_updated_at=expected_updated_at,
        ))
        return DefinitionWriteResult(
            stored.entry, prepared.inspection,
            conflict=bool(stored.conflict), current_updated_at=stored.current_updated_at,
        )

    def delete_if_current(self, orchestration_id: str, *, expected_updated_at: int) -> DefinitionDeleteResult:
        stored = _repository_call('delete', lambda: self._repository.delete_if_current(
            orchestration_id, expected_updated_at=expected_updated_at,
        ))
        return DefinitionDeleteResult(
            bool(stored.deleted), conflict=bool(stored.conflict), current_updated_at=stored.current_updated_at,
        )


__all__ = [
    'DefinitionServiceError', 'ResolvedDefinition', 'DefinitionWriteResult',
    'DefinitionDeleteResult', 'PreparedDefinition', 'OrchestrationDefinitionService',
    'prepare_definition', 'resolve_definition', 'inspect_definition',
]
