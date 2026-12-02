/**
 * Strict TypeScript domain model matching `tofu-harness-db` (`model.rs`, `server.rs`,
 * `tofu-engine::scope`, `tofu-engine::cow_btree`, and `tofu-harness-index::hybrid`).
 *
 * ## Responsibility
 * Defines every JSON wire interface, discriminated union, query type, receipt,
 * recovery report, diff/merge report, checkpoint, artifact, SSE commit event,
 * and typed error class exchanged with a `tofu-harness-db` HTTP/SSE server.
 *
 * ## Invariants
 * - All wire payload property names match Rust `serde` serialization 1:1 so
 *   cursors, steps, artifacts, and tool effect records round-trip losslessly.
 * - `[u8; 32]` BLAKE3 digests are represented as 64-character lowercase hex
 *   strings (`HexDigest32`), matching Rust's `hex_bytes32` codec.
 * - Multi-tenant ownership is always explicit via `Scope` / `ScopeInput` —
 *   never implicit global state.
 */

// ============================================================================
// Primitive JSON & Identifier Aliases
// ============================================================================

export type JsonPrimitive = string | number | boolean | null;
export type JsonArray = JsonValue[];
export type JsonObject = { [key: string]: JsonValue };
export type JsonValue = JsonPrimitive | JsonObject | JsonArray;

/** Unique logical identifier for an agent session within a `Scope`. */
export type SessionId = string;
/** Unique identifier for an immutable execution step within a branch. */
export type StepId = string;
/** Writable COW branch name within a session (default `"main"`). */
export type BranchName = string;
/** Caller-supplied idempotency key for atomic `ExecutionFrame` commits. */
export type CommandId = string;
/** Content-addressed artifact handle within a `Scope`. */
export type ArtifactId = string;
/** Memory document identifier within a session branch. */
export type MemoryId = string;
/** Durable workflow/graph checkpoint identifier within a session. */
export type CheckpointId = string;
/** 64-character lowercase hex string encoding a 32-byte BLAKE3 digest. */
export type HexDigest32 = string;

/** Zero 32-byte digest used as the Merkle chain anchor before step 0. */
export const ZERO_DIGEST: HexDigest32 = "0".repeat(64);

/** Standard Cormack, Clarke & Buettcher (2009) Reciprocal Rank Fusion constant. */
export const DEFAULT_RRF_K = 60.0;

// ============================================================================
// Multi-Tenant Ownership Scope & Health
// ============================================================================

/** Wire representation of `tofu_engine::Scope` (returned in `CommitEvent`). */
export interface Scope {
  tenant_id: string;
  owner_id: string;
}

/** Ergonomic camelCase scope configuration accepted by `HarnessDbClient`. */
export interface ScopeInput {
  tenantId: string;
  ownerId: string;
}

/** Accepts either camelCase `ScopeInput` or Rust wire `Scope`. */
export type ClientScope = ScopeInput | Scope;

/** Response payload returned by `GET /health`. */
export interface HealthResponse {
  status: string;
  store_uuid: string;
  current_sequence: number;
}

// ============================================================================
// Sessions
// ============================================================================

/** Top-level agent session metadata stored in the tenant/owner catalog. */
export interface Session {
  session_id: SessionId;
  title: string;
  default_branch: BranchName;
  metadata: JsonValue;
  created_at_ms: number;
  updated_at_ms: number;
}

/** Input payload for `POST /v1/sessions`. */
export interface CreateSessionRequest {
  /** Optional explicit session ID (auto-generated UUIDv4 if omitted). */
  session_id?: SessionId | null;
  /** Human-readable session title. */
  title?: string;
  /** Name of the initial branch (defaults to `"main"`). */
  default_branch?: BranchName | null;
  /** Arbitrary framework/application metadata. */
  metadata?: JsonValue;
}

// ============================================================================
// Execution DAG Steps, Tool Calls, Token Usage & Artifacts
// ============================================================================

/** Logical role of an immutable execution step. */
export type StepRole =
  | "system"
  | "user"
  | "assistant"
  | "tool"
  | "checkpoint"
  | "compaction";

/** Execution lifecycle status of a step. */
export type StepStatus =
  | "pending"
  | "running"
  | "completed"
  | "failed"
  | "interrupted";

/** Exact token accounting and micro-USD cost tracking attached to a step. */
export interface TokenUsage {
  input_tokens: number;
  output_tokens: number;
  cached_tokens: number;
  cost_micro_usd: number;
}

/** Partial token usage accepted in `StepInput` (omitted fields default to 0). */
export type TokenUsageInput = Partial<TokenUsage>;

/** Structured tool invocation recorded on a `StepNode`. */
export interface ToolCallRecord {
  call_id: string;
  tool_name: string;
  arguments?: JsonValue;
  args_hash: HexDigest32;
}

/** Content-addressed artifact descriptor backed by deduplicated 1 MiB Zstd blobs. */
export interface ArtifactRef {
  artifact_id: ArtifactId;
  blob_id: string;
  mime_type: string;
  byte_len: number;
  sha256_hex: string;
  metadata: JsonValue;
  created_at_ms: number;
}

/** Immutable, tamper-evident execution DAG node stored per session branch. */
export interface StepNode {
  step_id: StepId;
  session_id: SessionId;
  branch: BranchName;
  ordinal: number;
  parent_step_id: StepId | null;
  role: StepRole;
  content: string;
  structured_payload: JsonValue | null;
  tool_calls: ToolCallRecord[];
  artifacts: ArtifactRef[];
  token_usage: TokenUsage;
  status: StepStatus;
  /** BLAKE3 over canonical step content + parent hash (tamper-evident Merkle node). */
  content_hash: HexDigest32;
  /** Running BLAKE3 chain digest from genesis `0..=ordinal`. */
  chain_digest: HexDigest32;
  created_at_ms: number;
}

/** Caller-provided step payload inside an `ExecutionFrame`. */
export interface StepInput {
  /** Optional explicit step ID (auto-generated UUIDv4 if omitted). */
  step_id?: StepId | null;
  /** Optional explicit DAG parent step ID (auto-linked to previous branch tip if omitted). */
  parent_step_id?: StepId | null;
  role: StepRole;
  content: string;
  structured_payload?: JsonValue | null;
  tool_calls?: ToolCallRecord[];
  artifacts?: ArtifactRef[];
  token_usage?: TokenUsageInput;
  status?: StepStatus;
  created_at_ms?: number | null;
}

// ============================================================================
// Tool Effects, Hybrid Memory & Outbox Events (Atomic ExecutionFrame)
// ============================================================================

/** Durable lifecycle state of an external tool side-effect (tagged by `kind`). */
export type ToolEffectState =
  | { kind: "intent" }
  | { kind: "running" }
  | {
      kind: "completed";
      output: JsonValue;
      output_artifact_id?: ArtifactId | null;
    }
  | { kind: "failed"; error: string };

/** Durable ledger entry tracking one tool call's intent or completion outcome. */
export interface ToolEffectRecord {
  call_id: string;
  tool_name: string;
  args_hash: HexDigest32;
  state: ToolEffectState;
  idempotency_key?: string | null;
}

/** Input document for branch-isolated BM25 + HNSW vector hybrid memory upsert. */
export interface MemoryUpsert {
  id: MemoryId;
  namespace?: string;
  text: string;
  embedding?: number[] | null;
  metadata?: JsonValue;
  created_at_ms?: number | null;
}

/** Canonical persisted memory record stored alongside transactional BM25+HNSW postings. */
export interface MemoryRecord {
  id: MemoryId;
  namespace: string;
  text: string;
  embedding: number[] | null;
  metadata: JsonValue;
  created_at_ms: number;
  updated_at_ms: number;
}

/** Input event staged into a branch's transactional outbox inside an `ExecutionFrame`. */
export interface OutboxEventInput {
  event_id?: string | null;
  topic: string;
  payload?: JsonValue;
}

/** Persisted transactional outbox event committed atomically with its execution frame. */
export interface OutboxEvent {
  event_id: string;
  seq: number;
  topic: string;
  payload: JsonValue;
  created_at_ms: number;
}

/**
 * Atomic unit of durable agent progress committed in ONE ACID WAL transaction.
 *
 * Combines idempotent receipt fencing, optional CAS branch-generation fencing,
 * step appends, tool intent/completion effects, BM25+HNSW memory mutations,
 * structured agent KV state, and transactional outbox events.
 */
export interface ExecutionFrame {
  /** Optional idempotency command ID. Replaying same ID + digest returns cached receipt. */
  command_id?: CommandId | null;
  /** Optional explicit 64-char hex 32-byte digest (auto-computed canonically if omitted). */
  request_digest?: HexDigest32 | null;
  /** Optional CAS anti-ABA fence on the target branch's current generation. */
  expected_branch_generation?: number | null;
  /** Zero or more sequential steps appended atomically to the branch Merkle chain. */
  steps?: StepInput[];
  /** Tool effect intents, updates, completions, or failures recorded atomically. */
  tool_effects?: ToolEffectRecord[];
  /** Hybrid memory documents upserted into this branch's transactional BM25+HNSW index. */
  memory_upserts?: MemoryUpsert[];
  /** Hybrid memory document IDs deleted from this branch's BM25+HNSW index. */
  memory_deletes?: MemoryId[];
  /** Structured agent state KV upserts committed atomically. */
  kv_puts?: Record<string, JsonValue>;
  /** Structured agent state KV keys deleted atomically. */
  kv_deletes?: string[];
  /** Transactional outbox events committed atomically with this frame. */
  outbox_events?: OutboxEventInput[];
}

/** Receipt returned after committing (or idempotently replaying) an `ExecutionFrame`. */
export interface FrameCommitReceipt {
  session_id: SessionId;
  branch: BranchName;
  command_id: CommandId | null;
  branch_generation: number;
  first_ordinal: number | null;
  last_ordinal: number | null;
  step_ids: StepId[];
  steps_appended: number;
  tool_effects_recorded: number;
  memories_upserted: number;
  memories_deleted: number;
  kv_keys_written: number;
  outbox_events_recorded: number;
  cursor: ContextCursor;
}

// ============================================================================
// Certified O(delta) Context Continuation
// ============================================================================

/** Cryptographically certified cursor pointing to a verified branch frontier. */
export interface ContextCursor {
  session_id: SessionId;
  branch: BranchName;
  branch_generation: number;
  certified_ordinal: number;
  chain_digest: HexDigest32;
  epoch_id: string;
  total_steps: number;
}

/** Result of `readContextSince`: either an O(delta) verified suffix or a full verified rebuild. */
export interface CertifiedContextDelta {
  steps: StepNode[];
  cursor: ContextCursor;
  /** `false` on valid O(delta) continuation; `true` when rebuilt from genesis. */
  full_rebuild: boolean;
  /** Exact number of step records scanned from storage. */
  steps_scanned: number;
  /** Diagnostic explanation when `full_rebuild === true`. */
  invalidation_reason: string | null;
}

// ============================================================================
// Crash Frontier Recovery
// ============================================================================

/** Explicit recovery disposition for tool calls left unresolved at crash time. */
export type RecoveryDisposition = "outcome_unknown";

/** Reusable completed tool output recovered from the durable frontier. */
export interface CompletedToolReuse {
  call_id: string;
  tool_name: string;
  args_hash: HexDigest32;
  output: JsonValue;
  output_artifact_id: ArtifactId | null;
  idempotency_key: string | null;
}

/** Unresolved tool call requiring explicit reconciliation after a crash or interruption. */
export interface UnresolvedToolCall {
  record: ToolEffectRecord;
  disposition: RecoveryDisposition;
}

/** Exact durable frontier recovery report produced after a crash or restart. */
export interface FrontierRecoveryReport {
  session_id: SessionId;
  branch: BranchName;
  branch_generation: number;
  resume_cursor: ContextCursor;
  total_steps: number;
  /** Completed steps safe to reuse directly without re-paying LLM tokens. */
  reusable_steps: StepNode[];
  /** Steps in `pending`, `running`, `interrupted`, or `failed` state at the frontier. */
  incomplete_steps: StepNode[];
  /** Completed tool outputs keyed by `call_id` for zero-rework replay. */
  completed_tool_calls: Record<string, CompletedToolReuse>;
  /** Deterministically failed tool calls. */
  failed_tool_calls: ToolEffectRecord[];
  /** Unresolved `intent` / `running` tool calls flagged `"outcome_unknown"`. */
  unresolved_tool_calls: UnresolvedToolCall[];
  /** Most recent durable checkpoint on this branch, if any. */
  latest_checkpoint: CheckpointRecord | null;
  /** Committed transactional outbox events present on this branch. */
  outbox_events: OutboxEvent[];
}

// ============================================================================
// Branches, Structural Diff & 3-Way Semantic Merge
// ============================================================================

/** Public metadata describing a writable COW branch within a session. */
export interface BranchInfo {
  session_id: SessionId;
  branch: BranchName;
  generation: number;
  parent_branch: BranchName | null;
  root_block_id: string | null;
  step_count: number;
  last_ordinal: number | null;
  metadata: JsonValue;
  created_seq: number;
  updated_seq: number;
}

/** Alias matching Rust `SessionBranchInfo`. */
export type SessionBranchInfo = BranchInfo;

/** Underlying COW B+Tree diff telemetry proving O(1) subtree skipping. */
export interface BranchDiffStats {
  pages_visited: number;
  subtrees_skipped: number;
  added: number;
  removed: number;
  modified: number;
}

/** Before/after structured KV modification captured by `diffBranches`. */
export interface KvModification {
  old_value: JsonValue;
  new_value: JsonValue;
}

/** Structured semantic diff between two branches of a session, paired with COW B+Tree telemetry. */
export interface BranchDiffReport {
  session_id: SessionId;
  base_branch: BranchName;
  target_branch: BranchName;
  steps_added: StepNode[];
  steps_removed: StepNode[];
  steps_modified: StepNode[];
  memories_added: MemoryRecord[];
  memories_removed: MemoryId[];
  memories_modified: MemoryRecord[];
  kv_added: Record<string, JsonValue>;
  kv_removed: string[];
  kv_modified: Record<string, KvModification>;
  diff_stats: BranchDiffStats;
}

/** Domain category of a 3-way branch merge conflict. */
export type ConflictDomain = "kv" | "memory" | "tool_effect";

/**
 * Conflict resolution policy for 3-way branch merge (`tofu_engine::ConflictPolicy`).
 *
 * Matches Rust's exact PascalCase serde serialization on the wire.
 */
export type MergeConflictPolicy =
  | "AbortOnConflict"
  | "SourceWins"
  | "DestinationWins";

/** Alias matching Rust `ConflictPolicy`. */
export type ConflictPolicy = MergeConflictPolicy;

/** Exact conflict encountered during 3-way branch merge. */
export interface BranchMergeConflict {
  domain: ConflictDomain;
  key: string;
  base_value: JsonValue | null;
  src_value: JsonValue | null;
  dst_value: JsonValue | null;
}

/** Outcome of a 3-way structural + semantic branch merge (`mergeBranch`). */
export interface BranchMergeReport {
  session_id: SessionId;
  src_branch: BranchName;
  dst_branch: BranchName;
  merged: boolean;
  fast_forward: boolean;
  policy: MergeConflictPolicy;
  dst_generation: number;
  steps_merged: number;
  memories_merged: number;
  kv_keys_merged: number;
  tool_effects_merged: number;
  conflicts: BranchMergeConflict[];
  diff_stats: BranchDiffStats;
}

// ============================================================================
// Branch-Isolated Hybrid Memory Search (BM25 + HNSW Vector + RRF)
// ============================================================================

/** Optional exponential half-life recency multiplier applied on top of RRF score. */
export interface TemporalBoost {
  reference_time_ms: number;
  half_life_ms: number;
  weight: number;
}

/**
 * Unified hybrid query supporting text-only BM25, vector-only HNSW, or RRF-fused retrieval.
 *
 * `HarnessDbClient.searchMemory` fills wire defaults (`metadata_eq: {}`,
 * `limit: 10`, `rrf_k: 60.0`) automatically when omitted.
 */
export interface HybridQuery {
  text?: string | null;
  embedding?: number[] | null;
  namespace?: string | null;
  metadata_eq?: Record<string, JsonValue>;
  limit?: number;
  rrf_k?: number;
  temporal_boost?: TemporalBoost | null;
}

/** Fused hybrid search hit with transparent per-modality score & rank breakdown. */
export interface HybridHit {
  doc_id: string;
  /** Final fused ranking score (`rrf_score` with optional `TemporalBoost`). */
  score: number;
  /** Pure Reciprocal Rank Fusion score before temporal adjustment. */
  rrf_score: number;
  bm25_score: number | null;
  bm25_rank: number | null;
  vector_score: number | null;
  vector_distance: number | null;
  vector_rank: number | null;
  matched_terms: string[];
  namespace: string;
  metadata: JsonValue;
  created_at_ms: number;
}

// ============================================================================
// Durable Workflow / LangGraph Checkpoints & Time-Travel
// ============================================================================

/** Input payload for creating a durable point-in-time checkpoint on a branch. */
export interface CheckpointInput {
  checkpoint_id?: CheckpointId | null;
  parent_checkpoint_id?: CheckpointId | null;
  namespace?: string;
  state?: JsonValue;
  metadata?: JsonValue;
}

/** Persisted checkpoint pinned in O(1) via `tofu-engine`'s snapshot pin mechanism. */
export interface CheckpointRecord {
  checkpoint_id: CheckpointId;
  session_id: SessionId;
  branch: BranchName;
  parent_checkpoint_id: CheckpointId | null;
  namespace: string;
  step_ordinal: number | null;
  branch_generation: number;
  snapshot_pin_id: string;
  state: JsonValue;
  metadata: JsonValue;
  created_at_ms: number;
}

// ============================================================================
// Real-Time Commit Broadcast Events (SSE)
// ============================================================================

/** Typed event emitted over `GET /v1/events/stream` after every durable frame commit. */
export interface CommitEvent {
  scope: Scope;
  session_id: SessionId;
  branch: BranchName;
  branch_generation: number;
  first_ordinal: number | null;
  last_ordinal: number | null;
  step_count: number;
  command_id: CommandId | null;
  timestamp_ms: number;
}

// ============================================================================
// Declarative Analytical SQL, Cloud Object-Storage Sync & Maintenance Stats
// ============================================================================

/** Tabular JSON result returned by `POST /v1/sql` (`HarnessDbClient.querySql`). */
export interface SqlQueryResult {
  columns: string[];
  rows: JsonValue[][];
  row_count: number;
  elapsed_us: number;
}

/** S3-compatible object store target (AWS S3, Cloudflare R2, MinIO, Aliyun OSS). */
export interface S3StoreConfig {
  endpoint: string;
  region: string;
  bucket: string;
  prefix?: string;
  access_key_id: string;
  secret_access_key: string;
  session_token?: string | null;
  force_path_style?: boolean;
}

/** Target object store accepted by `POST /v1/cloud/push` and `POST /v1/cloud/pull-branch`. */
export type CloudStoreTarget =
  | { local_store: string }
  | { s3: S3StoreConfig };

/** Request payload for `POST /v1/cloud/pull-branch`. */
export type PullBranchFromCloudRequest = CloudStoreTarget & {
  session_id: SessionId;
  remote_branch: BranchName;
  local_branch: BranchName;
};

/** Telemetry report returned by `POST /v1/cloud/push`. */
export interface CloudPushReport {
  manifest_generation: number;
  blocks_uploaded: number;
  blocks_skipped_dedup: number;
  bytes_uploaded: number;
  total_reachable_blocks: number;
}

/** Telemetry report returned by `POST /v1/cloud/pull-branch`. */
export interface CloudPullReport {
  manifest_generation: number;
  blocks_downloaded: number;
  blocks_skipped_local: number;
  bytes_downloaded: number;
  branches_hydrated: number;
}

/** Cumulative telemetry counters returned by `GET /v1/stats/maintenance`. */
export interface MaintenanceStats {
  auto_checkpoints: number;
  auto_packs: number;
  auto_gcs: number;
  last_wal_bytes_reclaimed: number;
}

// ============================================================================
// Client & Method Options
// ============================================================================

/** Options for `HarnessDbClient.listSteps`. */
export interface ListStepsOptions {
  fromOrdinal?: number;
  limit?: number;
}

/** Options for `HarnessDbClient.putArtifact`. */
export interface PutArtifactOptions {
  mimeType?: string;
  metadata?: JsonValue;
}

/** Options for `HarnessDbClient.subscribeEvents`. */
export interface SubscribeEventsOptions {
  /** Optional server-side session filter (`?session_id=...`). */
  sessionId?: SessionId;
  /** Optional server-side branch filter (`?branch=...`). */
  branch?: BranchName;
  /** Optional abort signal to cancel the SSE stream cleanly. */
  signal?: AbortSignal;
  /** Optional callback invoked if the server emits `event: lagged`. */
  onLagged?: (skipped: number) => void;
}

/** Constructor options for `HarnessDbClient`. */
export interface HarnessDbClientOptions {
  /** Base HTTP URL of the `tofu-harness-db` server (e.g. `"http://127.0.0.1:7432"`). */
  baseUrl: string;
  /** Explicit multi-tenant scope sent via `X-Tofu-Tenant-Id` and `X-Tofu-Owner-Id`. */
  scope?: ClientScope;
  /** Optional bearer token sent via `Authorization: Bearer <token>`. */
  bearerToken?: string;
  /** Optional custom `fetch` implementation (defaults to `globalThis.fetch`). */
  fetch?: typeof globalThis.fetch;
}

// ============================================================================
// Typed Server Error
// ============================================================================

/** Stable machine-readable error codes emitted by `tofu-harness-db`. */
export type HarnessErrorCode =
  | "invalid_argument"
  | "invalid_json"
  | "invalid_index_argument"
  | "unauthorized"
  | "not_found"
  | "session_not_found"
  | "session_already_exists"
  | "branch_not_found"
  | "branch_already_exists"
  | "cannot_delete_default_branch"
  | "step_not_found"
  | "checkpoint_not_found"
  | "checkpoint_already_exists"
  | "artifact_not_found"
  | "idempotency_conflict"
  | "generation_mismatch"
  | "occ_conflict"
  | "store_locked"
  | "cloud_sync_conflict"
  | "object_store_error"
  | "backup_error"
  | "encryption_error"
  | "sql_authorizer_denied"
  | "sql_error"
  | "sql_timeout"
  | "chain_integrity_violation"
  | "corrupt_data"
  | "corrupt_index"
  | "storage_error"
  | "io_error"
  | "internal"
  | "http_error"
  | (string & {});

/**
 * Typed error raised on any non-2xx response from `tofu-harness-db`.
 *
 * Preserves the HTTP status code, stable machine `code`, and human-readable `message`
 * from `{ "error": { "code": "...", "message": "..." } }`.
 */
export class HarnessDbError extends Error {
  readonly status: number;
  readonly code: HarnessErrorCode;

  constructor(status: number, code: HarnessErrorCode, message: string) {
    super(message);
    this.name = "HarnessDbError";
    this.status = status;
    this.code = code;
    Object.setPrototypeOf(this, new.target.prototype);
  }
}
