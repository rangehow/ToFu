"""Ergonomic synchronous (`HarnessDB`) and asynchronous (`AsyncHarnessDB`) Python clients.

Responsibility:
    Wraps the pure-Rust PyO3 `NativeHarnessDb` extension in Pythonic sync and
    async APIs with explicit multi-tenant `Scope(tenant_id, owner_id)` support,
    deterministic context-manager lifecycle, automatic canonical BLAKE3 tool
    argument hashing, and raw-bytes deduplicated artifacts.

Concurrency Model:
    Every blocking Rust method releases the Python GIL via `py.detach(...)`.
    `AsyncHarnessDB` delegates via `asyncio.to_thread(...)`, giving Python async
    agent loops true parallel non-blocking native execution with zero subprocess
    or HTTP overhead.
"""

from __future__ import annotations

import asyncio
import json
import os
from collections.abc import Mapping, Sequence
from typing import Any

from ._loader import native
from .types import (
    DEFAULT_BRANCH,
    ArtifactRefDict,
    BackupReportDict,
    BranchDiffReportDict,
    BranchInfoDict,
    BranchMergeReportDict,
    CertifiedContextDeltaDict,
    CheckpointRecordDict,
    CheckpointReportDict,
    CloudPullReportDict,
    CloudPushReportDict,
    ConflictPolicy,
    ContextCursorDict,
    Durability,
    FrameCommitReceiptDict,
    FrontierRecoveryReportDict,
    GcReportDict,
    HybridHitDict,
    MaintenanceStatsDict,
    MemoryRecordDict,
    PackReportDict,
    RestoreReportDict,
    SalvageReportDict,
    Scope,
    SessionDict,
    SqlQueryResultDict,
    StepNodeDict,
    VectorQuantization,
    VerifyReportDict,
)


def _dumps(value: Any) -> str:
    return json.dumps(value, separators=(",", ":"), ensure_ascii=False)


def hash_json(value: Any) -> str:
    """Computes canonical `BLAKE3(canonical_json(value))` hex digest in Rust."""
    return str(native.hash_json(_dumps(value)))


def _normalize_tool_call(tc: Mapping[str, Any]) -> dict[str, Any]:
    out = dict(tc)
    arguments = out.get("arguments", None)
    if "arguments" not in out:
        out["arguments"] = None
    if not out.get("args_hash"):
        out["args_hash"] = hash_json(arguments)
    return out


def _normalize_step_input(step: Mapping[str, Any]) -> dict[str, Any]:
    out = dict(step)
    if "tool_calls" in out and out["tool_calls"] is not None:
        out["tool_calls"] = [_normalize_tool_call(tc) for tc in out["tool_calls"]]
    return out


def _normalize_tool_effect(eff: Mapping[str, Any]) -> dict[str, Any]:
    out = dict(eff)
    arguments = out.pop("arguments", None)
    if not out.get("args_hash"):
        out["args_hash"] = hash_json(arguments)
    return out


def _normalize_frame(frame: Mapping[str, Any]) -> dict[str, Any]:
    out = dict(frame)
    if "steps" in out and out["steps"] is not None:
        out["steps"] = [_normalize_step_input(s) for s in out["steps"]]
    if "tool_effects" in out and out["tool_effects"] is not None:
        out["tool_effects"] = [_normalize_tool_effect(e) for e in out["tool_effects"]]
    return out


class HarnessDB:
    """Embedded pure-Rust Agent Harness Database client (zero subprocess overhead).

    Always requires an explicit multi-tenant `Scope(tenant_id, owner_id)` —
    defaulting cleanly to `Scope("default", "local")` for single-user runs while
    preserving full multi-tenant enterprise isolation via `with_scope(...)` or
    per-call `scope=...`.
    """

    def __init__(
        self,
        path: str | os.PathLike[str],
        *,
        scope: Scope | None = None,
        durability: Durability = "strict",
        encryption_key_hex: str | None = None,
        auto_maintenance: bool = False,
        quantization: VectorQuantization = "sq8",
        _native_db: Any = None,
        _owns_handle: bool = True,
    ) -> None:
        self._scope: Scope = scope if scope is not None else Scope("default", "local")
        self._owns_handle: bool = _owns_handle
        if _native_db is not None:
            self._native = _native_db
        else:
            self._native = native.NativeHarnessDb.open(
                os.fspath(path),
                durability=durability,
                encryption_key_hex=encryption_key_hex,
                auto_maintenance=auto_maintenance,
                quantization=quantization,
            )

    @classmethod
    def open(
        cls,
        path: str | os.PathLike[str],
        *,
        scope: Scope | None = None,
        durability: Durability = "strict",
        encryption_key_hex: str | None = None,
        auto_maintenance: bool = False,
        quantization: VectorQuantization = "sq8",
    ) -> HarnessDB:
        """Opens or initializes a `HarnessDB` store at `path`."""
        return cls(
            path,
            scope=scope,
            durability=durability,
            encryption_key_hex=encryption_key_hex,
            auto_maintenance=auto_maintenance,
            quantization=quantization,
        )

    def with_scope(self, scope: Scope) -> HarnessDB:
        """Returns a lightweight scoped view sharing this open native DB handle.

        Closing the returned view is a safe no-op on the parent handle.
        """
        return HarnessDB(
            self.data_dir,
            scope=scope,
            _native_db=self._native,
            _owns_handle=False,
        )

    @property
    def scope(self) -> Scope:
        return self._scope

    @property
    def native_db(self) -> Any:
        return self._native

    @property
    def is_closed(self) -> bool:
        return bool(self._native.is_closed)

    @property
    def store_uuid(self) -> str:
        return str(self._native.store_uuid())

    @property
    def current_sequence(self) -> int:
        return int(self._native.current_sequence())

    @property
    def data_dir(self) -> str:
        return str(self._native.data_dir())

    def close(self) -> None:
        """Deterministically closes the native handle (if owned) and releases store locks."""
        if self._owns_handle and not self._native.is_closed:
            self._native.close()

    def __enter__(self) -> HarnessDB:
        return self

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        self.close()

    def _resolve_scope(self, scope: Scope | None) -> tuple[str, str]:
        s = scope if scope is not None else self._scope
        return (s.tenant_str, s.owner_str)

    # -------------------------------------------------------------------------
    # Sessions
    # -------------------------------------------------------------------------

    def create_session(
        self,
        session_id: str | None = None,
        *,
        title: str = "",
        default_branch: str | None = None,
        metadata: Any = None,
        scope: Scope | None = None,
    ) -> SessionDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        req: dict[str, Any] = {"title": title, "metadata": metadata}
        if session_id is not None:
            req["session_id"] = session_id
        if default_branch is not None:
            req["default_branch"] = default_branch
        raw = self._native.create_session(tenant_id, owner_id, _dumps(req))
        return json.loads(raw)

    def get_session(self, session_id: str, *, scope: Scope | None = None) -> SessionDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.get_session(tenant_id, owner_id, session_id)
        return json.loads(raw)

    def list_sessions(self, *, scope: Scope | None = None) -> list[SessionDict]:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.list_sessions(tenant_id, owner_id)
        return json.loads(raw)

    def delete_session(self, session_id: str, *, scope: Scope | None = None) -> None:
        tenant_id, owner_id = self._resolve_scope(scope)
        self._native.delete_session(tenant_id, owner_id, session_id)

    # -------------------------------------------------------------------------
    # O(1) COW Writable Branches, Diff & 3-Way Semantic Merge
    # -------------------------------------------------------------------------

    def fork_branch(
        self,
        session_id: str,
        from_branch: str,
        new_branch: str,
        *,
        metadata: Any = None,
        scope: Scope | None = None,
    ) -> BranchInfoDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.fork_branch(
            tenant_id,
            owner_id,
            session_id,
            from_branch,
            new_branch,
            _dumps(metadata),
        )
        return json.loads(raw)

    def get_branch(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        scope: Scope | None = None,
    ) -> BranchInfoDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.get_branch(tenant_id, owner_id, session_id, branch)
        return json.loads(raw)

    def list_branches(
        self,
        session_id: str,
        *,
        scope: Scope | None = None,
    ) -> list[BranchInfoDict]:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.list_branches(tenant_id, owner_id, session_id)
        return json.loads(raw)

    def delete_branch(
        self,
        session_id: str,
        branch: str,
        expected_generation: int,
        *,
        scope: Scope | None = None,
    ) -> None:
        tenant_id, owner_id = self._resolve_scope(scope)
        self._native.delete_branch(
            tenant_id, owner_id, session_id, branch, expected_generation
        )

    def diff_branches(
        self,
        session_id: str,
        base_branch: str,
        target_branch: str,
        *,
        scope: Scope | None = None,
    ) -> BranchDiffReportDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.diff_branches(
            tenant_id, owner_id, session_id, base_branch, target_branch
        )
        return json.loads(raw)

    def merge_branch(
        self,
        session_id: str,
        src_branch: str,
        dst_branch: str,
        *,
        policy: ConflictPolicy = "abort",
        scope: Scope | None = None,
    ) -> BranchMergeReportDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.merge_branch(
            tenant_id, owner_id, session_id, src_branch, dst_branch, policy
        )
        return json.loads(raw)

    # -------------------------------------------------------------------------
    # Atomic Execution Frames, Steps, KV, Certified Context & Recovery
    # -------------------------------------------------------------------------

    def commit_frame(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        frame: Mapping[str, Any] | None = None,
        *,
        command_id: str | None = None,
        request_digest: str | None = None,
        expected_branch_generation: int | None = None,
        steps: Sequence[Mapping[str, Any]] | None = None,
        tool_effects: Sequence[Mapping[str, Any]] | None = None,
        memory_upserts: Sequence[Mapping[str, Any]] | None = None,
        memory_deletes: Sequence[str] | None = None,
        kv_puts: Mapping[str, Any] | None = None,
        kv_deletes: Sequence[str] | None = None,
        outbox_events: Sequence[Mapping[str, Any]] | None = None,
        scope: Scope | None = None,
    ) -> FrameCommitReceiptDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        payload: dict[str, Any] = dict(frame) if frame is not None else {}
        if command_id is not None:
            payload["command_id"] = command_id
        if request_digest is not None:
            payload["request_digest"] = request_digest
        if expected_branch_generation is not None:
            payload["expected_branch_generation"] = expected_branch_generation
        if steps is not None:
            payload["steps"] = list(steps)
        if tool_effects is not None:
            payload["tool_effects"] = list(tool_effects)
        if memory_upserts is not None:
            payload["memory_upserts"] = list(memory_upserts)
        if memory_deletes is not None:
            payload["memory_deletes"] = list(memory_deletes)
        if kv_puts is not None:
            payload["kv_puts"] = dict(kv_puts)
        if kv_deletes is not None:
            payload["kv_deletes"] = list(kv_deletes)
        if outbox_events is not None:
            payload["outbox_events"] = list(outbox_events)

        normalized = _normalize_frame(payload)
        raw = self._native.commit_frame(
            tenant_id, owner_id, session_id, branch, _dumps(normalized)
        )
        return json.loads(raw)

    def get_step(
        self,
        session_id: str,
        branch: str,
        step_id: str,
        *,
        scope: Scope | None = None,
    ) -> StepNodeDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.get_step(tenant_id, owner_id, session_id, branch, step_id)
        return json.loads(raw)

    def list_steps(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        from_ordinal: int = 0,
        limit: int | None = None,
        scope: Scope | None = None,
    ) -> list[StepNodeDict]:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.list_steps(
            tenant_id, owner_id, session_id, branch, from_ordinal, limit
        )
        return json.loads(raw)

    def get_kv(
        self,
        session_id: str,
        branch: str,
        key: str,
        *,
        scope: Scope | None = None,
    ) -> Any:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.get_kv(tenant_id, owner_id, session_id, branch, key)
        if raw is None:
            return None
        return json.loads(raw)

    def list_kv(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        scope: Scope | None = None,
    ) -> dict[str, Any]:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.list_kv(tenant_id, owner_id, session_id, branch)
        return json.loads(raw)

    def read_context_since(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        cursor: ContextCursorDict | Mapping[str, Any] | None = None,
        *,
        scope: Scope | None = None,
    ) -> CertifiedContextDeltaDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        cursor_json = _dumps(dict(cursor)) if cursor is not None else None
        raw = self._native.read_context_since(
            tenant_id, owner_id, session_id, branch, cursor_json
        )
        return json.loads(raw)

    def compact_history(
        self,
        session_id: str,
        branch: str,
        up_to_ordinal: int,
        summary_content: str,
        *,
        scope: Scope | None = None,
    ) -> StepNodeDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.compact_history(
            tenant_id, owner_id, session_id, branch, up_to_ordinal, summary_content
        )
        return json.loads(raw)

    def recover_frontier(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        scope: Scope | None = None,
    ) -> FrontierRecoveryReportDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.recover_frontier(tenant_id, owner_id, session_id, branch)
        return json.loads(raw)

    # -------------------------------------------------------------------------
    # Branch-Isolated Hybrid Memory (BM25 + HNSW Vector + RRF)
    # -------------------------------------------------------------------------

    def upsert_memory(
        self,
        session_id: str,
        branch: str,
        memory_id: str,
        text: str,
        *,
        namespace: str = "",
        embedding: Sequence[float] | None = None,
        metadata: Any = None,
        created_at_ms: int | None = None,
        scope: Scope | None = None,
    ) -> MemoryRecordDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        payload: dict[str, Any] = {
            "id": memory_id,
            "namespace": namespace,
            "text": text,
            "metadata": metadata,
        }
        if embedding is not None:
            payload["embedding"] = [float(x) for x in embedding]
        if created_at_ms is not None:
            payload["created_at_ms"] = created_at_ms
        raw = self._native.upsert_memory(
            tenant_id, owner_id, session_id, branch, _dumps(payload)
        )
        return json.loads(raw)

    def delete_memory(
        self,
        session_id: str,
        branch: str,
        memory_id: str,
        *,
        scope: Scope | None = None,
    ) -> bool:
        tenant_id, owner_id = self._resolve_scope(scope)
        return bool(
            self._native.delete_memory(tenant_id, owner_id, session_id, branch, memory_id)
        )

    def search_memory(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        text: str | None = None,
        embedding: Sequence[float] | None = None,
        namespace: str | None = None,
        metadata_eq: Mapping[str, Any] | None = None,
        limit: int = 10,
        rrf_k: float = 60.0,
        temporal_boost: Mapping[str, Any] | None = None,
        scope: Scope | None = None,
    ) -> list[HybridHitDict]:
        tenant_id, owner_id = self._resolve_scope(scope)
        query: dict[str, Any] = {
            "text": text,
            "embedding": [float(x) for x in embedding] if embedding is not None else None,
            "namespace": namespace,
            "metadata_eq": dict(metadata_eq) if metadata_eq is not None else {},
            "limit": limit,
            "rrf_k": float(rrf_k),
            "temporal_boost": dict(temporal_boost) if temporal_boost is not None else None,
        }
        raw = self._native.search_memory(
            tenant_id, owner_id, session_id, branch, _dumps(query)
        )
        return json.loads(raw)

    # -------------------------------------------------------------------------
    # Checkpoints & O(1) Time-Travel Fork
    # -------------------------------------------------------------------------

    def put_checkpoint(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        state: Any = None,
        metadata: Any = None,
        checkpoint_id: str | None = None,
        parent_checkpoint_id: str | None = None,
        namespace: str = "",
        scope: Scope | None = None,
    ) -> CheckpointRecordDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        payload: dict[str, Any] = {
            "namespace": namespace,
            "state": state,
            "metadata": metadata,
        }
        if checkpoint_id is not None:
            payload["checkpoint_id"] = checkpoint_id
        if parent_checkpoint_id is not None:
            payload["parent_checkpoint_id"] = parent_checkpoint_id
        raw = self._native.put_checkpoint(
            tenant_id, owner_id, session_id, branch, _dumps(payload)
        )
        return json.loads(raw)

    def get_checkpoint(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        checkpoint_id: str | None = None,
        *,
        scope: Scope | None = None,
    ) -> CheckpointRecordDict | None:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.get_checkpoint(
            tenant_id, owner_id, session_id, branch, checkpoint_id
        )
        if raw is None:
            return None
        return json.loads(raw)

    def list_checkpoints(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        limit: int | None = None,
        scope: Scope | None = None,
    ) -> list[CheckpointRecordDict]:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.list_checkpoints(
            tenant_id, owner_id, session_id, branch, limit
        )
        return json.loads(raw)

    def time_travel_fork(
        self,
        session_id: str,
        checkpoint_id: str,
        new_branch: str,
        *,
        scope: Scope | None = None,
    ) -> BranchInfoDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.time_travel_fork(
            tenant_id, owner_id, session_id, checkpoint_id, new_branch
        )
        return json.loads(raw)

    # -------------------------------------------------------------------------
    # Deduplicated Content-Addressed Artifacts (Zero-Base64 Raw `bytes`)
    # -------------------------------------------------------------------------

    def put_artifact(
        self,
        data: bytes | bytearray | memoryview,
        *,
        mime_type: str = "application/octet-stream",
        metadata: Any = None,
        scope: Scope | None = None,
    ) -> ArtifactRefDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.put_artifact(
            tenant_id, owner_id, bytes(data), mime_type, _dumps(metadata)
        )
        return json.loads(raw)

    def get_artifact(
        self,
        artifact_id: str,
        *,
        scope: Scope | None = None,
    ) -> bytes:
        tenant_id, owner_id = self._resolve_scope(scope)
        return bytes(self._native.get_artifact(tenant_id, owner_id, artifact_id))

    def get_artifact_ref(
        self,
        artifact_id: str,
        *,
        scope: Scope | None = None,
    ) -> ArtifactRefDict:
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.get_artifact_ref(tenant_id, owner_id, artifact_id)
        return json.loads(raw)

    # -------------------------------------------------------------------------
    # Declarative Read-Only Analytical SQL
    # -------------------------------------------------------------------------

    def query_sql(
        self,
        sql: str,
        params: Sequence[Any] | None = None,
        scope: Scope | None = None,
    ) -> SqlQueryResultDict:
        """Executes a strictly read-only, multi-tenant-isolated analytical SQL query."""
        tenant_id, owner_id = self._resolve_scope(scope)
        params_json = _dumps(list(params) if params is not None else [])
        raw = self._native.query_sql(tenant_id, owner_id, sql, params_json)
        return json.loads(raw)

    # -------------------------------------------------------------------------
    # Cloud Object-Storage Synchronization & Auto-Maintenance Telemetry
    # -------------------------------------------------------------------------

    def maintenance_stats(self) -> MaintenanceStatsDict:
        """Returns cumulative telemetry from the automatic background maintenance worker."""
        return json.loads(self._native.maintenance_stats())

    def push_cloud_local(self, store_dir: str | os.PathLike[str]) -> CloudPushReportDict:
        """Incrementally pushes reachable content-addressed blocks & manifest to `store_dir`."""
        raw = self._native.push_cloud_local(os.fspath(store_dir))
        return json.loads(raw)

    @classmethod
    def hydrate_from_cloud_local(
        cls,
        local_dir: str | os.PathLike[str],
        store_dir: str | os.PathLike[str],
        *,
        scope: Scope | None = None,
        session_id: str | None = None,
        branch: str | None = None,
        durability: Durability = "strict",
        encryption_key_hex: str | None = None,
        auto_maintenance: bool = False,
        quantization: VectorQuantization = "sq8",
    ) -> tuple[HarnessDB, CloudPullReportDict]:
        """Hydrates a fresh local `HarnessDB` at `local_dir` from local/NFS object store `store_dir`.

        Pass `session_id` (and optional `branch`, default `"main"`) for Single-Branch
        Cold-Start Pod Hydration that downloads ONLY that branch's reachable COW blocks.
        """
        effective_scope = scope if scope is not None else Scope("default", "local")
        native_db, report_raw = native.NativeHarnessDb.hydrate_from_cloud_local(
            os.fspath(local_dir),
            os.fspath(store_dir),
            durability=durability,
            encryption_key_hex=encryption_key_hex,
            auto_maintenance=auto_maintenance,
            quantization=quantization,
            tenant_id=effective_scope.tenant_str if session_id is not None else None,
            owner_id=effective_scope.owner_str if session_id is not None else None,
            session_id=session_id,
            branch=branch,
        )
        db = cls(
            local_dir,
            scope=effective_scope,
            _native_db=native_db,
            _owns_handle=True,
        )
        return (db, json.loads(report_raw))

    def pull_branch_from_cloud_local(
        self,
        store_dir: str | os.PathLike[str],
        session_id: str,
        remote_branch: str,
        local_branch: str,
        scope: Scope | None = None,
    ) -> CloudPullReportDict:
        """Pulls missing content-addressed blocks for `remote_branch` from `store_dir`
        and mounts/updates it locally as `local_branch`."""
        tenant_id, owner_id = self._resolve_scope(scope)
        raw = self._native.pull_branch_from_cloud_local(
            tenant_id,
            owner_id,
            os.fspath(store_dir),
            session_id,
            remote_branch,
            local_branch,
        )
        return json.loads(raw)

    # -------------------------------------------------------------------------
    # Storage Maintenance, Incremental Backup/Restore & Shadow-VFS Verify
    # -------------------------------------------------------------------------

    def sync(self) -> None:
        self._native.sync()

    def checkpoint_storage(self) -> CheckpointReportDict:
        return json.loads(self._native.checkpoint_storage())

    def pack_segments(self) -> PackReportDict:
        return json.loads(self._native.pack_segments())

    def collect_garbage(self) -> GcReportDict:
        return json.loads(self._native.collect_garbage())

    def backup_incremental(self, backup_dir: str | os.PathLike[str]) -> BackupReportDict:
        return json.loads(self._native.backup_incremental(os.fspath(backup_dir)))

    @staticmethod
    def restore_backup(
        backup_dir: str | os.PathLike[str],
        target_dir: str | os.PathLike[str],
        *,
        encryption_key_hex: str | None = None,
    ) -> RestoreReportDict:
        raw = native.NativeHarnessDb.restore_backup(
            os.fspath(backup_dir),
            os.fspath(target_dir),
            encryption_key_hex,
        )
        return json.loads(raw)

    @staticmethod
    def verify_offline(
        data_dir: str | os.PathLike[str],
        *,
        encryption_key_hex: str | None = None,
    ) -> VerifyReportDict:
        raw = native.NativeHarnessDb.verify_offline(
            os.fspath(data_dir),
            encryption_key_hex,
        )
        return json.loads(raw)

    @staticmethod
    def salvage_offline(
        data_dir: str | os.PathLike[str],
        output_dir: str | os.PathLike[str],
        *,
        encryption_key_hex: str | None = None,
    ) -> SalvageReportDict:
        raw = native.NativeHarnessDb.salvage_offline(
            os.fspath(data_dir),
            os.fspath(output_dir),
            encryption_key_hex,
        )
        return json.loads(raw)


class AsyncHarnessDB:
    """Asyncio wrapper over the GIL-releasing pure-Rust `NativeHarnessDb`.

    Delegates every blocking storage/index call through `asyncio.to_thread`,
    allowing concurrent `asyncio.gather(...)` tasks to execute in parallel in
    Rust without blocking the Python event loop.
    """

    def __init__(
        self,
        path: str | os.PathLike[str] | None = None,
        *,
        scope: Scope | None = None,
        durability: Durability = "strict",
        encryption_key_hex: str | None = None,
        auto_maintenance: bool = False,
        quantization: VectorQuantization = "sq8",
        _sync_db: HarnessDB | None = None,
    ) -> None:
        if _sync_db is not None:
            self._sync = _sync_db
        else:
            if path is None:
                raise ValueError("path must be provided when _sync_db is not supplied")
            self._sync = HarnessDB(
                path,
                scope=scope,
                durability=durability,
                encryption_key_hex=encryption_key_hex,
                auto_maintenance=auto_maintenance,
                quantization=quantization,
            )

    @classmethod
    async def open(
        cls,
        path: str | os.PathLike[str],
        *,
        scope: Scope | None = None,
        durability: Durability = "strict",
        encryption_key_hex: str | None = None,
        auto_maintenance: bool = False,
        quantization: VectorQuantization = "sq8",
    ) -> AsyncHarnessDB:
        sync_db = await asyncio.to_thread(
            HarnessDB.open,
            path,
            scope=scope,
            durability=durability,
            encryption_key_hex=encryption_key_hex,
            auto_maintenance=auto_maintenance,
            quantization=quantization,
        )
        return cls(_sync_db=sync_db)

    @classmethod
    def from_sync(cls, db: HarnessDB) -> AsyncHarnessDB:
        return cls(_sync_db=db)

    def with_scope(self, scope: Scope) -> AsyncHarnessDB:
        return AsyncHarnessDB(_sync_db=self._sync.with_scope(scope))

    @property
    def sync_db(self) -> HarnessDB:
        return self._sync

    @property
    def scope(self) -> Scope:
        return self._sync.scope

    @property
    def is_closed(self) -> bool:
        return self._sync.is_closed

    @property
    def store_uuid(self) -> str:
        return self._sync.store_uuid

    @property
    def current_sequence(self) -> int:
        return self._sync.current_sequence

    @property
    def data_dir(self) -> str:
        return self._sync.data_dir

    async def close(self) -> None:
        await asyncio.to_thread(self._sync.close)

    async def __aenter__(self) -> AsyncHarnessDB:
        return self

    async def __aexit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        await self.close()

    # Sessions
    async def create_session(
        self,
        session_id: str | None = None,
        *,
        title: str = "",
        default_branch: str | None = None,
        metadata: Any = None,
        scope: Scope | None = None,
    ) -> SessionDict:
        return await asyncio.to_thread(
            self._sync.create_session,
            session_id,
            title=title,
            default_branch=default_branch,
            metadata=metadata,
            scope=scope,
        )

    async def get_session(
        self, session_id: str, *, scope: Scope | None = None
    ) -> SessionDict:
        return await asyncio.to_thread(self._sync.get_session, session_id, scope=scope)

    async def list_sessions(self, *, scope: Scope | None = None) -> list[SessionDict]:
        return await asyncio.to_thread(self._sync.list_sessions, scope=scope)

    async def delete_session(
        self, session_id: str, *, scope: Scope | None = None
    ) -> None:
        await asyncio.to_thread(self._sync.delete_session, session_id, scope=scope)

    # Branches
    async def fork_branch(
        self,
        session_id: str,
        from_branch: str,
        new_branch: str,
        *,
        metadata: Any = None,
        scope: Scope | None = None,
    ) -> BranchInfoDict:
        return await asyncio.to_thread(
            self._sync.fork_branch,
            session_id,
            from_branch,
            new_branch,
            metadata=metadata,
            scope=scope,
        )

    async def get_branch(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        scope: Scope | None = None,
    ) -> BranchInfoDict:
        return await asyncio.to_thread(
            self._sync.get_branch, session_id, branch, scope=scope
        )

    async def list_branches(
        self, session_id: str, *, scope: Scope | None = None
    ) -> list[BranchInfoDict]:
        return await asyncio.to_thread(self._sync.list_branches, session_id, scope=scope)

    async def delete_branch(
        self,
        session_id: str,
        branch: str,
        expected_generation: int,
        *,
        scope: Scope | None = None,
    ) -> None:
        await asyncio.to_thread(
            self._sync.delete_branch,
            session_id,
            branch,
            expected_generation,
            scope=scope,
        )

    async def diff_branches(
        self,
        session_id: str,
        base_branch: str,
        target_branch: str,
        *,
        scope: Scope | None = None,
    ) -> BranchDiffReportDict:
        return await asyncio.to_thread(
            self._sync.diff_branches,
            session_id,
            base_branch,
            target_branch,
            scope=scope,
        )

    async def merge_branch(
        self,
        session_id: str,
        src_branch: str,
        dst_branch: str,
        *,
        policy: ConflictPolicy = "abort",
        scope: Scope | None = None,
    ) -> BranchMergeReportDict:
        return await asyncio.to_thread(
            self._sync.merge_branch,
            session_id,
            src_branch,
            dst_branch,
            policy=policy,
            scope=scope,
        )

    # Frames, Steps, KV, Certified Context, Compaction & Recovery
    async def commit_frame(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        frame: Mapping[str, Any] | None = None,
        *,
        command_id: str | None = None,
        request_digest: str | None = None,
        expected_branch_generation: int | None = None,
        steps: Sequence[Mapping[str, Any]] | None = None,
        tool_effects: Sequence[Mapping[str, Any]] | None = None,
        memory_upserts: Sequence[Mapping[str, Any]] | None = None,
        memory_deletes: Sequence[str] | None = None,
        kv_puts: Mapping[str, Any] | None = None,
        kv_deletes: Sequence[str] | None = None,
        outbox_events: Sequence[Mapping[str, Any]] | None = None,
        scope: Scope | None = None,
    ) -> FrameCommitReceiptDict:
        return await asyncio.to_thread(
            self._sync.commit_frame,
            session_id,
            branch,
            frame,
            command_id=command_id,
            request_digest=request_digest,
            expected_branch_generation=expected_branch_generation,
            steps=steps,
            tool_effects=tool_effects,
            memory_upserts=memory_upserts,
            memory_deletes=memory_deletes,
            kv_puts=kv_puts,
            kv_deletes=kv_deletes,
            outbox_events=outbox_events,
            scope=scope,
        )

    async def get_step(
        self,
        session_id: str,
        branch: str,
        step_id: str,
        *,
        scope: Scope | None = None,
    ) -> StepNodeDict:
        return await asyncio.to_thread(
            self._sync.get_step, session_id, branch, step_id, scope=scope
        )

    async def list_steps(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        from_ordinal: int = 0,
        limit: int | None = None,
        scope: Scope | None = None,
    ) -> list[StepNodeDict]:
        return await asyncio.to_thread(
            self._sync.list_steps,
            session_id,
            branch,
            from_ordinal=from_ordinal,
            limit=limit,
            scope=scope,
        )

    async def get_kv(
        self,
        session_id: str,
        branch: str,
        key: str,
        *,
        scope: Scope | None = None,
    ) -> Any:
        return await asyncio.to_thread(
            self._sync.get_kv, session_id, branch, key, scope=scope
        )

    async def list_kv(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        scope: Scope | None = None,
    ) -> dict[str, Any]:
        return await asyncio.to_thread(
            self._sync.list_kv, session_id, branch, scope=scope
        )

    async def read_context_since(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        cursor: ContextCursorDict | Mapping[str, Any] | None = None,
        *,
        scope: Scope | None = None,
    ) -> CertifiedContextDeltaDict:
        return await asyncio.to_thread(
            self._sync.read_context_since, session_id, branch, cursor, scope=scope
        )

    async def compact_history(
        self,
        session_id: str,
        branch: str,
        up_to_ordinal: int,
        summary_content: str,
        *,
        scope: Scope | None = None,
    ) -> StepNodeDict:
        return await asyncio.to_thread(
            self._sync.compact_history,
            session_id,
            branch,
            up_to_ordinal,
            summary_content,
            scope=scope,
        )

    async def recover_frontier(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        scope: Scope | None = None,
    ) -> FrontierRecoveryReportDict:
        return await asyncio.to_thread(
            self._sync.recover_frontier, session_id, branch, scope=scope
        )

    # Hybrid Memory
    async def upsert_memory(
        self,
        session_id: str,
        branch: str,
        memory_id: str,
        text: str,
        *,
        namespace: str = "",
        embedding: Sequence[float] | None = None,
        metadata: Any = None,
        created_at_ms: int | None = None,
        scope: Scope | None = None,
    ) -> MemoryRecordDict:
        return await asyncio.to_thread(
            self._sync.upsert_memory,
            session_id,
            branch,
            memory_id,
            text,
            namespace=namespace,
            embedding=embedding,
            metadata=metadata,
            created_at_ms=created_at_ms,
            scope=scope,
        )

    async def delete_memory(
        self,
        session_id: str,
        branch: str,
        memory_id: str,
        *,
        scope: Scope | None = None,
    ) -> bool:
        return await asyncio.to_thread(
            self._sync.delete_memory, session_id, branch, memory_id, scope=scope
        )

    async def search_memory(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        text: str | None = None,
        embedding: Sequence[float] | None = None,
        namespace: str | None = None,
        metadata_eq: Mapping[str, Any] | None = None,
        limit: int = 10,
        rrf_k: float = 60.0,
        temporal_boost: Mapping[str, Any] | None = None,
        scope: Scope | None = None,
    ) -> list[HybridHitDict]:
        return await asyncio.to_thread(
            self._sync.search_memory,
            session_id,
            branch,
            text=text,
            embedding=embedding,
            namespace=namespace,
            metadata_eq=metadata_eq,
            limit=limit,
            rrf_k=rrf_k,
            temporal_boost=temporal_boost,
            scope=scope,
        )

    # Checkpoints & Time-Travel
    async def put_checkpoint(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        state: Any = None,
        metadata: Any = None,
        checkpoint_id: str | None = None,
        parent_checkpoint_id: str | None = None,
        namespace: str = "",
        scope: Scope | None = None,
    ) -> CheckpointRecordDict:
        return await asyncio.to_thread(
            self._sync.put_checkpoint,
            session_id,
            branch,
            state=state,
            metadata=metadata,
            checkpoint_id=checkpoint_id,
            parent_checkpoint_id=parent_checkpoint_id,
            namespace=namespace,
            scope=scope,
        )

    async def get_checkpoint(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        checkpoint_id: str | None = None,
        *,
        scope: Scope | None = None,
    ) -> CheckpointRecordDict | None:
        return await asyncio.to_thread(
            self._sync.get_checkpoint, session_id, branch, checkpoint_id, scope=scope
        )

    async def list_checkpoints(
        self,
        session_id: str,
        branch: str = DEFAULT_BRANCH,
        *,
        limit: int | None = None,
        scope: Scope | None = None,
    ) -> list[CheckpointRecordDict]:
        return await asyncio.to_thread(
            self._sync.list_checkpoints, session_id, branch, limit=limit, scope=scope
        )

    async def time_travel_fork(
        self,
        session_id: str,
        checkpoint_id: str,
        new_branch: str,
        *,
        scope: Scope | None = None,
    ) -> BranchInfoDict:
        return await asyncio.to_thread(
            self._sync.time_travel_fork,
            session_id,
            checkpoint_id,
            new_branch,
            scope=scope,
        )

    # Artifacts
    async def put_artifact(
        self,
        data: bytes | bytearray | memoryview,
        *,
        mime_type: str = "application/octet-stream",
        metadata: Any = None,
        scope: Scope | None = None,
    ) -> ArtifactRefDict:
        return await asyncio.to_thread(
            self._sync.put_artifact,
            data,
            mime_type=mime_type,
            metadata=metadata,
            scope=scope,
        )

    async def get_artifact(
        self, artifact_id: str, *, scope: Scope | None = None
    ) -> bytes:
        return await asyncio.to_thread(self._sync.get_artifact, artifact_id, scope=scope)

    async def get_artifact_ref(
        self, artifact_id: str, *, scope: Scope | None = None
    ) -> ArtifactRefDict:
        return await asyncio.to_thread(
            self._sync.get_artifact_ref, artifact_id, scope=scope
        )

    # Analytical SQL
    async def query_sql(
        self,
        sql: str,
        params: Sequence[Any] | None = None,
        scope: Scope | None = None,
    ) -> SqlQueryResultDict:
        return await asyncio.to_thread(self._sync.query_sql, sql, params, scope)

    # Cloud Sync & Auto-Maintenance Telemetry
    async def maintenance_stats(self) -> MaintenanceStatsDict:
        return await asyncio.to_thread(self._sync.maintenance_stats)

    async def push_cloud_local(
        self, store_dir: str | os.PathLike[str]
    ) -> CloudPushReportDict:
        return await asyncio.to_thread(self._sync.push_cloud_local, store_dir)

    @classmethod
    async def hydrate_from_cloud_local(
        cls,
        local_dir: str | os.PathLike[str],
        store_dir: str | os.PathLike[str],
        *,
        scope: Scope | None = None,
        session_id: str | None = None,
        branch: str | None = None,
        durability: Durability = "strict",
        encryption_key_hex: str | None = None,
        auto_maintenance: bool = False,
        quantization: VectorQuantization = "sq8",
    ) -> tuple[AsyncHarnessDB, CloudPullReportDict]:
        sync_db, report = await asyncio.to_thread(
            HarnessDB.hydrate_from_cloud_local,
            local_dir,
            store_dir,
            scope=scope,
            session_id=session_id,
            branch=branch,
            durability=durability,
            encryption_key_hex=encryption_key_hex,
            auto_maintenance=auto_maintenance,
            quantization=quantization,
        )
        return (cls(_sync_db=sync_db), report)

    async def pull_branch_from_cloud_local(
        self,
        store_dir: str | os.PathLike[str],
        session_id: str,
        remote_branch: str,
        local_branch: str,
        scope: Scope | None = None,
    ) -> CloudPullReportDict:
        return await asyncio.to_thread(
            self._sync.pull_branch_from_cloud_local,
            store_dir,
            session_id,
            remote_branch,
            local_branch,
            scope,
        )

    # Operations
    async def sync(self) -> None:
        await asyncio.to_thread(self._sync.sync)

    async def checkpoint_storage(self) -> CheckpointReportDict:
        return await asyncio.to_thread(self._sync.checkpoint_storage)

    async def pack_segments(self) -> PackReportDict:
        return await asyncio.to_thread(self._sync.pack_segments)

    async def collect_garbage(self) -> GcReportDict:
        return await asyncio.to_thread(self._sync.collect_garbage)

    async def backup_incremental(
        self, backup_dir: str | os.PathLike[str]
    ) -> BackupReportDict:
        return await asyncio.to_thread(self._sync.backup_incremental, backup_dir)

    @staticmethod
    async def restore_backup(
        backup_dir: str | os.PathLike[str],
        target_dir: str | os.PathLike[str],
        *,
        encryption_key_hex: str | None = None,
    ) -> RestoreReportDict:
        return await asyncio.to_thread(
            HarnessDB.restore_backup,
            backup_dir,
            target_dir,
            encryption_key_hex=encryption_key_hex,
        )

    @staticmethod
    async def verify_offline(
        data_dir: str | os.PathLike[str],
        *,
        encryption_key_hex: str | None = None,
    ) -> VerifyReportDict:
        return await asyncio.to_thread(
            HarnessDB.verify_offline,
            data_dir,
            encryption_key_hex=encryption_key_hex,
        )

    @staticmethod
    async def salvage_offline(
        data_dir: str | os.PathLike[str],
        output_dir: str | os.PathLike[str],
        *,
        encryption_key_hex: str | None = None,
    ) -> SalvageReportDict:
        return await asyncio.to_thread(
            HarnessDB.salvage_offline,
            data_dir,
            output_dir,
            encryption_key_hex=encryption_key_hex,
        )


__all__ = ["AsyncHarnessDB", "HarnessDB", "hash_json"]
