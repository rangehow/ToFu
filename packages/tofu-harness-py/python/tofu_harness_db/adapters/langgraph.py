"""Drop-in LangGraph `BaseCheckpointSaver` adapter backed by `tofu-harness-db`.

Responsibility:
    Implements the complete synchronous and asynchronous LangGraph checkpointer
    contract (`put`, `put_writes`, `get_tuple`, `list`, `aput`, `aput_writes`,
    `aget_tuple`, `alist`, `get_next_version`) WITHOUT requiring `langgraph` to
    be installed — while automatically subclassing `BaseCheckpointSaver` and
    returning real `CheckpointTuple` instances whenever `langgraph` IS installed.

Superpowers Beyond PostgresSaver / SqliteSaver:
    - `fork_thread(thread_id, from_checkpoint_id, new_thread_branch)`:
      O(1) Copy-on-Write historical time-travel branch from ANY checkpoint!
    - `search_thread_memory(thread_id, query, embedding=None, branch="main")`:
      Branch-isolated transactional Okapi BM25 + HNSW vector RRF hybrid search!
    - `diff_branches(...)` and `merge_branch(...)`:
      Structural COW diff + 3-way semantic merge across agent exploration branches!

Storage Mapping & Invariants:
    - Each LangGraph `thread_id` maps 1:1 to a `HarnessDB` session within the
      caller's explicit multi-tenant `Scope`.
    - Optional `config["configurable"]["branch"]` selects the COW branch
      (default `"main"`).
    - Pending writes are persisted transactionally in the branch's COW KV under
      `lg/w/{ns_len}:{checkpoint_ns}/{cp_len}:{checkpoint_id}/{task_id}/{idx}`,
      so `fork_thread` snapshots checkpoints, pending writes, AND hybrid memory
      together in O(1).
"""

from __future__ import annotations

import asyncio
import base64
import os
import random
from collections.abc import AsyncIterator, Iterator, Mapping, Sequence
from typing import Any, NamedTuple

from ..client import HarnessDB
from ..exceptions import BranchConflictError, NotFoundError
from ..types import (
    DEFAULT_BRANCH,
    BranchDiffReportDict,
    BranchInfoDict,
    BranchMergeReportDict,
    ConflictPolicy,
    Durability,
    HybridHitDict,
    MemoryRecordDict,
    Scope,
)

try:  # pragma: no cover - optional runtime integration with installed langgraph
    from langgraph.checkpoint.base import (
        BaseCheckpointSaver as _BaseCheckpointSaver,
        CheckpointTuple as _LangGraphCheckpointTuple,
    )

    CheckpointTuple = _LangGraphCheckpointTuple
    _HAS_LANGGRAPH = True
except ImportError:
    _HAS_LANGGRAPH = False

    class CheckpointTuple(NamedTuple):  # type: ignore[no-redef]
        """Drop-in compatible LangGraph `CheckpointTuple`."""

        config: dict[str, Any]
        checkpoint: dict[str, Any]
        metadata: dict[str, Any]
        parent_config: dict[str, Any] | None = None
        pending_writes: list[tuple[str, str, Any]] | None = None

    class _BaseCheckpointSaver:  # type: ignore[no-redef]
        """Lightweight base class when `langgraph` is not installed."""

        def __init__(self, *, serde: Any = None) -> None:
            self.serde = serde


# Standard LangGraph special-write index mapping (preserved identically for
# drop-in compatibility with LangGraph's Pregel runtime).
_WRITES_IDX_MAP: dict[str, int] = {
    "__error__": -1,
    "__scheduled__": -2,
    "__interrupt__": -3,
    "__resume__": -4,
    "__null_resume__": -5,
}

_WRITE_PREFIX = "lg/w/"


def _encode_value(value: Any, serde: Any = None) -> Any:
    if value is None or isinstance(value, (bool, int, float, str)):
        return value
    if isinstance(value, bytes):
        return {
            "__tofu_encoded__": "bytes",
            "data": base64.b64encode(value).decode("ascii"),
        }
    if isinstance(value, bytearray):
        return {
            "__tofu_encoded__": "bytes",
            "data": base64.b64encode(bytes(value)).decode("ascii"),
        }
    if isinstance(value, tuple):
        return {
            "__tofu_encoded__": "tuple",
            "items": [_encode_value(item, serde) for item in value],
        }
    if isinstance(value, set):
        return {
            "__tofu_encoded__": "set",
            "items": [_encode_value(item, serde) for item in value],
        }
    if isinstance(value, list):
        return [_encode_value(item, serde) for item in value]
    if isinstance(value, dict):
        if all(isinstance(k, str) for k in value) and "__tofu_encoded__" not in value:
            return {k: _encode_value(v, serde) for k, v in value.items()}
    if serde is not None and hasattr(serde, "dumps_typed"):
        type_tag, raw = serde.dumps_typed(value)
        return {
            "__tofu_encoded__": "serde",
            "type": type_tag,
            "data": base64.b64encode(raw).decode("ascii"),
        }
    raise TypeError(
        f"Object of type {type(value).__name__} is not JSON-serializable and no serde was provided"
    )


def _decode_value(value: Any, serde: Any = None) -> Any:
    if isinstance(value, list):
        return [_decode_value(item, serde) for item in value]
    if isinstance(value, dict):
        tag = value.get("__tofu_encoded__")
        if tag == "bytes":
            return base64.b64decode(value["data"])
        if tag == "tuple":
            return tuple(_decode_value(item, serde) for item in value["items"])
        if tag == "set":
            return {_decode_value(item, serde) for item in value["items"]}
        if tag == "serde":
            if serde is None or not hasattr(serde, "loads_typed"):
                raise RuntimeError(
                    "Checkpoint contains custom serde payload but no compatible serde was configured"
                )
            raw = base64.b64decode(value["data"])
            return serde.loads_typed((value["type"], raw))
        return {k: _decode_value(v, serde) for k, v in value.items()}
    return value


def _write_cp_prefix(checkpoint_ns: str, checkpoint_id: str) -> str:
    return f"{_WRITE_PREFIX}{len(checkpoint_ns)}:{checkpoint_ns}/{len(checkpoint_id)}:{checkpoint_id}/"


def _write_key(checkpoint_ns: str, checkpoint_id: str, task_id: str, idx: int) -> str:
    return f"{_write_cp_prefix(checkpoint_ns, checkpoint_id)}{len(task_id)}:{task_id}/{idx}"


def _extract_config_parts(
    config: Mapping[str, Any],
) -> tuple[str, str, str | None, str, bool]:
    configurable = config.get("configurable")
    if not isinstance(configurable, Mapping) or "thread_id" not in configurable:
        raise ValueError("config['configurable']['thread_id'] is required")
    thread_id = str(configurable["thread_id"])
    checkpoint_ns = str(configurable.get("checkpoint_ns", ""))
    raw_cp_id = configurable.get("checkpoint_id")
    checkpoint_id = str(raw_cp_id) if raw_cp_id is not None else None
    has_explicit_branch = "branch" in configurable
    branch = str(configurable.get("branch", DEFAULT_BRANCH))
    return (thread_id, checkpoint_ns, checkpoint_id, branch, has_explicit_branch)


def _make_config(
    thread_id: str,
    checkpoint_ns: str,
    checkpoint_id: str,
    branch: str,
    include_branch: bool,
) -> dict[str, Any]:
    cfg: dict[str, Any] = {
        "thread_id": thread_id,
        "checkpoint_ns": checkpoint_ns,
        "checkpoint_id": checkpoint_id,
    }
    if include_branch or branch != DEFAULT_BRANCH:
        cfg["branch"] = branch
    return {"configurable": cfg}


class TofuHarnessSaver(_BaseCheckpointSaver):
    """Drop-in LangGraph checkpointer with O(1) COW time-travel & hybrid memory."""

    def __init__(
        self,
        db_or_path: HarnessDB | str | os.PathLike[str],
        *,
        scope: Scope | None = None,
        durability: Durability = "strict",
        encryption_key_hex: str | None = None,
        serde: Any = None,
    ) -> None:
        if _HAS_LANGGRAPH:  # pragma: no cover
            super().__init__(serde=serde)
        else:
            super().__init__(serde=serde)

        if isinstance(db_or_path, HarnessDB):
            self._db = db_or_path.with_scope(scope) if scope is not None else db_or_path
            self._owns_db = False
        else:
            self._db = HarnessDB.open(
                db_or_path,
                scope=scope,
                durability=durability,
                encryption_key_hex=encryption_key_hex,
            )
            self._owns_db = True

    @property
    def db(self) -> HarnessDB:
        return self._db

    @property
    def scope(self) -> Scope:
        return self._db.scope

    def close(self) -> None:
        if self._owns_db:
            self._db.close()

    def __enter__(self) -> TofuHarnessSaver:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def _ensure_thread_session(self, thread_id: str) -> None:
        try:
            self._db.get_session(thread_id)
        except NotFoundError:
            try:
                self._db.create_session(
                    session_id=thread_id,
                    title=f"langgraph:{thread_id}",
                    metadata={"adapter": "langgraph"},
                )
            except BranchConflictError:
                # Another concurrent caller created the session first.
                pass

    def _load_pending_writes(
        self,
        thread_id: str,
        branch: str,
        checkpoint_ns: str,
        checkpoint_id: str,
        kv_cache: dict[str, Any] | None = None,
    ) -> list[tuple[str, str, Any]]:
        prefix = _write_cp_prefix(checkpoint_ns, checkpoint_id)
        all_kv = kv_cache if kv_cache is not None else self._db.list_kv(thread_id, branch)
        entries: list[tuple[str, str, int, str, Any]] = []
        for k, v in all_kv.items():
            if not k.startswith(prefix) or not isinstance(v, dict):
                continue
            task_path = str(v.get("task_path", ""))
            task_id = str(v["task_id"])
            idx = int(v["idx"])
            channel = str(v["channel"])
            decoded_val = _decode_value(v.get("value"), self.serde)
            entries.append((task_path, task_id, idx, channel, decoded_val))
        entries.sort(key=lambda row: (row[0], row[1], row[2]))
        return [(row[1], row[3], row[4]) for row in entries]

    def _record_to_tuple(
        self,
        record: Mapping[str, Any],
        *,
        include_branch: bool,
        kv_cache: dict[str, Any] | None = None,
    ) -> CheckpointTuple:
        thread_id = str(record["session_id"])
        branch = str(record["branch"])
        checkpoint_ns = str(record["namespace"])
        checkpoint_id = str(record["checkpoint_id"])

        raw_state = record.get("state")
        if isinstance(raw_state, dict) and "__lg_checkpoint__" in raw_state:
            checkpoint = _decode_value(raw_state["__lg_checkpoint__"], self.serde)
        else:
            checkpoint = _decode_value(raw_state, self.serde)

        raw_meta = record.get("metadata")
        metadata = _decode_value(raw_meta, self.serde) if raw_meta is not None else {}

        cfg = _make_config(thread_id, checkpoint_ns, checkpoint_id, branch, include_branch)
        parent_id = record.get("parent_checkpoint_id")
        parent_cfg = (
            _make_config(thread_id, checkpoint_ns, str(parent_id), branch, include_branch)
            if parent_id is not None
            else None
        )
        pending_writes = self._load_pending_writes(
            thread_id, branch, checkpoint_ns, checkpoint_id, kv_cache=kv_cache
        )
        return CheckpointTuple(
            config=cfg,
            checkpoint=checkpoint,
            metadata=metadata,
            parent_config=parent_cfg,
            pending_writes=pending_writes,
        )

    # -------------------------------------------------------------------------
    # Standard LangGraph Synchronous Checkpointer Interface
    # -------------------------------------------------------------------------

    def get_next_version(self, current: str | None, channel: Any) -> str:
        """Monotonic version generator matching LangGraph's `BaseCheckpointSaver`."""
        if current is None:
            current_v = 0
        elif isinstance(current, int):
            current_v = current
        else:
            current_v = int(str(current).split(".")[0])
        next_v = current_v + 1
        next_h = random.random()
        return f"{next_v:032}.{next_h:016}"

    def put(
        self,
        config: Mapping[str, Any],
        checkpoint: Mapping[str, Any],
        metadata: Mapping[str, Any],
        new_versions: Mapping[str, Any],
    ) -> dict[str, Any]:
        thread_id, checkpoint_ns, parent_cp_id, branch, has_branch = _extract_config_parts(
            config
        )
        self._ensure_thread_session(thread_id)

        cp_id = str(checkpoint["id"]) if "id" in checkpoint and checkpoint["id"] else None
        encoded_state = {
            "__lg_checkpoint__": _encode_value(dict(checkpoint), self.serde),
            "__lg_new_versions__": _encode_value(dict(new_versions), self.serde),
        }
        encoded_meta = _encode_value(dict(metadata), self.serde)

        rec = self._db.put_checkpoint(
            thread_id,
            branch=branch,
            checkpoint_id=cp_id,
            parent_checkpoint_id=parent_cp_id,
            namespace=checkpoint_ns,
            state=encoded_state,
            metadata=encoded_meta,
        )
        return _make_config(
            thread_id, checkpoint_ns, rec["checkpoint_id"], branch, has_branch
        )

    def put_writes(
        self,
        config: Mapping[str, Any],
        writes: Sequence[tuple[str, Any]],
        task_id: str,
        task_path: str = "",
    ) -> None:
        thread_id, checkpoint_ns, checkpoint_id, branch, _ = _extract_config_parts(config)
        if checkpoint_id is None:
            raise ValueError("config['configurable']['checkpoint_id'] is required for put_writes")
        self._ensure_thread_session(thread_id)

        existing_kv = self._db.list_kv(thread_id, branch)
        kv_puts: dict[str, Any] = {}
        for seq_idx, (channel, value) in enumerate(writes):
            idx = _WRITES_IDX_MAP.get(channel, seq_idx)
            key = _write_key(checkpoint_ns, checkpoint_id, task_id, idx)
            # Match LangGraph SQLite/Postgres INSERT OR IGNORE semantics for non-special writes.
            if idx >= 0 and key in existing_kv:
                continue
            kv_puts[key] = {
                "task_id": task_id,
                "task_path": task_path,
                "idx": idx,
                "channel": channel,
                "value": _encode_value(value, self.serde),
            }
        if kv_puts:
            self._db.commit_frame(thread_id, branch=branch, kv_puts=kv_puts)

    def get_tuple(self, config: Mapping[str, Any]) -> CheckpointTuple | None:
        thread_id, checkpoint_ns, checkpoint_id, branch, has_branch = _extract_config_parts(
            config
        )
        try:
            if checkpoint_id is not None:
                rec = self._db.get_checkpoint(thread_id, branch, checkpoint_id)
                if rec is None or rec["namespace"] != checkpoint_ns:
                    return None
                return self._record_to_tuple(rec, include_branch=has_branch)

            # Fast O(log N) path: check latest checkpoint first.
            latest = self._db.get_checkpoint(thread_id, branch, None)
            if latest is None:
                return None
            if latest["namespace"] == checkpoint_ns:
                return self._record_to_tuple(latest, include_branch=has_branch)

            # Multi-namespace subgraph fallback: newest matching checkpoint_ns.
            all_cps = self._db.list_checkpoints(thread_id, branch)
            for rec in reversed(all_cps):
                if rec["namespace"] == checkpoint_ns:
                    return self._record_to_tuple(rec, include_branch=has_branch)
            return None
        except NotFoundError:
            return None

    def list(
        self,
        config: Mapping[str, Any] | None,
        *,
        filter: Mapping[str, Any] | None = None,
        before: Mapping[str, Any] | None = None,
        limit: int | None = None,
    ) -> Iterator[CheckpointTuple]:
        if limit is not None and limit <= 0:
            return

        before_cp_id: str | None = None
        if before is not None:
            b_cfg = before.get("configurable", {})
            if isinstance(b_cfg, Mapping) and b_cfg.get("checkpoint_id") is not None:
                before_cp_id = str(b_cfg["checkpoint_id"])

        targets: list[tuple[str, str, str | None, str | None, bool]] = []
        if config is None:
            for sess in self._db.list_sessions():
                targets.append((sess["session_id"], sess["default_branch"], None, None, False))
        else:
            configurable = config.get("configurable", {})
            if not isinstance(configurable, Mapping) or "thread_id" not in configurable:
                for sess in self._db.list_sessions():
                    targets.append(
                        (sess["session_id"], sess["default_branch"], None, None, False)
                    )
            else:
                tid = str(configurable["thread_id"])
                has_branch = "branch" in configurable
                branch = str(configurable.get("branch", DEFAULT_BRANCH))
                ns_filter = (
                    str(configurable["checkpoint_ns"])
                    if "checkpoint_ns" in configurable
                    and configurable["checkpoint_ns"] is not None
                    else None
                )
                cp_filter = (
                    str(configurable["checkpoint_id"])
                    if configurable.get("checkpoint_id") is not None
                    else None
                )
                targets.append((tid, branch, ns_filter, cp_filter, has_branch))

        emitted = 0
        for tid, branch, ns_filter, cp_filter, has_branch in targets:
            try:
                records = self._db.list_checkpoints(tid, branch)
                kv_cache = self._db.list_kv(tid, branch)
            except NotFoundError:
                continue

            # Newest-first chronological order (LangGraph contract).
            passed_before = before_cp_id is None
            for rec in reversed(records):
                cp_id = rec["checkpoint_id"]
                if not passed_before:
                    if cp_id == before_cp_id:
                        passed_before = True
                    continue
                if ns_filter is not None and rec["namespace"] != ns_filter:
                    continue
                if cp_filter is not None and cp_id != cp_filter:
                    continue

                tup = self._record_to_tuple(
                    rec, include_branch=has_branch, kv_cache=kv_cache
                )
                if filter:
                    meta = tup.metadata if isinstance(tup.metadata, Mapping) else {}
                    if not all(meta.get(k) == v for k, v in filter.items()):
                        continue

                yield tup
                emitted += 1
                if limit is not None and emitted >= limit:
                    return

    # -------------------------------------------------------------------------
    # Standard LangGraph Asynchronous Checkpointer Interface
    # -------------------------------------------------------------------------

    async def aput(
        self,
        config: Mapping[str, Any],
        checkpoint: Mapping[str, Any],
        metadata: Mapping[str, Any],
        new_versions: Mapping[str, Any],
    ) -> dict[str, Any]:
        return await asyncio.to_thread(self.put, config, checkpoint, metadata, new_versions)

    async def aput_writes(
        self,
        config: Mapping[str, Any],
        writes: Sequence[tuple[str, Any]],
        task_id: str,
        task_path: str = "",
    ) -> None:
        await asyncio.to_thread(self.put_writes, config, writes, task_id, task_path)

    async def aget_tuple(self, config: Mapping[str, Any]) -> CheckpointTuple | None:
        return await asyncio.to_thread(self.get_tuple, config)

    async def alist(
        self,
        config: Mapping[str, Any] | None,
        *,
        filter: Mapping[str, Any] | None = None,
        before: Mapping[str, Any] | None = None,
        limit: int | None = None,
    ) -> AsyncIterator[CheckpointTuple]:
        items = await asyncio.to_thread(
            lambda: list(self.list(config, filter=filter, before=before, limit=limit))
        )
        for item in items:
            yield item

    # -------------------------------------------------------------------------
    # Superpowers: O(1) COW Time-Travel, Branch-Isolated Hybrid Search & Merge
    # -------------------------------------------------------------------------

    def fork_thread(
        self,
        thread_id: str,
        from_checkpoint_id: str,
        new_thread_branch: str,
    ) -> BranchInfoDict:
        """Creates an O(1) COW writable time-travel branch from ANY historical checkpoint."""
        return self._db.time_travel_fork(thread_id, from_checkpoint_id, new_thread_branch)

    async def afork_thread(
        self,
        thread_id: str,
        from_checkpoint_id: str,
        new_thread_branch: str,
    ) -> BranchInfoDict:
        return await asyncio.to_thread(
            self.fork_thread, thread_id, from_checkpoint_id, new_thread_branch
        )

    def add_thread_memory(
        self,
        thread_id: str,
        memory_id: str,
        text: str,
        *,
        embedding: Sequence[float] | None = None,
        namespace: str = "",
        metadata: Any = None,
        branch: str = DEFAULT_BRANCH,
    ) -> MemoryRecordDict:
        """Indexes a memory document into `branch`'s isolated BM25 + HNSW hybrid index."""
        self._ensure_thread_session(thread_id)
        return self._db.upsert_memory(
            thread_id,
            branch,
            memory_id,
            text,
            namespace=namespace,
            embedding=embedding,
            metadata=metadata,
        )

    async def aadd_thread_memory(
        self,
        thread_id: str,
        memory_id: str,
        text: str,
        *,
        embedding: Sequence[float] | None = None,
        namespace: str = "",
        metadata: Any = None,
        branch: str = DEFAULT_BRANCH,
    ) -> MemoryRecordDict:
        return await asyncio.to_thread(
            self.add_thread_memory,
            thread_id,
            memory_id,
            text,
            embedding=embedding,
            namespace=namespace,
            metadata=metadata,
            branch=branch,
        )

    def search_thread_memory(
        self,
        thread_id: str,
        query: str | None = None,
        embedding: Sequence[float] | None = None,
        branch: str = DEFAULT_BRANCH,
        *,
        namespace: str | None = None,
        metadata_eq: Mapping[str, Any] | None = None,
        limit: int = 10,
        rrf_k: float = 60.0,
        temporal_boost: Mapping[str, Any] | None = None,
    ) -> list[HybridHitDict]:
        """Branch-isolated BM25 + HNSW Vector RRF hybrid retrieval for a LangGraph thread."""
        return self._db.search_memory(
            thread_id,
            branch,
            text=query,
            embedding=embedding,
            namespace=namespace,
            metadata_eq=metadata_eq,
            limit=limit,
            rrf_k=rrf_k,
            temporal_boost=temporal_boost,
        )

    async def asearch_thread_memory(
        self,
        thread_id: str,
        query: str | None = None,
        embedding: Sequence[float] | None = None,
        branch: str = DEFAULT_BRANCH,
        *,
        namespace: str | None = None,
        metadata_eq: Mapping[str, Any] | None = None,
        limit: int = 10,
        rrf_k: float = 60.0,
        temporal_boost: Mapping[str, Any] | None = None,
    ) -> list[HybridHitDict]:
        return await asyncio.to_thread(
            self.search_thread_memory,
            thread_id,
            query=query,
            embedding=embedding,
            branch=branch,
            namespace=namespace,
            metadata_eq=metadata_eq,
            limit=limit,
            rrf_k=rrf_k,
            temporal_boost=temporal_boost,
        )

    def diff_branches(
        self,
        thread_id: str,
        base_branch: str,
        target_branch: str,
    ) -> BranchDiffReportDict:
        """Computes structural COW diff between two exploration branches of a thread."""
        return self._db.diff_branches(thread_id, base_branch, target_branch)

    async def adiff_branches(
        self,
        thread_id: str,
        base_branch: str,
        target_branch: str,
    ) -> BranchDiffReportDict:
        return await asyncio.to_thread(
            self.diff_branches, thread_id, base_branch, target_branch
        )

    def merge_branch(
        self,
        thread_id: str,
        src: str,
        dst: str,
        policy: ConflictPolicy = "abort",
    ) -> BranchMergeReportDict:
        """Performs 3-way structural + semantic merge across thread branches."""
        return self._db.merge_branch(thread_id, src, dst, policy=policy)

    async def amerge_branch(
        self,
        thread_id: str,
        src: str,
        dst: str,
        policy: ConflictPolicy = "abort",
    ) -> BranchMergeReportDict:
        return await asyncio.to_thread(
            self.merge_branch, thread_id, src, dst, policy=policy
        )


__all__ = ["CheckpointTuple", "TofuHarnessSaver"]
