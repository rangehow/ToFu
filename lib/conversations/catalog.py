"""Bounded burst coalescing for owner-scoped conversation metadata reads."""
from __future__ import annotations

import copy
import time
from collections.abc import Callable
from dataclasses import dataclass
from typing import Any

from runtime_guards import resolve_resource_budget

from lib.burst_read_coalescer import BurstReadCoalescer
from lib.conversations import _rust_bridge as _rb
from lib.conversations.repository import ConversationRepository
from lib.log import get_logger

_MAX_ACTIVE_GATHERS = 256
_DEFAULT_ACTIVE_GATHERS = resolve_resource_budget("TOFU_STORAGE_RPC_CAPACITY", maximum=_MAX_ACTIVE_GATHERS)
_DEFAULT_GATHER_SECONDS = 0.008
_MAX_GATHER_SECONDS = 0.100
logger = get_logger(__name__)


@dataclass(frozen=True, slots=True)
class _MetadataQueryKey:
    user_id: int
    limit: int
    order_by: str
    settings_keys: tuple[str, ...] | None


@dataclass(frozen=True, slots=True)
class _MetadataPageQueryKey:
    user_id: int
    limit: int
    folder_id: str | None
    before_updated_at: int | None
    before_id: str
    settings_keys: tuple[str, ...] | None


@dataclass(frozen=True, slots=True)
class _MetadataPageValue:
    items: tuple[dict[str, Any], ...]
    total_count: int
    has_more: bool


@dataclass(frozen=True, slots=True)
class ConversationMetadataPage:
    items: list[dict[str, Any]]
    total_count: int
    has_more: bool


def _query_key(*, user_id: int, limit: int, order_by: str, settings_keys: list[str] | tuple[str, ...] | None) -> _MetadataQueryKey:
    r = _rb.invoke("diagnostic", "validate_catalog_query_key", user_id=user_id, limit=limit, order_by=order_by,
                   settings_keys=list(settings_keys) if settings_keys is not None else None)
    return _MetadataQueryKey(user_id=r["user_id"], limit=r["limit"], order_by=r["order_by"],
                             settings_keys=tuple(r["settings_keys"]) if r["settings_keys"] is not None else None)


def _page_query_key(*, user_id: int, limit: int, folder_id: str | None, before_updated_at: int | None,
                    before_id: str, settings_keys: list[str] | tuple[str, ...] | None) -> _MetadataPageQueryKey:
    r = _rb.invoke("diagnostic", "validate_catalog_page_args", user_id=user_id, limit=limit, folder_id=folder_id,
                   before_updated_at=before_updated_at, before_id=before_id,
                   settings_keys=list(settings_keys) if settings_keys is not None else None)
    return _MetadataPageQueryKey(user_id=r["user_id"], limit=r["limit"], folder_id=r["folder_id"],
        before_updated_at=r["before_updated_at"], before_id=r["before_id"],
        settings_keys=tuple(r["settings_keys"]) if r["settings_keys"] is not None else None)


class ConversationMetadataQuery:
    def __init__(self, repository_factory: Callable[[], ConversationRepository] = ConversationRepository, *,
                 max_active_gathers: int = _DEFAULT_ACTIVE_GATHERS, gather_seconds: float = _DEFAULT_GATHER_SECONDS,
                 wait_for_arrivals: Callable[[float], None] = time.sleep) -> None:
        _rb.invoke("domain_batch2_ops", "validate_catalog_query_init",
            max_active_gathers=max_active_gathers, gather_seconds=float(gather_seconds),
            max_limit=_MAX_ACTIVE_GATHERS, max_gather=_MAX_GATHER_SECONDS)
        self._repository_factory, self._max_active_gathers = repository_factory, max_active_gathers
        self._coalescer = BurstReadCoalescer[_MetadataQueryKey | _MetadataPageQueryKey,
                                             tuple[dict[str, Any], ...] | _MetadataPageValue](
            max_active_gathers=max_active_gathers, gather_seconds=gather_seconds,
            wait_for_arrivals=wait_for_arrivals, observe_bypass=self._observe_bypass)

    def _observe_bypass(self, bypassed: int) -> None:
        if bypassed & (bypassed - 1) == 0:
            logger.warning("[ConversationCatalog] gather capacity=%d bypassed_total=%d", self._max_active_gathers, bypassed)

    def _load(self, key: _MetadataQueryKey) -> tuple[dict[str, Any], ...]:
        snaps = self._repository_factory().list(user_id=key.user_id, order_by=key.order_by, limit=key.limit,
                                                include_messages=False, settings_keys=key.settings_keys)
        return tuple(copy.deepcopy(s.metadata) for s in snaps)

    def _load_page(self, key: _MetadataPageQueryKey) -> _MetadataPageValue:
        page = self._repository_factory().list_catalog_page(
            user_id=key.user_id, limit=key.limit, folder_id=key.folder_id,
            before_updated_at=key.before_updated_at, before_id=key.before_id, settings_keys=key.settings_keys)
        return _MetadataPageValue(items=tuple(copy.deepcopy(s.metadata) for s in page.items),
                                  total_count=page.total_count, has_more=page.has_more)

    @staticmethod
    def _caller_copy(rows: tuple[dict[str, Any], ...]) -> list[dict[str, Any]]:
        return [copy.deepcopy(r) for r in rows]

    def list_metadata(self, *, user_id: int, limit: int = 10_000, order_by: str = "updated_at_desc",
                      settings_keys: list[str] | tuple[str, ...] | None = None) -> list[dict[str, Any]]:
        key = _query_key(user_id=user_id, limit=limit, order_by=order_by, settings_keys=settings_keys)
        rows = self._coalescer.run(key, lambda: self._load(key))
        if not isinstance(rows, tuple):
            raise RuntimeError("conversation metadata query returned a page")
        return self._caller_copy(rows)

    def list_metadata_page(self, *, user_id: int, limit: int, folder_id: str | None = None,
                           before_updated_at: int | None = None, before_id: str = "",
                           settings_keys: list[str] | tuple[str, ...] | None = None) -> ConversationMetadataPage:
        key = _page_query_key(user_id=user_id, limit=limit, folder_id=folder_id,
                              before_updated_at=before_updated_at, before_id=before_id, settings_keys=settings_keys)
        page = self._coalescer.run(key, lambda: self._load_page(key))
        if not isinstance(page, _MetadataPageValue):
            raise RuntimeError("conversation metadata page returned rows")
        return ConversationMetadataPage(items=[copy.deepcopy(i) for i in page.items],
                                        total_count=page.total_count, has_more=page.has_more)

    def snapshot(self) -> dict[str, int]:
        snap = self._coalescer.snapshot()
        snap["backingQueries"] = snap.pop("backingReads")
        return snap


_METADATA_QUERY = ConversationMetadataQuery()


def list_conversation_metadata(*, user_id: int, limit: int = 10_000, order_by: str = "updated_at_desc",
                               settings_keys: list[str] | tuple[str, ...] | None = None) -> list[dict[str, Any]]:
    return _METADATA_QUERY.list_metadata(user_id=user_id, limit=limit, order_by=order_by, settings_keys=settings_keys)


def list_conversation_metadata_page(*, user_id: int, limit: int, folder_id: str | None = None,
                                    before_updated_at: int | None = None, before_id: str = "",
                                    settings_keys: list[str] | tuple[str, ...] | None = None) -> ConversationMetadataPage:
    return _METADATA_QUERY.list_metadata_page(user_id=user_id, limit=limit, folder_id=folder_id,
        before_updated_at=before_updated_at, before_id=before_id, settings_keys=settings_keys)


__all__ = ["ConversationMetadataPage", "ConversationMetadataQuery",
           "list_conversation_metadata", "list_conversation_metadata_page"]
