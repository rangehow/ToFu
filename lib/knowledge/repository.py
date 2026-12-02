"""Typed owner-bound access to the durable knowledge corpus."""

from __future__ import annotations

from collections.abc import Callable, Mapping
from typing import Any

from lib.identity import PrincipalContext, require_user_id
from lib.storage.errors import StorageError

from . import _rust_bridge
from .publication import KnowledgePublicationAttempt


def _required_command_id(value: str, *, operation: str) -> str:
    return _rust_bridge.call('knowledge_repo_required_command_id', {
        'value': value, 'operation': operation,
    })


class KnowledgeRepository:
    """Keep owner injection and semantic storage commands in one place."""

    def __init__(
        self,
        owner_user_id: int,
        *,
        client_factory: Callable[..., Any] | None = None,
    ) -> None:
        self.owner_user_id = require_user_id(
            owner_user_id, context='knowledge corpus owner')
        self._client_factory = client_factory

    def _client(self, *, write: bool = False):
        if self._client_factory is not None:
            return self._client_factory(write=write)
        from lib.storage import get_storage_client
        return get_storage_client(write=write)

    def _payload(self, **values) -> dict:
        return {'user_id': self.owner_user_id, **values}

    def _query_map(self, operation: str, **values) -> dict | None:
        row = self._client().query(operation, self._payload(**values))
        return dict(row) if isinstance(row, Mapping) else None

    def _query_list(self, operation: str, **values) -> list[dict]:
        rows = self._client().query(operation, self._payload(**values))
        return [dict(row) for row in rows] if isinstance(rows, list) else []

    def _command_map(self, operation: str, command_id: str, *,
                     publication: KnowledgePublicationAttempt | None = None,
                     **values) -> dict | None:
        result = self._command(
            operation, self._payload(**values), command_id, publication=publication)
        return dict(result) if isinstance(result, Mapping) else None

    def _command(self, operation: str, payload: Mapping, command_id: str, *,
                 publication: KnowledgePublicationAttempt | None = None):
        """Replay one receipted command once after an ambiguous transport loss."""
        stable_command_id = _required_command_id(command_id, operation=operation)

        def dispatch():
            client = self._client(write=True)
            request = dict(payload)
            if publication is not None:
                publication.begin_dispatch()
            return client.command(operation, request, stable_command_id)

        try:
            return dispatch()
        except StorageError as exc:
            if not exc.retryable:
                raise
            return dispatch()

    def documents(self) -> list[dict]:
        return self._query_list('knowledge.document.list')

    def document(self, document_id: str) -> dict | None:
        return self._query_map('knowledge.document.get', document_id=str(document_id or ''))

    def document_metadata(self, document_id: str) -> dict | None:
        return self._query_map('knowledge.document.metadata', document_id=str(document_id or ''))

    def document_assets(
        self, document_id: str, *, offset: int = 0, limit: int = 80,
    ) -> list[dict] | None:
        rows = self._client().query(
            'knowledge.document.assets',
            self._payload(document_id=str(document_id or ''), offset=int(offset), limit=int(limit)))
        if rows is None:
            return None
        return [dict(row) for row in rows] if isinstance(rows, list) else []

    def document_content(
        self, document_id: str, *, offset: int = 0, limit: int = 80,
    ) -> dict | None:
        return self._query_map(
            'knowledge.document.content',
            document_id=str(document_id or ''), offset=int(offset), limit=int(limit))

    def document_by_digest(self, sha256: str) -> dict | None:
        return self._query_map('knowledge.document.find_digest', sha256=str(sha256 or ''))

    def create_document(
        self, document: Mapping, *, command_id: str,
        publication: KnowledgePublicationAttempt | None = None,
    ) -> tuple[dict, bool]:
        result = self._command(
            'knowledge.document.create',
            self._payload(document_id=str(document.get('id') or ''), document=dict(document)),
            command_id, publication=publication)
        return dict(result['document']), bool(result['created'])

    def replace_document(
        self, document: Mapping, *, command_id: str,
        publication: KnowledgePublicationAttempt | None = None,
    ) -> dict | None:
        return self._command_map(
            'knowledge.document.replace', command_id, publication=publication,
            document_id=str(document.get('id') or ''), document=dict(document))

    def patch_document(
        self, document_id: str, *, updates: Mapping, command_id: str,
    ) -> dict | None:
        return self._command_map(
            'knowledge.document.patch', command_id,
            document_id=str(document_id or ''), updates=dict(updates))

    def delete_document(self, document_id: str, *, command_id: str) -> dict | None:
        result = self._command(
            'knowledge.document.delete',
            self._payload(document_id=str(document_id or '')), command_id)
        document = (result or {}).get('document')
        return dict(document) if isinstance(document, Mapping) else None

    def settings(self) -> dict:
        return self._query_map('knowledge.settings.get') or {
            'enabled': False, 'visual_enrichment': False}

    def available(self) -> bool:
        return bool((self._query_map('knowledge.availability') or {}).get('available'))

    def catalog(
        self, *, page: int = 1, page_size: int = 30, query: str = '',
        category: str = 'all', sort: str = 'updated_desc',
    ) -> dict:
        return self._query_map(
            'knowledge.catalog', page=int(page), page_size=int(page_size),
            query=str(query), category=str(category), sort=str(sort)) or {}

    def search_candidates(
        self, tokens: list[str], *, limit: int = 80, document_id: str = '',
    ) -> list[dict]:
        return self._query_list(
            'knowledge.search.candidates',
            tokens=list(tokens), limit=int(limit), document_id=str(document_id or ''))

    def patch_settings(self, *, command_id: str, **updates: bool) -> dict:
        return self._command_map('knowledge.settings.patch', command_id, **updates) or {}

    def asset(self, asset_id: str) -> dict | None:
        return self._query_map('knowledge.asset.get', asset_id=str(asset_id or ''))

    def enrichment_activity(self) -> dict:
        return self._query_map('knowledge.enrichment.activity') or {}

    def claim_pending_asset(self, *, command_id: str) -> dict | None:
        return self._command_map('knowledge.asset.claim', command_id)

    def update_asset(
        self, asset_id: str, *, updates: Mapping, command_id: str,
        chunk_content: str | None = None, chunk_search_text: str | None = None,
    ) -> bool:
        payload = self._payload(asset_id=str(asset_id or ''), updates=dict(updates))
        if chunk_content is not None:
            payload['chunk_content'] = chunk_content
        if chunk_search_text is not None:
            payload['chunk_search_text'] = chunk_search_text
        return bool((self._command('knowledge.asset.update', payload, command_id) or {}).get('updated'))

    def mark_pending_assets_no_vision(self, *, command_id: str) -> int:
        return int((self._command_map('knowledge.assets.mark_no_vision', command_id) or {}).get('changed') or 0)

    def clear_owner(self, *, command_id: str) -> int:
        return int((self._command_map('knowledge.owner.clear', command_id) or {}).get('deleted_documents') or 0)


def visual_enrichment_owner_ids(
    *, principal: PrincipalContext, limit: int = 512, after_user_id: int = 0,
    client_factory: Callable[..., Any] | None = None,
) -> list[int]:
    """One ordered inventory page of authorized, unfinished visual evidence."""
    if not isinstance(principal, PrincipalContext) or principal.kind != 'system':
        raise PermissionError('knowledge owner inventory requires a system principal')
    principal.require_scope('knowledge:maintain')
    params = _rust_bridge.call('knowledge_repo_validate_owner_query', {
        'limit': limit, 'after_user_id': after_user_id,
    }, sanitize=True)
    if client_factory is None:
        from lib.storage import get_storage_client
        client_factory = get_storage_client
    rows = client_factory(write=False).query('knowledge.enrichment.owners', params)
    return _rust_bridge.call('knowledge_repo_validate_owner_page', {
        'rows': rows, 'after_user_id': params['after_user_id'],
    }, sanitize=True)


__all__ = ['KnowledgeRepository', 'visual_enrichment_owner_ids']
