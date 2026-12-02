"""Typed multi-tenant scope, domain dataclasses, and TypedDict contracts.

Responsibility:
    Defines the explicit multi-tenant `Scope(tenant_id, owner_id)` boundary,
    `FrontierRecoveryReport` structured dataclass, and full `TypedDict`
    annotations mirroring every JSON record returned by `tofu-harness-db`.

Invariants:
    - `Scope` NEVER relies on process-global single-user state; callers pass an
      explicit `Scope` (accepting non-empty `str` or `int`, normalized to `str`
      for collision-free bijective Rust `tofu_engine::Scope` framing).
    - All dataclasses provide `.to_dict()` and dict-style `report["field"]`
      lookup for ergonomic interoperability with JSON-centric agent loops.
"""

from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Literal, TypedDict

DEFAULT_BRANCH = "main"

Durability = Literal["strict", "normal"]
VectorQuantization = Literal["sq8", "fp32"]
ConflictPolicy = Literal["abort", "source_wins", "destination_wins"]
StepRole = Literal["system", "user", "assistant", "tool", "checkpoint", "compaction"]
StepStatus = Literal["pending", "running", "completed", "failed", "interrupted"]


def _normalize_scope_part(label: str, raw: str | int) -> str:
    if isinstance(raw, bool):
        raise TypeError(f"{label} must be a non-empty str or int, not bool")
    if isinstance(raw, int):
        value = str(raw)
    elif isinstance(raw, str):
        value = raw
    else:
        raise TypeError(f"{label} must be a non-empty str or int, got {type(raw).__name__}")
    if not value:
        raise ValueError(f"{label} must not be empty")
    if "\x00" in value:
        raise ValueError(f"{label} must not contain NUL bytes")
    return value


@dataclass(frozen=True)
class Scope:
    """Explicit multi-tenant ownership boundary `(tenant_id, owner_id)`.

    Both `str` (e.g. `Scope("acme", "alice")`) and `int` (e.g. `Scope(1, 1)`)
    identifiers are accepted and normalized to validated non-empty UTF-8 strings.
    """

    tenant_id: str | int = "default"
    owner_id: str | int = "local"

    def __post_init__(self) -> None:
        object.__setattr__(
            self, "tenant_id", _normalize_scope_part("tenant_id", self.tenant_id)
        )
        object.__setattr__(
            self, "owner_id", _normalize_scope_part("owner_id", self.owner_id)
        )

    @property
    def tenant_str(self) -> str:
        return str(self.tenant_id)

    @property
    def owner_str(self) -> str:
        return str(self.owner_id)

    def to_dict(self) -> dict[str, str]:
        return {"tenant_id": self.tenant_str, "owner_id": self.owner_str}


class SessionDict(TypedDict):
    session_id: str
    title: str
    default_branch: str
    metadata: Any
    created_at_ms: int
    updated_at_ms: int


class BranchInfoDict(TypedDict):
    session_id: str
    branch: str
    generation: int
    parent_branch: str | None
    root_block_id: str | None
    step_count: int
    last_ordinal: int | None
    metadata: Any
    created_seq: int
    updated_seq: int


class BranchDiffStatsDict(TypedDict):
    pages_visited: int
    subtrees_skipped: int
    added: int
    removed: int
    modified: int


class TokenUsageDict(TypedDict, total=False):
    input_tokens: int
    output_tokens: int
    cached_tokens: int
    cost_micro_usd: int


class ToolCallDict(TypedDict, total=False):
    call_id: str
    tool_name: str
    arguments: Any
    args_hash: str


class ArtifactRefDict(TypedDict):
    artifact_id: str
    blob_id: str
    mime_type: str
    byte_len: int
    sha256_hex: str
    metadata: Any
    created_at_ms: int


class StepNodeDict(TypedDict):
    step_id: str
    session_id: str
    branch: str
    ordinal: int
    parent_step_id: str | None
    role: StepRole
    content: str
    structured_payload: Any
    tool_calls: list[ToolCallDict]
    artifacts: list[ArtifactRefDict]
    token_usage: TokenUsageDict
    status: StepStatus
    content_hash: str
    chain_digest: str
    created_at_ms: int


class MemoryRecordDict(TypedDict):
    id: str
    namespace: str
    text: str
    embedding: list[float] | None
    metadata: Any
    created_at_ms: int
    updated_at_ms: int


class HybridHitDict(TypedDict):
    doc_id: str
    score: float
    rrf_score: float
    bm25_score: float | None
    bm25_rank: int | None
    vector_score: float | None
    vector_distance: float | None
    vector_rank: int | None
    matched_terms: list[str]
    namespace: str
    metadata: Any
    created_at_ms: int


class KvModificationDict(TypedDict):
    old_value: Any
    new_value: Any


class BranchDiffReportDict(TypedDict):
    session_id: str
    base_branch: str
    target_branch: str
    steps_added: list[StepNodeDict]
    steps_removed: list[StepNodeDict]
    steps_modified: list[StepNodeDict]
    memories_added: list[MemoryRecordDict]
    memories_removed: list[str]
    memories_modified: list[MemoryRecordDict]
    kv_added: dict[str, Any]
    kv_removed: list[str]
    kv_modified: dict[str, KvModificationDict]
    diff_stats: BranchDiffStatsDict


class BranchMergeConflictDict(TypedDict):
    domain: Literal["kv", "memory", "tool_effect"]
    key: str
    base_value: Any
    src_value: Any
    dst_value: Any


class BranchMergeReportDict(TypedDict):
    session_id: str
    src_branch: str
    dst_branch: str
    merged: bool
    fast_forward: bool
    policy: str
    dst_generation: int
    steps_merged: int
    memories_merged: int
    kv_keys_merged: int
    tool_effects_merged: int
    conflicts: list[BranchMergeConflictDict]
    diff_stats: BranchDiffStatsDict


class ContextCursorDict(TypedDict):
    session_id: str
    branch: str
    branch_generation: int
    certified_ordinal: int
    chain_digest: str
    epoch_id: str
    total_steps: int


class FrameCommitReceiptDict(TypedDict):
    session_id: str
    branch: str
    command_id: str | None
    branch_generation: int
    first_ordinal: int | None
    last_ordinal: int | None
    step_ids: list[str]
    steps_appended: int
    tool_effects_recorded: int
    memories_upserted: int
    memories_deleted: int
    kv_keys_written: int
    outbox_events_recorded: int
    cursor: ContextCursorDict


class CertifiedContextDeltaDict(TypedDict):
    steps: list[StepNodeDict]
    cursor: ContextCursorDict
    full_rebuild: bool
    steps_scanned: int
    invalidation_reason: str | None


class CheckpointRecordDict(TypedDict):
    checkpoint_id: str
    session_id: str
    branch: str
    parent_checkpoint_id: str | None
    namespace: str
    step_ordinal: int | None
    branch_generation: int
    snapshot_pin_id: str
    state: Any
    metadata: Any
    created_at_ms: int


class CompletedToolReuseDict(TypedDict):
    call_id: str
    tool_name: str
    args_hash: str
    output: Any
    output_artifact_id: str | None
    idempotency_key: str | None


class ToolEffectRecordDict(TypedDict):
    call_id: str
    tool_name: str
    args_hash: str
    state: dict[str, Any]
    idempotency_key: str | None


class UnresolvedToolCallDict(TypedDict):
    record: ToolEffectRecordDict
    disposition: Literal["outcome_unknown"]


class OutboxEventDict(TypedDict):
    event_id: str
    seq: int
    topic: str
    payload: Any
    created_at_ms: int


class FrontierRecoveryReportDict(TypedDict):
    session_id: str
    branch: str
    branch_generation: int
    resume_cursor: ContextCursorDict
    total_steps: int
    reusable_steps: list[StepNodeDict]
    incomplete_steps: list[StepNodeDict]
    completed_tool_calls: dict[str, CompletedToolReuseDict]
    failed_tool_calls: list[ToolEffectRecordDict]
    unresolved_tool_calls: list[UnresolvedToolCallDict]
    latest_checkpoint: CheckpointRecordDict | None
    outbox_events: list[OutboxEventDict]


class CheckpointReportDict(TypedDict):
    control_generation: int
    durable_sequence: int
    wal_generation: int


class PackReportDict(TypedDict):
    segment_name: str | None
    blocks_packed: int
    loose_files_removed: int
    bytes_packed: int


class GcReportDict(TypedDict):
    reachable_blocks: int
    loose_blocks_removed: int
    segments_compacted: int
    segments_removed: int
    bytes_reclaimed: int


class BackupReportDict(TypedDict):
    store_uuid: str
    control_generation: int
    durable_sequence: int
    blocks_copied: int
    blocks_skipped: int
    segments_copied: int
    segments_skipped: int
    bytes_copied: int
    bytes_skipped: int


class RestoreReportDict(TypedDict):
    store_uuid: str
    control_generation: int
    durable_sequence: int
    files_restored: int
    bytes_restored: int


class VerifyReportDict(TypedDict):
    store_uuid: str
    control_generation: int
    durable_sequence: int
    valid_control_slots: int
    wal_frames_replayed: int
    torn_wal_tail_bytes: int
    branches_verified: int
    snapshot_pins_verified: int
    blobs_verified: int
    blocks_verified: int
    segments_verified: int


class SalvageReportDict(TypedDict):
    branches_salvaged: int
    branches_corrupted: int
    snapshot_pins_salvaged: int
    blobs_salvaged: int
    blobs_corrupted: int
    keys_salvaged: int


class SqlQueryResultDict(TypedDict):
    columns: list[str]
    rows: list[list[Any]]
    row_count: int
    elapsed_us: int


class CloudPushReportDict(TypedDict):
    manifest_generation: int
    blocks_uploaded: int
    blocks_skipped_dedup: int
    bytes_uploaded: int
    total_reachable_blocks: int


class CloudPullReportDict(TypedDict):
    manifest_generation: int
    blocks_downloaded: int
    blocks_skipped_local: int
    bytes_downloaded: int
    branches_hydrated: int


class MaintenanceStatsDict(TypedDict):
    auto_checkpoints: int
    auto_packs: int
    auto_gcs: int
    last_wal_bytes_reclaimed: int


@dataclass
class FrontierRecoveryReport:
    """Structured crash frontier recovery report returned by `TofuAgentSession.recover()`."""

    session_id: str
    branch: str
    branch_generation: int
    resume_cursor: ContextCursorDict
    total_steps: int
    reusable_steps: list[StepNodeDict] = field(default_factory=list)
    incomplete_steps: list[StepNodeDict] = field(default_factory=list)
    completed_tool_calls: dict[str, CompletedToolReuseDict] = field(default_factory=dict)
    failed_tool_calls: list[ToolEffectRecordDict] = field(default_factory=list)
    unresolved_tool_calls: list[UnresolvedToolCallDict] = field(default_factory=list)
    latest_checkpoint: CheckpointRecordDict | None = None
    outbox_events: list[OutboxEventDict] = field(default_factory=list)

    @classmethod
    def from_dict(cls, data: FrontierRecoveryReportDict | dict[str, Any]) -> FrontierRecoveryReport:
        return cls(
            session_id=data["session_id"],
            branch=data["branch"],
            branch_generation=data["branch_generation"],
            resume_cursor=data["resume_cursor"],
            total_steps=data["total_steps"],
            reusable_steps=list(data.get("reusable_steps", [])),
            incomplete_steps=list(data.get("incomplete_steps", [])),
            completed_tool_calls=dict(data.get("completed_tool_calls", {})),
            failed_tool_calls=list(data.get("failed_tool_calls", [])),
            unresolved_tool_calls=list(data.get("unresolved_tool_calls", [])),
            latest_checkpoint=data.get("latest_checkpoint"),
            outbox_events=list(data.get("outbox_events", [])),
        )

    def to_dict(self) -> FrontierRecoveryReportDict:
        return {
            "session_id": self.session_id,
            "branch": self.branch,
            "branch_generation": self.branch_generation,
            "resume_cursor": self.resume_cursor,
            "total_steps": self.total_steps,
            "reusable_steps": self.reusable_steps,
            "incomplete_steps": self.incomplete_steps,
            "completed_tool_calls": self.completed_tool_calls,
            "failed_tool_calls": self.failed_tool_calls,
            "unresolved_tool_calls": self.unresolved_tool_calls,
            "latest_checkpoint": self.latest_checkpoint,
            "outbox_events": self.outbox_events,
        }

    def __getitem__(self, key: str) -> Any:
        return getattr(self, key)


__all__ = [
    "ArtifactRefDict",
    "BackupReportDict",
    "BranchDiffReportDict",
    "BranchDiffStatsDict",
    "BranchInfoDict",
    "BranchMergeConflictDict",
    "BranchMergeReportDict",
    "CertifiedContextDeltaDict",
    "CheckpointRecordDict",
    "CheckpointReportDict",
    "CloudPullReportDict",
    "CloudPushReportDict",
    "CompletedToolReuseDict",
    "ConflictPolicy",
    "ContextCursorDict",
    "DEFAULT_BRANCH",
    "Durability",
    "FrameCommitReceiptDict",
    "FrontierRecoveryReport",
    "FrontierRecoveryReportDict",
    "GcReportDict",
    "HybridHitDict",
    "KvModificationDict",
    "MaintenanceStatsDict",
    "MemoryRecordDict",
    "OutboxEventDict",
    "PackReportDict",
    "RestoreReportDict",
    "SalvageReportDict",
    "Scope",
    "SessionDict",
    "SqlQueryResultDict",
    "StepNodeDict",
    "StepRole",
    "StepStatus",
    "TokenUsageDict",
    "ToolCallDict",
    "ToolEffectRecordDict",
    "UnresolvedToolCallDict",
    "VectorQuantization",
    "VerifyReportDict",
]
