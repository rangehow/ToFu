"""Passive project conversation inventory, including never-started Worker shells.

Scope hashing, cursor codec, and page projection run single-path in Rust via
``tofu-turn-lifecycle-cli``.
"""
from __future__ import annotations

from collections.abc import Mapping

from lib.conversations import _rust_bridge as _rb
from .project_identity import normalize_project_path
from .repository import ConversationRepository


def project_catalog_origins(owner: int, project: str, *, repository_factory=None,
                            recipient_origins=None) -> Mapping[str, str]:
    """Recipient → Coordinator provenance from durable assignment history."""
    if repository_factory is None:
        from lib.project_dispatch.repository import ProjectDispatchRepository
        repository_factory = ProjectDispatchRepository
    if recipient_origins is None:
        from lib.project_dispatch.history import RecipientOrigins
        recipient_origins = RecipientOrigins()
    return recipient_origins.read(repository_factory(owner, normalize_project_path(project)))


PAGE_SIZE = 64
_SETTINGS = ('projectPath', '_coordinatorSource', 'archived', 'readOnly', 'folderId')


def _scope_key(owner: int, project: str) -> str:
    return _rb.invoke('diagnostic', 'project_conv_scope_key', owner=int(owner), project=project)


def _decode_cursor(cursor: str | None, scope: str) -> tuple[int | None, str]:
    res = _rb.invoke('diagnostic', 'project_conv_decode_cursor', cursor=cursor, scope=scope)
    return res['timestamp'], res['id']


def conversation_page(owner: int, project: str, cursor: str | None = None, *, repository=None, origins=None,
                      recipient_origins=None, busy_conversation_ids=frozenset()) -> dict:
    """One bounded metadata-only project conversation catalog page."""
    if type(owner) is not int or owner < 1:
        raise ValueError('A positive owner is required')
    project = normalize_project_path(project)
    if not project:
        raise ValueError('A project path is required')
    scope = _scope_key(owner, project)
    timestamp, identity = _decode_cursor(cursor, scope)
    repository = repository or ConversationRepository()
    page = repository.list_catalog_page(user_id=owner, limit=PAGE_SIZE,
        before_updated_at=timestamp, before_id=identity, settings_keys=list(_SETTINGS))
    items_meta = [snapshot.metadata for snapshot in page.items]
    built = _rb.invoke('diagnostic', 'project_conv_build_page',
        owner=owner, project=project, scope=scope, timestamp=timestamp, identity=identity, items=items_meta,
        has_more=bool(page.has_more), origins=dict(origins) if origins is not None else None,
        busy_ids=list(busy_conversation_ids),
    )
    if origins is None and built.get('missingOriginIds'):
        origins = project_catalog_origins(owner, project, recipient_origins=recipient_origins)
        built = _rb.invoke('diagnostic', 'project_conv_build_page',
            owner=owner, project=project, scope=scope, timestamp=timestamp, identity=identity, items=items_meta,
            has_more=bool(page.has_more), origins=dict(origins), busy_ids=list(busy_conversation_ids),
        )
    return {
        'conversations': built['conversations'],
        'nextCursor': built['nextCursor'],
        'coverage': built['coverage'],
    }
