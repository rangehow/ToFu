"""Owner-scoped conversation reads over the storage authority.

Responsibility
--------------
Expose conversation metadata and the main-lane transcript projection to
domain services. The storage sidecar remains the only runtime authority and
chooses SQLite or PostgreSQL behind its semantic protocol.

Entry points
------------
``get_conversation`` reads one owner-scoped full, metadata-only, or bounded-page
snapshot.
``ConversationRepository.get_complete`` reads one whole transcript at one
revision, in message windows when it exceeds any single storage response.
``list_conversations`` reads a bounded, filtered snapshot set.
``ConversationRepository.list_catalog_page`` reads one metadata page plus its
authoritative total without materializing the owner's complete archive.
``count_conversation_activity_intervals`` counts activity through timestamp-
only authority projections rather than hydrating transcript content.
``scan_conversation_turn_usage`` lists lightweight candidates, then reads each
one's per-Turn usage rows (``conversation.turn_usage``) for a time window;
no transcript content crosses the RPC.
``scan_conversations_bounded`` lists lightweight candidates first, then
hydrates transcripts in small RPC batches so archive scans cannot build one
oversize storage frame. Given a time bound, a transcript too large for any
single response is paged backward in message windows to that bound instead.
``search_conversation_ids`` searches the authority without loading transcripts.

Dependencies
------------
Only ``lib.storage.get_storage_client``, the stable storage error envelope and
``lib.log``.
Callers never receive a database connection, SQL row, archive blob, or
storage-mode switch.
"""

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
    """SQL frame-limit or native response-budget refusal of one read."""
    return is_resource_bound_refusal(exc)


def _timestamped_before(message: Mapping[str, Any], bound_ms: int) -> bool:
    timestamp = message.get("timestamp")
    return (
        not isinstance(timestamp, bool)
        and isinstance(timestamp, (int, float))
        and 0 < timestamp < bound_ms
    )


def _message_page_start(
    document: Mapping[str, Any],
    message_count: int,
    before_sequence: int | None,
) -> int:
    """Validate one window's ``message_page`` and return its first sequence."""
    return _rb.invoke("diagnostic", "validate_message_page_start",
        document={"message_page": document.get("message_page")} if isinstance(document, Mapping) else document,
        message_count=int(message_count), before_sequence=before_sequence,
    )


def _owner_id(user_id: int) -> int:
    return _rb.call("diagnostic", {"action": "validate_owner_id", "user_id": user_id})


def _conversation_id(conversation_id: str) -> str:
    return _rb.invoke("diagnostic", "validate_conversation_id", conversation_id=conversation_id)


@dataclass(frozen=True, slots=True)
class ConversationSnapshot(Mapping[str, Any]):
    """Stable domain projection; metadata stays separate from transcript.

    ``message_start`` is the absolute main-lane sequence of ``messages[0]``:
    0 for a complete transcript; the first retained sequence when an
    oversized transcript was read back in windows (``metadata.msg_count``
    still counts the whole transcript). Consumers that place a message by
    its position in the full conversation add it to the local index.
    """

    metadata: dict[str, Any]
    messages: list[dict[str, Any]]
    message_start: int = 0

    def __getitem__(self, key: str) -> Any:
        if key == "messages":
            return self.messages
        return self.metadata[key]

    def __iter__(self) -> Iterator[str]:
        yield from self.metadata
        yield "messages"

    def __len__(self) -> int:
        return len(self.metadata) + 1


@dataclass(frozen=True, slots=True)
class AnchoredMessageWindow:
    """One bounded transcript window placed around a main-lane Turn.

    ``snapshot.message_start`` is the absolute main-lane sequence of the first
    message; ``anchor_sequence`` is the Turn's sequence, or None when it is
    not a main-lane Turn of the conversation (then the window is empty).
    """

    snapshot: ConversationSnapshot
    total_count: int
    anchor_sequence: int | None


@dataclass(frozen=True, slots=True)
class ConversationTurnUsage:
    """One conversation's per-Turn usage projection; no transcript content.

    ``turns`` holds the usage-bearing main-lane messages whose Turn time is
    in the requested window, plus archive messages whose time is unknown;
    each row carries ``index`` (its main-lane sequence), ``usage``,
    ``timestamp`` when known and the attribution fields it stored (``model``,
    ``preset``, ``effort``, ``provider_id``, ``providerId``). ``message_count``
    counts the whole main lane. ``title_fallback`` is the first message's
    content prefix when the conversation has no title and one was requested.
    """

    metadata: dict[str, Any]
    message_count: int
    title_fallback: str
    turns: list[dict[str, Any]]


def _turn_usage_payload(conversation_id, user_id, timestamp_gte, timestamp_lt,
                        title_fallback_characters):
    return _rb.invoke("diagnostic", "validate_turn_usage_payload",
        conversation_id=conversation_id, user_id=user_id, timestamp_gte=timestamp_gte,
        timestamp_lt=timestamp_lt, title_fallback_characters=title_fallback_characters,
    )


def _turn_usage_projection(result: Any) -> ConversationTurnUsage:
    _rb.invoke("diagnostic", "validate_turn_usage_projection",
        result=dict(result) if isinstance(result, Mapping) else result,
    )
    return ConversationTurnUsage(
        metadata=dict(result["metadata"]),
        message_count=result["message_count"],
        title_fallback=result["title_fallback"],
        turns=[dict(turn) for turn in result["turns"]],
    )


@dataclass(frozen=True, slots=True)
class ConversationCatalogPage:
    """One bounded owner-scoped metadata page from a single read snapshot."""

    items: tuple[ConversationSnapshot, ...]
    total_count: int
    has_more: bool


def conversation_read_request(conversation_id: str, *, user_id: int,
                              include_messages: bool) -> tuple[str, dict[str, Any]]:
    """The ``(operation, payload)`` of ``ConversationRepository.get`` without a window.

    A batched reader (``lib.tasks_pkg.round_reads``) lists it so that the
    repository read, routed through that reader, takes the batched answer.
    """
    return "conversation.get", {
        "conv_id": _conversation_id(conversation_id),
        "user_id": _owner_id(user_id),
        "derive_messages": bool(include_messages),
    }


class ConversationRepository:
    """Stateless adapter around the semantic storage protocol."""

    def __init__(self, client_factory: StorageClientFactory | None = None):
        self._client_factory = client_factory

    def _client(self):
        if self._client_factory is not None:
            return self._client_factory(write=False)
        from lib.storage import get_storage_client
        return get_storage_client(write=False)

    @staticmethod
    def _snapshot(document: Mapping[str, Any]) -> ConversationSnapshot:
        metadata = document.get("metadata")
        messages = document.get("messages")
        if not isinstance(metadata, Mapping):
            raise RuntimeError("conversation metadata projection is malformed")
        if not isinstance(messages, list) or not all(
            isinstance(item, Mapping) for item in messages
        ):
            raise RuntimeError("conversation transcript projection is malformed")
        return ConversationSnapshot(
            metadata=dict(metadata),
            messages=[dict(item) for item in messages],
        )

    def get(
        self,
        conversation_id: str,
        *,
        user_id: int,
        include_messages: bool = True,
        message_window: int | None = None,
        before_sequence: int | None = None,
    ) -> ConversationSnapshot | None:
        document = self._get_document(
            conversation_id,
            user_id=user_id,
            include_messages=include_messages,
            message_window=message_window,
            before_sequence=before_sequence,
        )
        if document is None:
            return None
        if not include_messages:
            document = dict(document)
            document["messages"] = []
        return self._snapshot(document)

    def get_anchored_window(
        self,
        conversation_id: str,
        *,
        user_id: int,
        turn_id: str,
        message_window: int,
    ) -> AnchoredMessageWindow | None:
        """Read the window around one main-lane Turn (both authorities).

        The authority ends the window at ``S + 1 + message_window // 2`` for
        the Turn's sequence S. A returned anchor is verified against the
        delivered Turn identity, so a drifting projection fails loudly.
        """
        if not isinstance(turn_id, str) or not 1 <= len(turn_id) <= 128:
            raise ValueError("turn_id must be a 1-128 character Turn ID")
        document = self._get_document(
            conversation_id,
            user_id=user_id,
            include_messages=True,
            message_window=message_window,
            before_sequence=None,
            anchor_turn_id=turn_id,
        )
        if document is None:
            return None
        snapshot = self._snapshot(document)
        res = _rb.invoke("conversations_ext", "validate_anchored_window",
            page=document.get("message_page"),
            messages=[{"_turnId": m.get("_turnId")} for m in snapshot.messages], turn_id=turn_id,
        )
        return AnchoredMessageWindow(
            snapshot=ConversationSnapshot(
                metadata=snapshot.metadata, messages=snapshot.messages,
                message_start=res["start"]),
            total_count=res["total"],
            anchor_sequence=res["anchor"],
        )

    def _get_document(
        self,
        conversation_id: str,
        *,
        user_id: int,
        include_messages: bool,
        message_window: int | None,
        before_sequence: int | None,
        anchor_turn_id: str | None = None,
    ) -> Mapping[str, Any] | None:
        payload = _rb.invoke("conversations_ext", "build_get_document_payload",
            conversation_id=conversation_id, user_id=user_id, include_messages=bool(include_messages),
            message_window=message_window, before_sequence=before_sequence, anchor_turn_id=anchor_turn_id,
            max_window=MAX_MESSAGE_WINDOW,
        )
        return self._client().query("conversation.get", payload)

    def list(
        self,
        *,
        user_id: int,
        ids: list[str] | tuple[str, ...] | None = None,
        project_path: str | None = None,
        title_contains: str | None = None,
        updated_at_gte: int | None = None,
        updated_at_gt: int | None = None,
        created_at_lt: int | None = None,
        order_by: str = "updated_at_desc",
        limit: int = 1000,
        include_messages: bool = True,
        settings_keys: list[str] | tuple[str, ...] | None = None,
    ) -> list[ConversationSnapshot]:
        payload = _rb.invoke("diagnostic", "build_list_payload",
            user_id=user_id, ids=list(ids) if isinstance(ids, (list, tuple)) else ids,
            project_path=project_path, title_contains=title_contains, updated_at_gte=updated_at_gte,
            updated_at_gt=updated_at_gt, created_at_lt=created_at_lt, order_by=order_by, limit=limit,
            include_messages=bool(include_messages),
            settings_keys=list(settings_keys) if isinstance(settings_keys, (list, tuple))
                              else settings_keys,
        )
        documents = self._client().query("conversation.list", payload) or []
        if not isinstance(documents, list):
            raise RuntimeError("conversation list projection is malformed")
        return [self._snapshot(document) for document in documents]

    def list_catalog_page(
        self,
        *,
        user_id: int,
        limit: int,
        folder_id: str | None = None,
        before_updated_at: int | None = None,
        before_id: str = "",
        settings_keys: list[str] | tuple[str, ...] | None = None,
    ) -> ConversationCatalogPage:
        """Read a cursor page and complete matching count in one Sidecar RPC."""
        args = _rb.invoke("diagnostic", "validate_catalog_page_args",
            user_id=user_id, limit=limit, folder_id=folder_id, before_updated_at=before_updated_at,
            before_id=before_id,
            settings_keys=list(settings_keys) if isinstance(settings_keys, (list, tuple))
                              else settings_keys,
        )
        payload: dict[str, Any] = {
            "user_id": args["user_id"],
            "catalog_page": True,
            "include_messages": False,
            "order_by": "updated_at_desc",
            "limit": args["limit"],
            "before_id": args["before_id"],
        }
        if args["folder_id"] is not None:
            payload["folder_id"] = args["folder_id"]
        if args["before_updated_at"] is not None:
            payload["before_updated_at"] = args["before_updated_at"]
        if args["settings_keys"] is not None:
            payload["settings_keys"] = args["settings_keys"]

        result = self._client().query("conversation.list", payload)
        if not isinstance(result, Mapping):
            raise RuntimeError("conversation catalog page is malformed")
        documents = result.get("items")
        total_count = result.get("total_count")
        has_more = result.get("has_more")
        if not isinstance(documents, list) or not all(
            isinstance(document, Mapping) for document in documents
        ):
            raise RuntimeError("conversation catalog items are malformed")
        if (
            isinstance(total_count, bool)
            or not isinstance(total_count, int)
            or total_count < len(documents)
            or len(documents) > limit
        ):
            raise RuntimeError("conversation catalog total is malformed")
        if not isinstance(has_more, bool):
            raise RuntimeError("conversation catalog cursor is malformed")
        return ConversationCatalogPage(
            items=tuple(self._snapshot(document) for document in documents),
            total_count=total_count,
            has_more=has_more,
        )

    def scan_bounded(
        self,
        *,
        user_id: int,
        updated_at_gte: int | None = None,
        updated_at_gt: int | None = None,
        created_at_lt: int | None = None,
        order_by: str = "updated_at_desc",
        limit: int = 1000,
        settings_keys: list[str] | tuple[str, ...] | None = None,
        batch_size: int = _TRANSCRIPT_SCAN_BATCH_SIZE,
        oversized_messages_since_ms: int | None = None,
    ) -> tuple[int, Iterator[ConversationSnapshot]]:
        """Return candidate count plus a lazy, frame-bounded transcript scan.

        The first request is metadata-only. Transcript bodies are then loaded
        by owner-scoped ID batches, so a month/report scan never asks the
        Sidecar to serialize an entire personal archive into one 64 MiB frame.
        A rare oversize batch is split recursively; an individual conversation
        that exceeds the protocol frame still fails loudly instead of yielding
        incomplete analytics.

        ``oversized_messages_since_ms`` is a time-window contract for that
        last case: the single conversation is read backward in bounded
        message windows and its snapshot holds exactly the messages after the
        newest message timestamped before the bound (``msg_count`` still
        counts the whole transcript, and ``message_start`` is the absolute
        sequence of the first retained message). Sequence order is append
        order, so the unread older messages, including untimestamped ones,
        predate the bound. A window that cannot carry even one message fails
        loudly.
        """
        if (
            isinstance(batch_size, bool)
            or not isinstance(batch_size, int)
            or not 1 <= batch_size <= _HISTORY_SCAN_MAX_BATCH_SIZE
        ):
            raise ValueError(
                "batch_size must be an integer between 1 and "
                f"{_HISTORY_SCAN_MAX_BATCH_SIZE}"
            )
        if oversized_messages_since_ms is not None and (
            isinstance(oversized_messages_since_ms, bool)
            or not isinstance(oversized_messages_since_ms, int)
        ):
            raise ValueError("oversized_messages_since_ms must be an integer")
        metadata = self.list(
            user_id=user_id,
            updated_at_gte=updated_at_gte,
            updated_at_gt=updated_at_gt,
            created_at_lt=created_at_lt,
            order_by=order_by,
            limit=limit,
            include_messages=False,
            settings_keys=[],
        )
        conversation_ids = [str(row["id"]) for row in metadata]

        def snapshots() -> Iterator[ConversationSnapshot]:
            for start in range(0, len(conversation_ids), batch_size):
                batch = conversation_ids[start:start + batch_size]
                yield from self._hydrate_id_batch(
                    batch,
                    user_id=user_id,
                    settings_keys=settings_keys,
                    oversized_messages_since_ms=oversized_messages_since_ms,
                )

        return len(conversation_ids), snapshots()

    def activity_counts(
        self,
        *,
        user_id: int,
        updated_at_gte: int,
        day_boundaries_ms: list[int] | tuple[int, ...],
        created_at_lt: int | None = None,
        limit: int = 10_000,
    ) -> tuple[int, list[int]]:
        """Count distinct active conversations in explicit time intervals."""
        boundaries = list(day_boundaries_ms)
        payload = _rb.invoke("conversations_ext", "validate_activity_counts_args",
            user_id=user_id, updated_at_gte=updated_at_gte, day_boundaries_ms=boundaries,
            created_at_lt=created_at_lt, limit=limit, max_intervals=_ACTIVITY_DATE_MAX_INTERVALS,
        )
        result = self._client().query("conversation.activity_dates", payload)
        checked = _rb.invoke("conversations_ext", "validate_activity_counts_result",
            result=dict(result) if isinstance(result, Mapping) else result, limit=payload["limit"],
            interval_count=len(boundaries) - 1,
        )
        return checked["candidate_count"], checked["counts"]

    def turn_usage(
        self,
        conversation_id: str,
        *,
        user_id: int,
        timestamp_gte: int,
        timestamp_lt: int,
        title_fallback_characters: int = 0,
    ) -> ConversationTurnUsage | None:
        """Read one conversation's usage rows in ``[gte, lt)`` Turn time."""
        payload = _turn_usage_payload(conversation_id, user_id, timestamp_gte,
                                      timestamp_lt, title_fallback_characters)
        result = self._client().query("conversation.turn_usage", payload)
        return None if result is None else _turn_usage_projection(result)

    def read_turn_usage_batch(
        self,
        conversation_ids: list[str],
        *,
        user_id: int,
        timestamp_gte: int,
        timestamp_lt: int,
    ) -> Iterator[tuple[str, ConversationTurnUsage | None]]:
        """Hydrate known history candidates in order using the shared storage pipeline.

        Reuse the history scan's response-residency bound, so a long history
        never keeps every raw response alive at once. Missing rows and errors
        have the same meaning as a single ``turn_usage`` call.
        """
        from lib.storage.port import query_many

        remaining = iter(conversation_ids)
        while batch := list(islice(remaining, _HISTORY_SCAN_MAX_BATCH_SIZE)):
            requests = [("conversation.turn_usage", _turn_usage_payload(
                conversation_id, user_id, timestamp_gte, timestamp_lt, 0))
                for conversation_id in batch]
            for conversation_id, answer in zip(batch, query_many(self._client(), requests), strict=True):
                if isinstance(answer, StorageError):
                    raise answer
                yield conversation_id, None if answer is None else _turn_usage_projection(answer)

    def scan_turn_usage(
        self,
        *,
        user_id: int,
        updated_at_gte: int,
        created_at_lt: int,
        timestamp_gte: int,
        timestamp_lt: int,
        limit: int = 1000,
        title_fallback_characters: int = 0,
    ) -> tuple[int, Iterator[ConversationTurnUsage]]:
        """Candidate count plus a lazy per-conversation usage projection.

        Candidates are listed metadata-only; each one's usage rows are then
        read in its own bounded response. A conversation deleted after the
        listing is skipped; any other failure propagates.
        """
        metadata = self.list(
            user_id=user_id,
            updated_at_gte=updated_at_gte,
            created_at_lt=created_at_lt,
            order_by="updated_at_desc",
            limit=limit,
            include_messages=False,
            settings_keys=[],
        )
        conversation_ids = [str(row["id"]) for row in metadata]

        def projections() -> Iterator[ConversationTurnUsage]:
            for conversation_id in conversation_ids:
                usage = self.turn_usage(
                    conversation_id,
                    user_id=user_id,
                    timestamp_gte=timestamp_gte,
                    timestamp_lt=timestamp_lt,
                    title_fallback_characters=title_fallback_characters,
                )
                if usage is not None:
                    yield usage

        return len(conversation_ids), projections()

    def _hydrate_id_batch(
        self,
        conversation_ids: list[str],
        *,
        user_id: int,
        settings_keys: list[str] | tuple[str, ...] | None,
        oversized_messages_since_ms: int | None,
    ) -> Iterator[ConversationSnapshot]:
        """Split rejected batches; window or fail one oversized transcript."""
        if not conversation_ids:
            return
        try:
            snapshots = self.list(
                user_id=user_id,
                ids=conversation_ids,
                limit=len(conversation_ids),
                include_messages=True,
                settings_keys=settings_keys,
            )
        except StorageError as exc:
            if not _is_response_too_large(exc):
                raise
            if len(conversation_ids) > 1:
                midpoint = len(conversation_ids) // 2
                for half in (conversation_ids[:midpoint],
                             conversation_ids[midpoint:]):
                    yield from self._hydrate_id_batch(
                        half,
                        user_id=user_id,
                        settings_keys=settings_keys,
                        oversized_messages_since_ms=oversized_messages_since_ms,
                    )
                return
            if oversized_messages_since_ms is None:
                raise
            snapshot = self._read_messages_since(
                conversation_ids[0],
                user_id=user_id,
                since_ms=oversized_messages_since_ms,
                settings_keys=settings_keys,
            )
            if snapshot is not None:
                yield snapshot
            return
        by_id = {str(snapshot["id"]): snapshot for snapshot in snapshots}
        for conversation_id in conversation_ids:
            snapshot = by_id.get(conversation_id)
            if snapshot is not None:
                yield snapshot

    def _message_windows(
        self,
        conversation_id: str,
        *,
        user_id: int,
    ) -> Iterator[tuple[ConversationSnapshot, int, int]]:
        """Yield one oversized transcript's message windows newest-first.

        Each item is ``(window, start, total)``: one storage response, the
        absolute sequence of its first message, and the message count that
        response reported. Both authorities window by main-lane sequence:
        ``message_window=W`` with ``before_sequence=B`` returns sequences
        ``[max(0, B - W), B)`` in order (``B`` defaults to the message count)
        and reports them in ``message_page``, whose ``start`` is the next
        cursor. Neither shrinks a window to its response bound (native byte
        budget, SQL frame); both refuse it with the whole-transcript signal. A
        one-message tail window is read first: its ``message_page.total_count``
        is the authoritative total (a listing ``msg_count`` can be missing or
        stale), and the refused whole read that would exceed it is never
        attempted. Read windows therefore start at half of that total and
        halve on every refusal; a refused one-message window fails loudly.
        An empty transcript yields that probe; a conversation that disappears
        ends the iteration before the window starting at sequence 0.
        """
        document = self._get_document(
            conversation_id,
            user_id=user_id,
            include_messages=True,
            message_window=1,
            before_sequence=None,
        )
        if document is None:
            return
        probe = self._snapshot(document)
        # Validates the tail page and its authoritative total.
        _message_page_start(document, len(probe.messages), None)
        total = document["message_page"]["total_count"]
        if total == 0:
            yield probe, 0, 0
            return
        window = max(1, min(MAX_MESSAGE_WINDOW, total // 2))
        before_sequence = total
        while True:
            try:
                document = self._get_document(
                    conversation_id,
                    user_id=user_id,
                    include_messages=True,
                    message_window=window,
                    before_sequence=before_sequence,
                )
            except StorageError as exc:
                if not _is_response_too_large(exc) or window == 1:
                    raise
                window //= 2
                continue
            if document is None:
                return
            snapshot = self._snapshot(document)
            start = _message_page_start(
                document, len(snapshot.messages), before_sequence)
            yield snapshot, start, document["message_page"]["total_count"]
            if start == 0:
                return
            before_sequence = start

    def get_complete(
        self,
        conversation_id: str,
        *,
        user_id: int,
    ) -> ConversationSnapshot | None:
        """Read one whole transcript as one conversation revision.

        One storage response carries the transcript when it fits. A transcript
        above every single response (``is_resource_bound_refusal``) is read
        back through ``_message_windows`` instead and stitched only when every
        window reports the revision and message count of the first, whose end
        is the transcript's end. Windows are separate reads, and a write
        between them could otherwise combine two versions of the
        conversation; that fails as a ``database_conflict`` the caller retries
        as a whole. Any other failure keeps its original classification.
        """
        try:
            return self.get(conversation_id, user_id=user_id)
        except StorageError as exc:
            if not _is_response_too_large(exc):
                raise
        metadata: dict[str, Any] | None = None
        revision = total = None
        windows: list[list[dict[str, Any]]] = []
        for window, start, window_total in self._message_windows(
                conversation_id, user_id=user_id):
            if metadata is None:
                metadata, revision, total = (
                    window.metadata, window.metadata.get("rev"), window_total)
                if isinstance(revision, bool) or not isinstance(revision, int):
                    raise RuntimeError("conversation revision is malformed")
                changed = start + len(window.messages) != total
            else:
                changed = (window.metadata.get("rev") != revision
                           or window_total != total)
            if changed:
                raise StorageError(
                    "database_conflict",
                    "conversation changed during a windowed read",
                    operation_id="conversation.get",
                )
            windows.append(window.messages)
            if start == 0:
                break
        else:
            return None
        messages = [message for page in reversed(windows) for message in page]
        logger.info(
            "[Conversations] %s exceeds one storage response; read all %d "
            "messages at revision %d in %d windows",
            conversation_id, len(messages), revision, len(windows) + 1,
        )
        return ConversationSnapshot(metadata=metadata, messages=messages)

    def _read_messages_since(
        self,
        conversation_id: str,
        *,
        user_id: int,
        since_ms: int,
        settings_keys: list[str] | tuple[str, ...] | None,
    ) -> ConversationSnapshot | None:
        """Read one oversized transcript back to a time bound.

        Windows come newest-first from ``_message_windows``; reading stops at
        the newest message timestamped before ``since_ms``.
        """
        metadata: dict[str, Any] | None = None
        end = 0
        suffix: list[dict[str, Any]] = []
        windows = 0
        for window, start, _total in self._message_windows(
                conversation_id, user_id=user_id):
            window_messages = window.messages
            windows += 1
            if metadata is None:
                metadata = window.metadata
                end = start + len(window_messages)
            boundary = next(
                (index for index in range(len(window_messages) - 1, -1, -1)
                 if _timestamped_before(window_messages[index], since_ms)),
                None,
            )
            # Cut at the boundary inside the window too, so the suffix
            # never depends on the window size that happened to fit.
            suffix[:0] = (
                window_messages
                if boundary is None
                else window_messages[boundary + 1:]
            )
            if boundary is not None or start == 0:
                break
        else:
            return None
        messages = suffix
        if end:
            logger.info(
                "[Conversations] %s exceeds one storage response; read the last "
                "%d of %s messages back to %d in %d windows",
                conversation_id, len(suffix), metadata.get("msg_count"),
                since_ms, windows + 1,
            )
        if settings_keys is not None:
            settings = metadata.get("settings")
            if not isinstance(settings, Mapping):
                raise RuntimeError("conversation settings projection is malformed")
            keys = [key.strip() for key in settings_keys]
            metadata["settings"] = {
                key: settings[key] for key in keys if key in settings
            }
        return ConversationSnapshot(
            metadata=metadata, messages=messages,
            message_start=end - len(messages),
        )

    def search_ids(
        self,
        query: str,
        *,
        user_id: int,
        limit: int = 200,
    ) -> list[str]:
        """Return owner-scoped matching ids without transcript payloads."""
        payload = _rb.invoke("conversations_ext", "validate_search_ids_args", query=query, user_id=user_id, limit=limit)
        if payload is None:
            return []
        hits = self._client().query("conversation.search", payload) or []
        return _rb.invoke("conversations_ext", "validate_search_ids_result", hits=hits)


def get_conversation(
    conversation_id: str,
    *,
    user_id: int,
    include_messages: bool = True,
    message_window: int | None = None,
    before_sequence: int | None = None,
) -> ConversationSnapshot | None:
    return ConversationRepository().get(
        conversation_id,
        user_id=user_id,
        include_messages=include_messages,
        message_window=message_window,
        before_sequence=before_sequence,
    )


def list_conversations(
    *,
    user_id: int,
    ids: list[str] | tuple[str, ...] | None = None,
    project_path: str | None = None,
    title_contains: str | None = None,
    updated_at_gte: int | None = None,
    updated_at_gt: int | None = None,
    created_at_lt: int | None = None,
    order_by: str = "updated_at_desc",
    limit: int = 1000,
    include_messages: bool = True,
    settings_keys: list[str] | tuple[str, ...] | None = None,
) -> list[ConversationSnapshot]:
    return ConversationRepository().list(
        user_id=user_id,
        ids=ids,
        project_path=project_path,
        title_contains=title_contains,
        updated_at_gte=updated_at_gte,
        updated_at_gt=updated_at_gt,
        created_at_lt=created_at_lt,
        order_by=order_by,
        limit=limit,
        include_messages=include_messages,
        settings_keys=settings_keys,
    )


def scan_conversations_bounded(
    *,
    user_id: int,
    updated_at_gte: int | None = None,
    updated_at_gt: int | None = None,
    created_at_lt: int | None = None,
    order_by: str = "updated_at_desc",
    limit: int = 1000,
    settings_keys: list[str] | tuple[str, ...] | None = None,
    batch_size: int = _TRANSCRIPT_SCAN_BATCH_SIZE,
    oversized_messages_since_ms: int | None = None,
) -> tuple[int, Iterator[ConversationSnapshot]]:
    """Scan filtered transcripts without constructing one archive-sized RPC."""
    return ConversationRepository().scan_bounded(
        user_id=user_id,
        updated_at_gte=updated_at_gte,
        updated_at_gt=updated_at_gt,
        created_at_lt=created_at_lt,
        order_by=order_by,
        limit=limit,
        settings_keys=settings_keys,
        batch_size=batch_size,
        oversized_messages_since_ms=oversized_messages_since_ms,
    )


def count_conversation_activity_intervals(
    *,
    user_id: int,
    updated_at_gte: int,
    day_boundaries_ms: list[int] | tuple[int, ...],
    created_at_lt: int | None = None,
    limit: int = 10_000,
) -> tuple[int, list[int]]:
    """Count activity without projecting message content across the RPC."""
    return ConversationRepository().activity_counts(
        user_id=user_id,
        updated_at_gte=updated_at_gte,
        day_boundaries_ms=day_boundaries_ms,
        created_at_lt=created_at_lt,
        limit=limit,
    )


def scan_conversation_turn_usage(
    *,
    user_id: int,
    updated_at_gte: int,
    created_at_lt: int,
    timestamp_gte: int,
    timestamp_lt: int,
    limit: int = 1000,
    title_fallback_characters: int = 0,
) -> tuple[int, Iterator[ConversationTurnUsage]]:
    """Scan candidates' per-Turn usage rows without reading transcripts."""
    return ConversationRepository().scan_turn_usage(
        user_id=user_id,
        updated_at_gte=updated_at_gte,
        created_at_lt=created_at_lt,
        timestamp_gte=timestamp_gte,
        timestamp_lt=timestamp_lt,
        limit=limit,
        title_fallback_characters=title_fallback_characters,
    )


def search_conversation_page(query: str, *, user_id: int, limit: int = 200,
                             cursor: str | None = None) -> dict:
    """Owner-scoped v2 search page, including continuation and coverage."""
    if isinstance(limit, bool) or not isinstance(limit, int) or not 1 <= limit <= 200:
        raise ValueError('search page limit must be between 1 and 200')
    page = ConversationRepository()._client().query('conversation.search', {
        'query': query.strip(), 'user_id': _owner_id(user_id),
        'limit': limit, 'page': True, 'cursor': cursor,
    })
    _rb.invoke("conversations_ext", "validate_repo_search_page_result", page=page)
    return page


def get_anchored_conversation_window(
    conversation_id: str, *, user_id: int, turn_id: str, message_window: int,
) -> AnchoredMessageWindow | None:
    return ConversationRepository().get_anchored_window(
        conversation_id, user_id=user_id, turn_id=turn_id,
        message_window=message_window)


def search_conversation_ids(
    query: str,
    *,
    user_id: int,
    limit: int = 200,
) -> list[str]:
    return ConversationRepository().search_ids(
        query,
        user_id=user_id,
        limit=limit,
    )


__all__ = [
    "AnchoredMessageWindow",
    "ConversationCatalogPage",
    "ConversationRepository",
    "ConversationSnapshot",
    "ConversationTurnUsage",
    "get_conversation",
    "list_conversations",
    "scan_conversations_bounded",
    "scan_conversation_turn_usage",
    "count_conversation_activity_intervals",
    "get_anchored_conversation_window",
    "search_conversation_ids",

    "search_conversation_page",
]
