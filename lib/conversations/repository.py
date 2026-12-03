"""Owner-scoped conversation reads over the storage authority."""
from __future__ import annotations

from collections.abc import Iterator, Mapping
from dataclasses import dataclass
from itertools import islice
from typing import Any, Callable

from lib.agent_core.storage_errors import StorageError, is_resource_bound_refusal
from lib.conversations import _rust_bridge as _rb
from lib.log import get_logger

logger = get_logger(__name__)
StorageClientFactory = Callable[..., Any]
_TRANSCRIPT_SCAN_BATCH_SIZE = 4
_HISTORY_SCAN_MAX_BATCH_SIZE = 32
_ACTIVITY_DATE_MAX_INTERVALS = 366
MAX_MESSAGE_WINDOW = 500


def _is_response_too_large(exc: StorageError) -> bool:
    return is_resource_bound_refusal(exc)


def _timestamped_before(message: Mapping[str, Any], bound_ms: int) -> bool:
    ts = message.get("timestamp")
    return not isinstance(ts, bool) and isinstance(ts, (int, float)) and 0 < ts < bound_ms


def _message_page_start(document: Mapping[str, Any], message_count: int, before_sequence: int | None) -> int:
    return _rb.invoke("diagnostic", "validate_message_page_start",
        document={"message_page": document.get("message_page")} if isinstance(document, Mapping) else document,
        message_count=int(message_count), before_sequence=before_sequence)


def _owner_id(user_id: int) -> int:
    return _rb.call("diagnostic", {"action": "validate_owner_id", "user_id": user_id})


def _conversation_id(conversation_id: str) -> str:
    return _rb.invoke("diagnostic", "validate_conversation_id", conversation_id=conversation_id)


@dataclass(frozen=True, slots=True)
class ConversationSnapshot(Mapping[str, Any]):
    metadata: dict[str, Any]
    messages: list[dict[str, Any]]
    message_start: int = 0

    def __getitem__(self, key: str) -> Any:
        return self.messages if key == "messages" else self.metadata[key]

    def __iter__(self) -> Iterator[str]:
        yield from self.metadata
        yield "messages"

    def __len__(self) -> int:
        return len(self.metadata) + 1


@dataclass(frozen=True, slots=True)
class AnchoredMessageWindow:
    snapshot: ConversationSnapshot
    total_count: int
    anchor_sequence: int | None


@dataclass(frozen=True, slots=True)
class ConversationTurnUsage:
    metadata: dict[str, Any]
    message_count: int
    title_fallback: str
    turns: list[dict[str, Any]]


@dataclass(frozen=True, slots=True)
class ConversationCatalogPage:
    items: tuple[ConversationSnapshot, ...]
    total_count: int
    has_more: bool


def _turn_usage_payload(conversation_id, user_id, timestamp_gte, timestamp_lt, title_fallback_characters):
    return _rb.invoke("diagnostic", "validate_turn_usage_payload",
        conversation_id=conversation_id, user_id=user_id, timestamp_gte=timestamp_gte,
        timestamp_lt=timestamp_lt, title_fallback_characters=title_fallback_characters)


def _turn_usage_projection(result: Any) -> ConversationTurnUsage:
    _rb.invoke("diagnostic", "validate_turn_usage_projection",
               result=dict(result) if isinstance(result, Mapping) else result)
    return ConversationTurnUsage(
        metadata=dict(result["metadata"]), message_count=result["message_count"],
        title_fallback=result["title_fallback"], turns=[dict(t) for t in result["turns"]])


def conversation_read_request(conversation_id: str, *, user_id: int, include_messages: bool) -> tuple[str, dict[str, Any]]:
    return "conversation.get", {"conv_id": _conversation_id(conversation_id),
                                "user_id": _owner_id(user_id), "derive_messages": bool(include_messages)}


class ConversationRepository:
    def __init__(self, client_factory: StorageClientFactory | None = None):
        self._client_factory = client_factory

    def _client(self):
        if self._client_factory is not None:
            return self._client_factory(write=False)
        from lib.storage import get_storage_client
        return get_storage_client(write=False)

    @staticmethod
    def _snapshot(document: Mapping[str, Any]) -> ConversationSnapshot:
        metadata, messages = document.get("metadata"), document.get("messages")
        if not isinstance(metadata, Mapping):
            raise RuntimeError("conversation metadata projection is malformed")
        if not isinstance(messages, list) or not all(isinstance(i, Mapping) for i in messages):
            raise RuntimeError("conversation transcript projection is malformed")
        return ConversationSnapshot(metadata=dict(metadata), messages=[dict(i) for i in messages])

    def get(self, conversation_id: str, *, user_id: int, include_messages: bool = True,
            message_window: int | None = None, before_sequence: int | None = None) -> ConversationSnapshot | None:
        doc = self._get_document(conversation_id, user_id=user_id, include_messages=include_messages,
                                 message_window=message_window, before_sequence=before_sequence)
        if doc is None:
            return None
        if not include_messages:
            doc = {**doc, "messages": []}
        return self._snapshot(doc)

    def get_anchored_window(self, conversation_id: str, *, user_id: int, turn_id: str,
                            message_window: int) -> AnchoredMessageWindow | None:
        if not isinstance(turn_id, str) or not 1 <= len(turn_id) <= 128:
            raise ValueError("turn_id must be a 1-128 character Turn ID")
        doc = self._get_document(conversation_id, user_id=user_id, include_messages=True,
                                 message_window=message_window, before_sequence=None, anchor_turn_id=turn_id)
        if doc is None:
            return None
        snap = self._snapshot(doc)
        res = _rb.invoke("conversations_ext", "validate_anchored_window", page=doc.get("message_page"),
                         messages=[{"_turnId": m.get("_turnId")} for m in snap.messages], turn_id=turn_id)
        return AnchoredMessageWindow(
            snapshot=ConversationSnapshot(metadata=snap.metadata, messages=snap.messages, message_start=res["start"]),
            total_count=res["total"], anchor_sequence=res["anchor"])

    def _get_document(self, conversation_id: str, *, user_id: int, include_messages: bool,
                      message_window: int | None, before_sequence: int | None,
                      anchor_turn_id: str | None = None) -> Mapping[str, Any] | None:
        payload = _rb.invoke("conversations_ext", "build_get_document_payload",
            conversation_id=conversation_id, user_id=user_id, include_messages=bool(include_messages),
            message_window=message_window, before_sequence=before_sequence,
            anchor_turn_id=anchor_turn_id, max_window=MAX_MESSAGE_WINDOW)
        return self._client().query("conversation.get", payload)

    def list(self, *, user_id: int, ids: list[str] | tuple[str, ...] | None = None,
             project_path: str | None = None, title_contains: str | None = None,
             updated_at_gte: int | None = None, updated_at_gt: int | None = None,
             created_at_lt: int | None = None, order_by: str = "updated_at_desc", limit: int = 1000,
             include_messages: bool = True, settings_keys: list[str] | tuple[str, ...] | None = None) -> list[ConversationSnapshot]:
        payload = _rb.invoke("diagnostic", "build_list_payload",
            user_id=user_id, ids=list(ids) if isinstance(ids, (list, tuple)) else ids,
            project_path=project_path, title_contains=title_contains, updated_at_gte=updated_at_gte,
            updated_at_gt=updated_at_gt, created_at_lt=created_at_lt, order_by=order_by, limit=limit,
            include_messages=bool(include_messages),
            settings_keys=list(settings_keys) if isinstance(settings_keys, (list, tuple)) else settings_keys)
        docs = self._client().query("conversation.list", payload) or []
        if not isinstance(docs, list):
            raise RuntimeError("conversation list projection is malformed")
        return [self._snapshot(d) for d in docs]

    def list_catalog_page(self, *, user_id: int, limit: int, folder_id: str | None = None,
                          before_updated_at: int | None = None, before_id: str = "",
                          settings_keys: list[str] | tuple[str, ...] | None = None) -> ConversationCatalogPage:
        args = _rb.invoke("diagnostic", "validate_catalog_page_args",
            user_id=user_id, limit=limit, folder_id=folder_id, before_updated_at=before_updated_at,
            before_id=before_id,
            settings_keys=list(settings_keys) if isinstance(settings_keys, (list, tuple)) else settings_keys)
        payload: dict[str, Any] = {
            "user_id": args["user_id"], "catalog_page": True, "include_messages": False,
            "order_by": "updated_at_desc", "limit": args["limit"], "before_id": args["before_id"],
            **({k: args[k] for k in ("folder_id", "before_updated_at", "settings_keys") if args[k] is not None})}
        res = self._client().query("conversation.list", payload)
        checked = _rb.invoke("domain_batch2_ops", "validate_catalog_page_result",
                             result=dict(res) if isinstance(res, Mapping) else res, limit=int(limit))
        return ConversationCatalogPage(
            items=tuple(self._snapshot(d) for d in res["items"]),
            total_count=checked["total_count"], has_more=checked["has_more"])

    def scan_bounded(self, *, user_id: int, updated_at_gte: int | None = None, updated_at_gt: int | None = None,
                     created_at_lt: int | None = None, order_by: str = "updated_at_desc", limit: int = 1000,
                     settings_keys: list[str] | tuple[str, ...] | None = None,
                     batch_size: int = _TRANSCRIPT_SCAN_BATCH_SIZE,
                     oversized_messages_since_ms: int | None = None) -> tuple[int, Iterator[ConversationSnapshot]]:
        _rb.invoke("domain_batch2_ops", "validate_scan_bounded_args", batch_size=batch_size,
                   max_batch=_HISTORY_SCAN_MAX_BATCH_SIZE, oversized_messages_since_ms=oversized_messages_since_ms)
        meta = self.list(user_id=user_id, updated_at_gte=updated_at_gte, updated_at_gt=updated_at_gt,
                         created_at_lt=created_at_lt, order_by=order_by, limit=limit,
                         include_messages=False, settings_keys=[])
        cids = [str(r["id"]) for r in meta]
        def snapshots() -> Iterator[ConversationSnapshot]:
            for start in range(0, len(cids), batch_size):
                yield from self._hydrate_id_batch(cids[start:start + batch_size], user_id=user_id,
                    settings_keys=settings_keys, oversized_messages_since_ms=oversized_messages_since_ms)
        return len(cids), snapshots()

    def activity_counts(self, *, user_id: int, updated_at_gte: int,
                        day_boundaries_ms: list[int] | tuple[int, ...],
                        created_at_lt: int | None = None, limit: int = 10_000) -> tuple[int, list[int]]:
        boundaries = list(day_boundaries_ms)
        payload = _rb.invoke("conversations_ext", "validate_activity_counts_args",
            user_id=user_id, updated_at_gte=updated_at_gte, day_boundaries_ms=boundaries,
            created_at_lt=created_at_lt, limit=limit, max_intervals=_ACTIVITY_DATE_MAX_INTERVALS)
        res = self._client().query("conversation.activity_dates", payload)
        checked = _rb.invoke("conversations_ext", "validate_activity_counts_result",
            result=dict(res) if isinstance(res, Mapping) else res,
            limit=payload["limit"], interval_count=len(boundaries) - 1)
        return checked["candidate_count"], checked["counts"]

    def turn_usage(self, conversation_id: str, *, user_id: int, timestamp_gte: int, timestamp_lt: int,
                   title_fallback_characters: int = 0) -> ConversationTurnUsage | None:
        payload = _turn_usage_payload(conversation_id, user_id, timestamp_gte, timestamp_lt, title_fallback_characters)
        res = self._client().query("conversation.turn_usage", payload)
        return None if res is None else _turn_usage_projection(res)

    def read_turn_usage_batch(self, conversation_ids: list[str], *, user_id: int,
                              timestamp_gte: int, timestamp_lt: int) -> Iterator[tuple[str, ConversationTurnUsage | None]]:
        from lib.storage.port import query_many
        remaining = iter(conversation_ids)
        while batch := list(islice(remaining, _HISTORY_SCAN_MAX_BATCH_SIZE)):
            reqs = [("conversation.turn_usage", _turn_usage_payload(cid, user_id, timestamp_gte, timestamp_lt, 0)) for cid in batch]
            for cid, ans in zip(batch, query_many(self._client(), reqs), strict=True):
                if isinstance(ans, StorageError):
                    raise ans
                yield cid, None if ans is None else _turn_usage_projection(ans)

    def scan_turn_usage(self, *, user_id: int, updated_at_gte: int, created_at_lt: int, timestamp_gte: int,
                        timestamp_lt: int, limit: int = 1000, title_fallback_characters: int = 0) -> tuple[int, Iterator[ConversationTurnUsage]]:
        meta = self.list(user_id=user_id, updated_at_gte=updated_at_gte, created_at_lt=created_at_lt,
                         order_by="updated_at_desc", limit=limit, include_messages=False, settings_keys=[])
        cids = [str(r["id"]) for r in meta]
        def projections() -> Iterator[ConversationTurnUsage]:
            for cid in cids:
                if (u := self.turn_usage(cid, user_id=user_id, timestamp_gte=timestamp_gte,
                                         timestamp_lt=timestamp_lt, title_fallback_characters=title_fallback_characters)) is not None:
                    yield u
        return len(cids), projections()

    def _hydrate_id_batch(self, conversation_ids: list[str], *, user_id: int,
                          settings_keys: list[str] | tuple[str, ...] | None,
                          oversized_messages_since_ms: int | None) -> Iterator[ConversationSnapshot]:
        if not conversation_ids:
            return
        try:
            snaps = self.list(user_id=user_id, ids=conversation_ids, limit=len(conversation_ids),
                              include_messages=True, settings_keys=settings_keys)
        except StorageError as exc:
            if not _is_response_too_large(exc):
                raise
            if len(conversation_ids) > 1:
                mid = len(conversation_ids) // 2
                for half in (conversation_ids[:mid], conversation_ids[mid:]):
                    yield from self._hydrate_id_batch(half, user_id=user_id, settings_keys=settings_keys,
                                                      oversized_messages_since_ms=oversized_messages_since_ms)
                return
            if oversized_messages_since_ms is None:
                raise
            if (snap := self._read_messages_since(conversation_ids[0], user_id=user_id,
                    since_ms=oversized_messages_since_ms, settings_keys=settings_keys)) is not None:
                yield snap
            return
        by_id = {str(s["id"]): s for s in snaps}
        for cid in conversation_ids:
            if (s := by_id.get(cid)) is not None:
                yield s

    def _message_windows(self, conversation_id: str, *, user_id: int) -> Iterator[tuple[ConversationSnapshot, int, int]]:
        doc = self._get_document(conversation_id, user_id=user_id, include_messages=True, message_window=1, before_sequence=None)
        if doc is None:
            return
        probe = self._snapshot(doc)
        _message_page_start(doc, len(probe.messages), None)
        total = doc["message_page"]["total_count"]
        if total == 0:
            yield probe, 0, 0
            return
        window, before_seq = max(1, min(MAX_MESSAGE_WINDOW, total // 2)), total
        while True:
            try:
                doc = self._get_document(conversation_id, user_id=user_id, include_messages=True,
                                         message_window=window, before_sequence=before_seq)
            except StorageError as exc:
                if not _is_response_too_large(exc) or window == 1:
                    raise
                window //= 2
                continue
            if doc is None:
                return
            snap = self._snapshot(doc)
            start = _message_page_start(doc, len(snap.messages), before_seq)
            yield snap, start, doc["message_page"]["total_count"]
            if start == 0:
                return
            before_seq = start

    def get_complete(self, conversation_id: str, *, user_id: int) -> ConversationSnapshot | None:
        try:
            return self.get(conversation_id, user_id=user_id)
        except StorageError as exc:
            if not _is_response_too_large(exc):
                raise
        metadata, revision, total, windows = None, None, None, []
        for win, start, wtotal in self._message_windows(conversation_id, user_id=user_id):
            if metadata is None:
                metadata, revision, total = win.metadata, win.metadata.get("rev"), wtotal
                if isinstance(revision, bool) or not isinstance(revision, int):
                    raise RuntimeError("conversation revision is malformed")
                changed = start + len(win.messages) != total
            else:
                changed = win.metadata.get("rev") != revision or wtotal != total
            if changed:
                raise StorageError("database_conflict", "conversation changed during a windowed read", operation_id="conversation.get")
            windows.append(win.messages)
            if start == 0:
                break
        else:
            return None
        messages = [m for page in reversed(windows) for m in page]
        logger.info("[Conversations] %s exceeds one storage response; read all %d messages at revision %d in %d windows",
                    conversation_id, len(messages), revision, len(windows) + 1)
        return ConversationSnapshot(metadata=metadata, messages=messages)

    def _read_messages_since(self, conversation_id: str, *, user_id: int, since_ms: int,
                             settings_keys: list[str] | tuple[str, ...] | None) -> ConversationSnapshot | None:
        metadata, end, suffix, windows = None, 0, [], 0
        for win, start, _total in self._message_windows(conversation_id, user_id=user_id):
            wmsgs, windows = win.messages, windows + 1
            if metadata is None:
                metadata, end = win.metadata, start + len(wmsgs)
            boundary = _rb.invoke("domain_batch2_ops", "find_timestamp_boundary",
                since_ms=since_ms, timestamps=[m.get("timestamp") for m in wmsgs])
            suffix[:0] = wmsgs if boundary is None else wmsgs[boundary + 1:]
            if boundary is not None or start == 0:
                break
        else:
            return None
        if end:
            logger.info("[Conversations] %s exceeds one storage response; read the last %d of %s messages back to %d in %d windows",
                        conversation_id, len(suffix), metadata.get("msg_count"), since_ms, windows + 1)
        if settings_keys is not None:
            settings = metadata.get("settings")
            if not isinstance(settings, Mapping):
                raise RuntimeError("conversation settings projection is malformed")
            metadata["settings"] = {k: settings[k] for k in (s.strip() for s in settings_keys) if k in settings}
        return ConversationSnapshot(metadata=metadata, messages=suffix, message_start=end - len(suffix))

    def search_ids(self, query: str, *, user_id: int, limit: int = 200) -> list[str]:
        payload = _rb.invoke("conversations_ext", "validate_search_ids_args", query=query, user_id=user_id, limit=limit)
        if payload is None:
            return []
        hits = self._client().query("conversation.search", payload) or []
        return _rb.invoke("conversations_ext", "validate_search_ids_result", hits=hits)


def get_conversation(conversation_id: str, *, user_id: int, include_messages: bool = True,
                     message_window: int | None = None, before_sequence: int | None = None) -> ConversationSnapshot | None:
    return ConversationRepository().get(conversation_id, user_id=user_id, include_messages=include_messages,
                                        message_window=message_window, before_sequence=before_sequence)


def list_conversations(*, user_id: int, ids: list[str] | tuple[str, ...] | None = None,
                       project_path: str | None = None, title_contains: str | None = None,
                       updated_at_gte: int | None = None, updated_at_gt: int | None = None,
                       created_at_lt: int | None = None, order_by: str = "updated_at_desc", limit: int = 1000,
                       include_messages: bool = True, settings_keys: list[str] | tuple[str, ...] | None = None) -> list[ConversationSnapshot]:
    return ConversationRepository().list(user_id=user_id, ids=ids, project_path=project_path, title_contains=title_contains,
        updated_at_gte=updated_at_gte, updated_at_gt=updated_at_gt, created_at_lt=created_at_lt, order_by=order_by,
        limit=limit, include_messages=include_messages, settings_keys=settings_keys)


def scan_conversations_bounded(*, user_id: int, updated_at_gte: int | None = None, updated_at_gt: int | None = None,
                               created_at_lt: int | None = None, order_by: str = "updated_at_desc", limit: int = 1000,
                               settings_keys: list[str] | tuple[str, ...] | None = None,
                               batch_size: int = _TRANSCRIPT_SCAN_BATCH_SIZE,
                               oversized_messages_since_ms: int | None = None) -> tuple[int, Iterator[ConversationSnapshot]]:
    return ConversationRepository().scan_bounded(user_id=user_id, updated_at_gte=updated_at_gte,
        updated_at_gt=updated_at_gt, created_at_lt=created_at_lt, order_by=order_by, limit=limit,
        settings_keys=settings_keys, batch_size=batch_size, oversized_messages_since_ms=oversized_messages_since_ms)


def count_conversation_activity_intervals(*, user_id: int, updated_at_gte: int,
                                          day_boundaries_ms: list[int] | tuple[int, ...],
                                          created_at_lt: int | None = None, limit: int = 10_000) -> tuple[int, list[int]]:
    return ConversationRepository().activity_counts(user_id=user_id, updated_at_gte=updated_at_gte,
        day_boundaries_ms=day_boundaries_ms, created_at_lt=created_at_lt, limit=limit)


def scan_conversation_turn_usage(*, user_id: int, updated_at_gte: int, created_at_lt: int, timestamp_gte: int,
                                 timestamp_lt: int, limit: int = 1000, title_fallback_characters: int = 0) -> tuple[int, Iterator[ConversationTurnUsage]]:
    return ConversationRepository().scan_turn_usage(user_id=user_id, updated_at_gte=updated_at_gte,
        created_at_lt=created_at_lt, timestamp_gte=timestamp_gte, timestamp_lt=timestamp_lt,
        limit=limit, title_fallback_characters=title_fallback_characters)


def search_conversation_page(query: str, *, user_id: int, limit: int = 200, cursor: str | None = None) -> dict:
    if isinstance(limit, bool) or not isinstance(limit, int) or not 1 <= limit <= 200:
        raise ValueError('search page limit must be between 1 and 200')
    page = ConversationRepository()._client().query('conversation.search', {
        'query': query.strip(), 'user_id': _owner_id(user_id), 'limit': limit, 'page': True, 'cursor': cursor})
    _rb.invoke("conversations_ext", "validate_repo_search_page_result", page=page)
    return page


def get_anchored_conversation_window(conversation_id: str, *, user_id: int, turn_id: str,
                                     message_window: int) -> AnchoredMessageWindow | None:
    return ConversationRepository().get_anchored_window(conversation_id, user_id=user_id, turn_id=turn_id,
                                                        message_window=message_window)


def search_conversation_ids(query: str, *, user_id: int, limit: int = 200) -> list[str]:
    return ConversationRepository().search_ids(query, user_id=user_id, limit=limit)


__all__ = [
    "AnchoredMessageWindow", "ConversationCatalogPage", "ConversationRepository", "ConversationSnapshot",
    "ConversationTurnUsage", "get_conversation", "list_conversations", "scan_conversations_bounded",
    "scan_conversation_turn_usage", "count_conversation_activity_intervals",
    "get_anchored_conversation_window", "search_conversation_ids", "search_conversation_page",
]
