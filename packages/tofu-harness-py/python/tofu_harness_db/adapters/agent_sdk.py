"""Drop-in Agent SDK durable session, memory, and idempotent tool-receipt adapter.

Responsibility:
    Provides `TofuAgentSession` for OpenAI Agents SDK, Pydantic AI, and custom
    Python agent loops:
      - Atomic turn recording (`record_turn`) with idempotent `command_id` fencing
      - Crash-safe exactly-once tool execution (`execute_tool_idempotent`) using
        durable `Intent` -> execute -> `Completed` receipt journaling
      - O(1) Copy-on-Write branch forking (`fork`) returning a new bound session
      - Branch-isolated hybrid BM25 + HNSW memory (`remember` / `recall`)
      - Zero-rework frontier crash recovery (`recover() -> FrontierRecoveryReport`)

Crash-Safety Invariants:
    - Before invoking `fn`, `execute_tool_idempotent` checks the durable frontier
      for an existing `Completed` receipt matching `call_id` (or `idempotency_key`).
      If found with matching canonical `BLAKE3(canonical_json(args))`, `fn` is
      SKIPPED and the durable output is returned immediately. If found with
      mismatched arguments, it fails closed with `IdempotencyConflictError`.
    - Before invoking `fn` for the first time, a durable `Intent` record is
      committed to the WAL. If the process crashes mid-tool, `recover()` surfaces
      the tool call under `unresolved_tool_calls` with `OutcomeUnknown` so the
      harness can reconcile explicitly rather than blindly double-executing.
"""

from __future__ import annotations

import asyncio
import inspect
from collections.abc import Awaitable, Callable, Mapping, Sequence
from typing import Any

from ..client import HarnessDB, hash_json
from ..exceptions import BranchConflictError, IdempotencyConflictError, NotFoundError
from ..types import (
    DEFAULT_BRANCH,
    BranchDiffReportDict,
    BranchMergeReportDict,
    CertifiedContextDeltaDict,
    CheckpointRecordDict,
    ConflictPolicy,
    ContextCursorDict,
    FrameCommitReceiptDict,
    FrontierRecoveryReport,
    HybridHitDict,
    MemoryRecordDict,
    Scope,
    StepNodeDict,
    StepRole,
    StepStatus,
)


def _invoke_tool_sync(fn: Callable[..., Any], args: Any) -> Any:
    """Invokes `fn()` if it takes zero positional args, otherwise `fn(args)`."""
    try:
        sig = inspect.signature(fn)
    except (TypeError, ValueError):
        return fn(args)
    positional = [
        p
        for p in sig.parameters.values()
        if p.kind
        in (
            inspect.Parameter.POSITIONAL_ONLY,
            inspect.Parameter.POSITIONAL_OR_KEYWORD,
        )
    ]
    has_varargs = any(
        p.kind == inspect.Parameter.VAR_POSITIONAL for p in sig.parameters.values()
    )
    if not positional and not has_varargs:
        return fn()
    return fn(args)


async def _invoke_tool_async(
    fn: Callable[..., Any] | Callable[..., Awaitable[Any]], args: Any
) -> Any:
    result = _invoke_tool_sync(fn, args)
    if inspect.isawaitable(result):
        return await result
    return result


class TofuAgentSession:
    """Durable session, hybrid memory, and idempotent tool-receipt store."""

    def __init__(
        self,
        db: HarnessDB,
        session_id: str | None = None,
        *,
        branch: str = DEFAULT_BRANCH,
        title: str = "",
        metadata: Any = None,
        scope: Scope | None = None,
        create_if_missing: bool = True,
    ) -> None:
        self._db: HarnessDB = db.with_scope(scope) if scope is not None else db
        self._branch: str = branch

        if session_id is None:
            created = self._db.create_session(
                title=title,
                default_branch=branch,
                metadata=metadata,
            )
            self._session_id: str = created["session_id"]
        else:
            self._session_id = session_id
            if create_if_missing:
                try:
                    self._db.get_session(session_id)
                except NotFoundError:
                    try:
                        self._db.create_session(
                            session_id=session_id,
                            title=title,
                            default_branch=branch,
                            metadata=metadata,
                        )
                    except BranchConflictError:
                        pass

    @property
    def db(self) -> HarnessDB:
        return self._db

    @property
    def session_id(self) -> str:
        return self._session_id

    @property
    def branch(self) -> str:
        return self._branch

    @property
    def scope(self) -> Scope:
        return self._db.scope

    # -------------------------------------------------------------------------
    # Turn Recording & Certified Context
    # -------------------------------------------------------------------------

    def record_turn(
        self,
        role: StepRole,
        content: str,
        *,
        tool_calls: Sequence[Mapping[str, Any]] | None = None,
        command_id: str | None = None,
        step_id: str | None = None,
        parent_step_id: str | None = None,
        structured_payload: Any = None,
        artifacts: Sequence[Mapping[str, Any]] | None = None,
        token_usage: Mapping[str, int] | None = None,
        status: StepStatus = "completed",
        kv_puts: Mapping[str, Any] | None = None,
        kv_deletes: Sequence[str] | None = None,
        memory_upserts: Sequence[Mapping[str, Any]] | None = None,
        memory_deletes: Sequence[str] | None = None,
        outbox_events: Sequence[Mapping[str, Any]] | None = None,
        expected_branch_generation: int | None = None,
    ) -> FrameCommitReceiptDict:
        """Atomically commits one agent turn (plus optional KV/memory/outbox updates)."""
        step: dict[str, Any] = {
            "role": role,
            "content": content,
            "status": status,
        }
        if step_id is not None:
            step["step_id"] = step_id
        if parent_step_id is not None:
            step["parent_step_id"] = parent_step_id
        if structured_payload is not None:
            step["structured_payload"] = structured_payload
        if tool_calls is not None:
            step["tool_calls"] = [dict(tc) for tc in tool_calls]
        if artifacts is not None:
            step["artifacts"] = [dict(a) for a in artifacts]
        if token_usage is not None:
            step["token_usage"] = dict(token_usage)

        return self._db.commit_frame(
            self._session_id,
            self._branch,
            command_id=command_id,
            expected_branch_generation=expected_branch_generation,
            steps=[step],
            kv_puts=kv_puts,
            kv_deletes=kv_deletes,
            memory_upserts=memory_upserts,
            memory_deletes=memory_deletes,
            outbox_events=outbox_events,
        )

    async def arecord_turn(
        self,
        role: StepRole,
        content: str,
        *,
        tool_calls: Sequence[Mapping[str, Any]] | None = None,
        command_id: str | None = None,
        step_id: str | None = None,
        parent_step_id: str | None = None,
        structured_payload: Any = None,
        artifacts: Sequence[Mapping[str, Any]] | None = None,
        token_usage: Mapping[str, int] | None = None,
        status: StepStatus = "completed",
        kv_puts: Mapping[str, Any] | None = None,
        kv_deletes: Sequence[str] | None = None,
        memory_upserts: Sequence[Mapping[str, Any]] | None = None,
        memory_deletes: Sequence[str] | None = None,
        outbox_events: Sequence[Mapping[str, Any]] | None = None,
        expected_branch_generation: int | None = None,
    ) -> FrameCommitReceiptDict:
        return await asyncio.to_thread(
            self.record_turn,
            role,
            content,
            tool_calls=tool_calls,
            command_id=command_id,
            step_id=step_id,
            parent_step_id=parent_step_id,
            structured_payload=structured_payload,
            artifacts=artifacts,
            token_usage=token_usage,
            status=status,
            kv_puts=kv_puts,
            kv_deletes=kv_deletes,
            memory_upserts=memory_upserts,
            memory_deletes=memory_deletes,
            outbox_events=outbox_events,
            expected_branch_generation=expected_branch_generation,
        )

    # -------------------------------------------------------------------------
    # Crash-Safe Idempotent Tool Execution
    # -------------------------------------------------------------------------

    def _lookup_completed_tool(
        self,
        call_id: str,
        args_hash: str,
        idempotency_key: str | None,
    ) -> tuple[bool, Any]:
        report = self.recover()
        cached = report.completed_tool_calls.get(call_id)
        if cached is not None:
            if cached["args_hash"] != args_hash:
                raise IdempotencyConflictError(
                    f"[idempotency_conflict] tool call '{call_id}' already completed with "
                    f"args_hash={cached['args_hash']}, got {args_hash}"
                )
            return (True, cached["output"])
        if idempotency_key is not None:
            for item in report.completed_tool_calls.values():
                if item.get("idempotency_key") == idempotency_key:
                    if item["args_hash"] != args_hash:
                        raise IdempotencyConflictError(
                            f"[idempotency_conflict] idempotency_key '{idempotency_key}' "
                            f"already completed with args_hash={item['args_hash']}, got {args_hash}"
                        )
                    return (True, item["output"])
        return (False, None)

    def _record_tool_intent(
        self,
        call_id: str,
        tool_name: str,
        args_hash: str,
        idempotency_key: str | None,
    ) -> None:
        self._db.commit_frame(
            self._session_id,
            self._branch,
            tool_effects=[
                {
                    "call_id": call_id,
                    "tool_name": tool_name,
                    "args_hash": args_hash,
                    "state": {"kind": "intent"},
                    "idempotency_key": idempotency_key,
                }
            ],
        )

    def record_tool_completion(
        self,
        call_id: str,
        tool_name: str,
        args: Any,
        output: Any,
        *,
        idempotency_key: str | None = None,
        output_artifact_id: str | None = None,
        record_step: bool = False,
    ) -> FrameCommitReceiptDict:
        """Durably commits a completed tool receipt (useful for execution & reconciliation)."""
        args_hash = hash_json(args)
        steps: list[dict[str, Any]] | None = None
        if record_step:
            steps = [
                {
                    "role": "tool",
                    "content": f"{tool_name}({call_id})",
                    "structured_payload": {
                        "call_id": call_id,
                        "tool_name": tool_name,
                        "arguments": args,
                        "output": output,
                    },
                    "status": "completed",
                }
            ]
        return self._db.commit_frame(
            self._session_id,
            self._branch,
            command_id=f"tool_complete:{call_id}",
            steps=steps,
            tool_effects=[
                {
                    "call_id": call_id,
                    "tool_name": tool_name,
                    "args_hash": args_hash,
                    "state": {
                        "kind": "completed",
                        "output": output,
                        "output_artifact_id": output_artifact_id,
                    },
                    "idempotency_key": idempotency_key,
                }
            ],
        )

    def record_tool_failure(
        self,
        call_id: str,
        tool_name: str,
        args: Any,
        error: str,
        *,
        idempotency_key: str | None = None,
    ) -> FrameCommitReceiptDict:
        """Durably commits a deterministic tool failure receipt."""
        args_hash = hash_json(args)
        return self._db.commit_frame(
            self._session_id,
            self._branch,
            tool_effects=[
                {
                    "call_id": call_id,
                    "tool_name": tool_name,
                    "args_hash": args_hash,
                    "state": {"kind": "failed", "error": error},
                    "idempotency_key": idempotency_key,
                }
            ],
        )

    def execute_tool_idempotent(
        self,
        call_id: str,
        tool_name: str,
        args: Any,
        fn: Callable[..., Any],
        *,
        idempotency_key: str | None = None,
        record_failure: bool = False,
        record_step: bool = False,
    ) -> Any:
        """Executes a side-effecting tool at most once across crashes/retries.

        1. Checks durable completed receipts first — skips `fn` and returns
           cached output if already completed with matching args hash.
        2. Commits a durable `Intent` record BEFORE calling `fn`.
        3. Commits the `Completed` receipt atomically after `fn` returns.
        4. If `fn` raises while `record_failure=False` (default), leaves the
           durable `Intent` intact so `recover()` reports `OutcomeUnknown`.
        """
        args_hash = hash_json(args)
        hit, cached_output = self._lookup_completed_tool(
            call_id, args_hash, idempotency_key
        )
        if hit:
            return cached_output

        self._record_tool_intent(call_id, tool_name, args_hash, idempotency_key)
        try:
            output = _invoke_tool_sync(fn, args)
        except BaseException as exc:
            if record_failure and isinstance(exc, Exception):
                self.record_tool_failure(
                    call_id,
                    tool_name,
                    args,
                    f"{type(exc).__name__}: {exc}",
                    idempotency_key=idempotency_key,
                )
            raise

        self.record_tool_completion(
            call_id,
            tool_name,
            args,
            output,
            idempotency_key=idempotency_key,
            record_step=record_step,
        )
        return output

    async def aexecute_tool_idempotent(
        self,
        call_id: str,
        tool_name: str,
        args: Any,
        fn: Callable[..., Any] | Callable[..., Awaitable[Any]],
        *,
        idempotency_key: str | None = None,
        record_failure: bool = False,
        record_step: bool = False,
    ) -> Any:
        """Async variant of `execute_tool_idempotent` supporting sync or async `fn`."""
        args_hash = hash_json(args)
        hit, cached_output = await asyncio.to_thread(
            self._lookup_completed_tool, call_id, args_hash, idempotency_key
        )
        if hit:
            return cached_output

        await asyncio.to_thread(
            self._record_tool_intent, call_id, tool_name, args_hash, idempotency_key
        )
        try:
            output = await _invoke_tool_async(fn, args)
        except BaseException as exc:
            if record_failure and isinstance(exc, Exception):
                await asyncio.to_thread(
                    self.record_tool_failure,
                    call_id,
                    tool_name,
                    args,
                    f"{type(exc).__name__}: {exc}",
                    idempotency_key=idempotency_key,
                )
            raise

        await asyncio.to_thread(
            self.record_tool_completion,
            call_id,
            tool_name,
            args,
            output,
            idempotency_key=idempotency_key,
            record_step=record_step,
        )
        return output

    # -------------------------------------------------------------------------
    # O(1) COW Branch Forking, Diff & Merge
    # -------------------------------------------------------------------------

    def fork(
        self, new_branch: str, *, metadata: Any = None
    ) -> TofuAgentSession:
        """Forks the current branch in O(1) via COW and returns a new bound session."""
        self._db.fork_branch(
            self._session_id,
            self._branch,
            new_branch,
            metadata=metadata,
        )
        return TofuAgentSession(
            self._db,
            self._session_id,
            branch=new_branch,
            create_if_missing=False,
        )

    async def afork(
        self, new_branch: str, *, metadata: Any = None
    ) -> TofuAgentSession:
        return await asyncio.to_thread(self.fork, new_branch, metadata=metadata)

    def diff(self, other_branch: str) -> BranchDiffReportDict:
        """Computes structural COW diff from this branch to `other_branch`."""
        return self._db.diff_branches(self._session_id, self._branch, other_branch)

    def merge_from(
        self, src_branch: str, *, policy: ConflictPolicy = "abort"
    ) -> BranchMergeReportDict:
        """3-way merges `src_branch` into this session's branch."""
        return self._db.merge_branch(
            self._session_id, src_branch, self._branch, policy=policy
        )

    # -------------------------------------------------------------------------
    # Branch-Isolated Hybrid Memory (BM25 + HNSW Vector + RRF)
    # -------------------------------------------------------------------------

    def remember(
        self,
        id: str,
        text: str,
        *,
        embedding: Sequence[float] | None = None,
        metadata: Any = None,
        namespace: str = "",
        created_at_ms: int | None = None,
    ) -> MemoryRecordDict:
        """Atomically indexes a memory into this branch's BM25 + HNSW index."""
        return self._db.upsert_memory(
            self._session_id,
            self._branch,
            id,
            text,
            namespace=namespace,
            embedding=embedding,
            metadata=metadata,
            created_at_ms=created_at_ms,
        )

    async def aremember(
        self,
        id: str,
        text: str,
        *,
        embedding: Sequence[float] | None = None,
        metadata: Any = None,
        namespace: str = "",
        created_at_ms: int | None = None,
    ) -> MemoryRecordDict:
        return await asyncio.to_thread(
            self.remember,
            id,
            text,
            embedding=embedding,
            metadata=metadata,
            namespace=namespace,
            created_at_ms=created_at_ms,
        )

    def recall(
        self,
        query: str | None = None,
        *,
        embedding: Sequence[float] | None = None,
        limit: int = 10,
        namespace: str | None = None,
        metadata_eq: Mapping[str, Any] | None = None,
        rrf_k: float = 60.0,
        temporal_boost: Mapping[str, Any] | None = None,
    ) -> list[HybridHitDict]:
        """Retrieves memories from this branch via BM25, HNSW vector, or RRF hybrid search."""
        return self._db.search_memory(
            self._session_id,
            self._branch,
            text=query,
            embedding=embedding,
            namespace=namespace,
            metadata_eq=metadata_eq,
            limit=limit,
            rrf_k=rrf_k,
            temporal_boost=temporal_boost,
        )

    async def arecall(
        self,
        query: str | None = None,
        *,
        embedding: Sequence[float] | None = None,
        limit: int = 10,
        namespace: str | None = None,
        metadata_eq: Mapping[str, Any] | None = None,
        rrf_k: float = 60.0,
        temporal_boost: Mapping[str, Any] | None = None,
    ) -> list[HybridHitDict]:
        return await asyncio.to_thread(
            self.recall,
            query,
            embedding=embedding,
            limit=limit,
            namespace=namespace,
            metadata_eq=metadata_eq,
            rrf_k=rrf_k,
            temporal_boost=temporal_boost,
        )

    # -------------------------------------------------------------------------
    # Crash Frontier Recovery, Context Continuation, KV & Checkpoints
    # -------------------------------------------------------------------------

    def recover(self) -> FrontierRecoveryReport:
        """Inspects the exact durable frontier and returns a `FrontierRecoveryReport`."""
        raw = self._db.recover_frontier(self._session_id, self._branch)
        return FrontierRecoveryReport.from_dict(raw)

    async def arecover(self) -> FrontierRecoveryReport:
        return await asyncio.to_thread(self.recover)

    def read_context_since(
        self, cursor: ContextCursorDict | Mapping[str, Any] | None = None
    ) -> CertifiedContextDeltaDict:
        return self._db.read_context_since(self._session_id, self._branch, cursor)

    def list_steps(
        self, *, from_ordinal: int = 0, limit: int | None = None
    ) -> list[StepNodeDict]:
        return self._db.list_steps(
            self._session_id, self._branch, from_ordinal=from_ordinal, limit=limit
        )

    def get_kv(self, key: str) -> Any:
        return self._db.get_kv(self._session_id, self._branch, key)

    def set_kv(self, key: str, value: Any) -> FrameCommitReceiptDict:
        return self._db.commit_frame(
            self._session_id, self._branch, kv_puts={key: value}
        )

    def list_kv(self) -> dict[str, Any]:
        return self._db.list_kv(self._session_id, self._branch)

    def checkpoint(
        self,
        *,
        state: Any = None,
        metadata: Any = None,
        checkpoint_id: str | None = None,
        namespace: str = "",
    ) -> CheckpointRecordDict:
        return self._db.put_checkpoint(
            self._session_id,
            self._branch,
            state=state,
            metadata=metadata,
            checkpoint_id=checkpoint_id,
            namespace=namespace,
        )

    def time_travel_fork(
        self, checkpoint_id: str, new_branch: str
    ) -> TofuAgentSession:
        self._db.time_travel_fork(self._session_id, checkpoint_id, new_branch)
        return TofuAgentSession(
            self._db,
            self._session_id,
            branch=new_branch,
            create_if_missing=False,
        )

    def compact(self, up_to_ordinal: int, summary_content: str) -> StepNodeDict:
        return self._db.compact_history(
            self._session_id, self._branch, up_to_ordinal, summary_content
        )


__all__ = ["TofuAgentSession"]
