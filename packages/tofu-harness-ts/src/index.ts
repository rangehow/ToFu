/**
 * `@tofu/harness-db` — Zero-dependency TypeScript/Node.js SDK for `tofu-harness-db`.
 *
 * ## Responsibility
 * Re-exports the complete HTTP/JSON + SSE client (`HarnessDbClient`), ergonomic
 * session/branch handles (`SessionHandle`, `BranchHandle`), strict domain types
 * (`types.ts`), chunk-safe SSE parser (`parseSseStream`), and managed local
 * server launcher (`ManagedHarnessServer`).
 */

export {
  BranchHandle,
  HarnessDbClient,
  HarnessDbError,
  SessionHandle,
  parseSseStream,
  type SseFrame,
} from "./client.js";

export {
  ManagedHarnessServer,
  type DurabilityMode,
  type ManagedHarnessServerOptions,
} from "./server_process.js";

export {
  DEFAULT_RRF_K,
  ZERO_DIGEST,
  type ArtifactId,
  type ArtifactRef,
  type BranchDiffReport,
  type BranchDiffStats,
  type BranchInfo,
  type BranchMergeConflict,
  type BranchMergeReport,
  type BranchName,
  type CertifiedContextDelta,
  type CheckpointId,
  type CheckpointInput,
  type CheckpointRecord,
  type ClientScope,
  type CommandId,
  type CommitEvent,
  type CompletedToolReuse,
  type ConflictDomain,
  type ConflictPolicy,
  type ContextCursor,
  type CreateSessionRequest,
  type ExecutionFrame,
  type FrameCommitReceipt,
  type FrontierRecoveryReport,
  type HarnessDbClientOptions,
  type HarnessErrorCode,
  type HealthResponse,
  type HexDigest32,
  type HybridHit,
  type HybridQuery,
  type JsonArray,
  type JsonObject,
  type JsonPrimitive,
  type JsonValue,
  type KvModification,
  type ListStepsOptions,
  type MemoryId,
  type MemoryRecord,
  type MemoryUpsert,
  type MergeConflictPolicy,
  type OutboxEvent,
  type OutboxEventInput,
  type PutArtifactOptions,
  type RecoveryDisposition,
  type Scope,
  type ScopeInput,
  type Session,
  type SessionBranchInfo,
  type SessionId,
  type StepId,
  type StepInput,
  type StepNode,
  type StepRole,
  type StepStatus,
  type SubscribeEventsOptions,
  type TemporalBoost,
  type TokenUsage,
  type TokenUsageInput,
  type ToolCallRecord,
  type ToolEffectRecord,
  type ToolEffectState,
  type UnresolvedToolCall,
} from "./types.js";
