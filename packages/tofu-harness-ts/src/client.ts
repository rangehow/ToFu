/**
 * Zero-dependency HTTP/JSON + SSE client and ergonomic handles for `tofu-harness-db`.
 *
 * ## Responsibility
 * Implements `HarnessDbClient`, `SessionHandle`, `BranchHandle`, and a strict
 * chunk-boundary-safe SSE parser (`parseSseStream`) targeting the pure-Rust
 * `tofu-harness-db` HTTP/1.1 server (`packages/tofu-harness-db/src/server.rs`).
 *
 * ## Invariants
 * - Zero runtime dependencies and zero `node:*` imports: runs identically on
 *   Node.js 20+, Node.js 22+, Bun, Deno, edge workers, and browsers.
 * - Multi-tenant scope (`X-Tofu-Tenant-Id`, `X-Tofu-Owner-Id`) and optional
 *   bearer auth (`Authorization: Bearer ...`) are attached explicitly per client.
 * - Every non-2xx response throws a typed `HarnessDbError` with `status`,
 *   `code`, and `message`; untrusted or non-JSON error responses never throw
 *   unhandled codec errors.
 * - SSE streaming handles arbitrary chunk splits, multi-byte UTF-8 boundaries,
 *   `\r\n` / `\n` / `\r` line endings, heartbeat comments (`: connected`, `: ping`),
 *   lag notifications, and clean `AbortSignal` teardown without leaking readers.
 */

import {
  DEFAULT_RRF_K,
  HarnessDbError,
  type ArtifactId,
  type ArtifactRef,
  type BranchDiffReport,
  type BranchInfo,
  type BranchMergeReport,
  type BranchName,
  type CertifiedContextDelta,
  type CheckpointId,
  type CheckpointInput,
  type CheckpointRecord,
  type ClientScope,
  type CloudPullReport,
  type CloudPushReport,
  type CloudStoreTarget,
  type CommitEvent,
  type ContextCursor,
  type CreateSessionRequest,
  type ExecutionFrame,
  type FrameCommitReceipt,
  type FrontierRecoveryReport,
  type HarnessDbClientOptions,
  type HarnessErrorCode,
  type HealthResponse,
  type HybridHit,
  type HybridQuery,
  type JsonValue,
  type ListStepsOptions,
  type MaintenanceStats,
  type MemoryId,
  type MemoryRecord,
  type MemoryUpsert,
  type MergeConflictPolicy,
  type PullBranchFromCloudRequest,
  type PutArtifactOptions,
  type Session,
  type SessionId,
  type SqlQueryResult,
  type StepId,
  type StepNode,
  type SubscribeEventsOptions,
} from "./types.js";

export { HarnessDbError };

const HEADER_TENANT_ID = "X-Tofu-Tenant-Id";
const HEADER_OWNER_ID = "X-Tofu-Owner-Id";

interface NormalizedScope {
  readonly tenantId: string;
  readonly ownerId: string;
}

function normalizeScope(scope: ClientScope): NormalizedScope {
  const tenantId = "tenantId" in scope ? scope.tenantId : scope.tenant_id;
  const ownerId = "ownerId" in scope ? scope.ownerId : scope.owner_id;
  if (!tenantId || tenantId.includes("\0")) {
    throw new HarnessDbError(
      400,
      "invalid_argument",
      "scope.tenantId must be a non-empty string without NUL bytes",
    );
  }
  if (!ownerId || ownerId.includes("\0")) {
    throw new HarnessDbError(
      400,
      "invalid_argument",
      "scope.ownerId must be a non-empty string without NUL bytes",
    );
  }
  return { tenantId, ownerId };
}

function encodeSegment(value: string): string {
  return encodeURIComponent(value);
}

const BASE64_ALPHABET =
  "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/**
 * Pure RFC 4648 base64 encoder for arbitrarily large `Uint8Array` payloads.
 * Avoids `Buffer` (runtime-portable) and avoids `String.fromCharCode(...bytes)`
 * stack overflows on multi-megabyte artifacts.
 */
function bytesToBase64(bytes: Uint8Array): string {
  const chunks: string[] = [];
  const len = bytes.length;
  let i = 0;
  let block = "";
  while (i + 2 < len) {
    const b0 = bytes[i++]!;
    const b1 = bytes[i++]!;
    const b2 = bytes[i++]!;
    const triplet = (b0 << 16) | (b1 << 8) | b2;
    block +=
      BASE64_ALPHABET[(triplet >>> 18) & 0x3f]! +
      BASE64_ALPHABET[(triplet >>> 12) & 0x3f]! +
      BASE64_ALPHABET[(triplet >>> 6) & 0x3f]! +
      BASE64_ALPHABET[triplet & 0x3f]!;
    if (block.length >= 16384) {
      chunks.push(block);
      block = "";
    }
  }
  const rem = len - i;
  if (rem === 1) {
    const b0 = bytes[i]!;
    block +=
      BASE64_ALPHABET[(b0 >>> 2) & 0x3f]! +
      BASE64_ALPHABET[(b0 << 4) & 0x3f]! +
      "==";
  } else if (rem === 2) {
    const b0 = bytes[i]!;
    const b1 = bytes[i + 1]!;
    const pair = (b0 << 8) | b1;
    block +=
      BASE64_ALPHABET[(pair >>> 10) & 0x3f]! +
      BASE64_ALPHABET[(pair >>> 4) & 0x3f]! +
      BASE64_ALPHABET[(pair << 2) & 0x3f]! +
      "=";
  }
  if (block.length > 0) {
    chunks.push(block);
  }
  return chunks.join("");
}

function toUint8Array(data: Uint8Array | ArrayBuffer | string): Uint8Array<ArrayBuffer> {
  if (typeof data === "string") {
    return new TextEncoder().encode(data);
  }
  if (data instanceof Uint8Array) {
    if (data.buffer instanceof ArrayBuffer) {
      return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
    }
    const copy = new Uint8Array(data.byteLength);
    copy.set(data);
    return copy;
  }
  return new Uint8Array(data);
}

/** Parsed Server-Sent Event frame emitted by `parseSseStream`. */
export interface SseFrame {
  readonly event: string;
  readonly data: string;
  readonly id?: string;
}

/**
 * Low-level chunk-boundary-safe SSE frame parser over a `ReadableStream<Uint8Array>`.
 *
 * Handles arbitrary TCP/chunk splits (including mid-UTF-8 sequences and split `\r\n`),
 * comment lines (`: connected`, `: ping`), multi-line `data:` payloads, and clean
 * reader cancellation when the caller breaks out or triggers `signal`.
 */
export async function* parseSseStream(
  stream: ReadableStream<Uint8Array>,
  signal?: AbortSignal,
): AsyncGenerator<SseFrame, void, undefined> {
  const reader = stream.getReader();
  const decoder = new TextDecoder("utf-8");

  let buffer = "";
  let eventName = "";
  let eventId: string | undefined;
  let dataLines: string[] = [];
  let skipLeadingLf = false;

  const onAbort = (): void => {
    void reader.cancel().catch(() => {});
  };
  if (signal) {
    if (signal.aborted) {
      await reader.cancel().catch(() => {});
      reader.releaseLock();
      return;
    }
    signal.addEventListener("abort", onAbort, { once: true });
  }

  const flushEvent = (): SseFrame | null => {
    if (dataLines.length === 0) {
      eventName = "";
      eventId = undefined;
      return null;
    }
    const frame: SseFrame = {
      event: eventName || "message",
      data: dataLines.join("\n"),
      ...(eventId !== undefined ? { id: eventId } : {}),
    };
    eventName = "";
    eventId = undefined;
    dataLines = [];
    return frame;
  };

  const processLine = (line: string): SseFrame | null => {
    if (line === "") {
      return flushEvent();
    }
    if (line.startsWith(":")) {
      // SSE comment / heartbeat (e.g. `: connected`, `: ping`)
      return null;
    }
    const colonIdx = line.indexOf(":");
    let field: string;
    let value: string;
    if (colonIdx === -1) {
      field = line;
      value = "";
    } else {
      field = line.slice(0, colonIdx);
      value = line.slice(colonIdx + 1);
      if (value.startsWith(" ")) {
        value = value.slice(1);
      }
    }
    if (field === "event") {
      eventName = value;
    } else if (field === "data") {
      dataLines.push(value);
    } else if (field === "id" && !value.includes("\0")) {
      eventId = value;
    }
    return null;
  };

  try {
    while (true) {
      if (signal?.aborted) {
        return;
      }
      let readResult: ReadableStreamReadResult<Uint8Array>;
      try {
        readResult = await reader.read();
      } catch (err) {
        if (signal?.aborted) {
          return;
        }
        throw err;
      }
      if (readResult.done) {
        break;
      }

      let chunkText = decoder.decode(readResult.value, { stream: true });
      if (skipLeadingLf) {
        skipLeadingLf = false;
        if (chunkText.startsWith("\n")) {
          chunkText = chunkText.slice(1);
        }
      }
      if (chunkText.length === 0) {
        continue;
      }

      buffer += chunkText;
      let start = 0;
      for (let i = 0; i < buffer.length; i++) {
        const ch = buffer.charCodeAt(i);
        if (ch === 10 /* \n */) {
          const line = buffer.slice(start, i);
          start = i + 1;
          const frame = processLine(line);
          if (frame !== null) {
            yield frame;
          }
        } else if (ch === 13 /* \r */) {
          const line = buffer.slice(start, i);
          if (i + 1 < buffer.length) {
            if (buffer.charCodeAt(i + 1) === 10 /* \n */) {
              i++;
            }
            start = i + 1;
          } else {
            // Trailing \r at exact chunk boundary; skip a leading \n on next chunk.
            skipLeadingLf = true;
            start = i + 1;
          }
          const frame = processLine(line);
          if (frame !== null) {
            yield frame;
          }
        }
      }
      buffer = start < buffer.length ? buffer.slice(start) : "";
    }

    // Flush any remaining decoder bytes and trailing buffered line on clean EOF.
    const tail = decoder.decode();
    if (tail.length > 0) {
      buffer += skipLeadingLf && tail.startsWith("\n") ? tail.slice(1) : tail;
    }
    if (buffer.length > 0) {
      const frame = processLine(buffer);
      if (frame !== null) {
        yield frame;
      }
    }
    const finalFrame = flushEvent();
    if (finalFrame !== null) {
      yield finalFrame;
    }
  } finally {
    if (signal) {
      signal.removeEventListener("abort", onAbort);
    }
    await reader.cancel().catch(() => {});
    reader.releaseLock();
  }
}

async function parseErrorResponse(resp: Response): Promise<HarnessDbError> {
  const status = resp.status;
  let rawText = "";
  try {
    rawText = await resp.text();
  } catch {
    return new HarnessDbError(status, "http_error", resp.statusText || `HTTP ${status}`);
  }

  if (rawText.trim().length > 0) {
    try {
      const parsed = JSON.parse(rawText) as unknown;
      if (
        typeof parsed === "object" &&
        parsed !== null &&
        "error" in parsed &&
        typeof (parsed as { error?: unknown }).error === "object" &&
        (parsed as { error?: unknown }).error !== null
      ) {
        const errObj = (parsed as { error: { code?: unknown; message?: unknown } }).error;
        const code: HarnessErrorCode =
          typeof errObj.code === "string" && errObj.code.length > 0
            ? errObj.code
            : "http_error";
        const message =
          typeof errObj.message === "string" && errObj.message.length > 0
            ? errObj.message
            : resp.statusText || `HTTP ${status}`;
        return new HarnessDbError(status, code, message);
      }
    } catch {
      // Fall through to raw text message below.
    }
    return new HarnessDbError(status, "http_error", rawText);
  }
  return new HarnessDbError(status, "http_error", resp.statusText || `HTTP ${status}`);
}

/**
 * Full-featured HTTP/JSON + SSE client for `tofu-harness-db`.
 */
export class HarnessDbClient {
  readonly baseUrl: string;
  private readonly scope: NormalizedScope | undefined;
  private readonly bearerToken: string | undefined;
  private readonly fetchImpl: typeof globalThis.fetch;

  constructor(options: HarnessDbClientOptions) {
    const trimmed = options.baseUrl.trim().replace(/\/+$/, "");
    if (!trimmed) {
      throw new HarnessDbError(400, "invalid_argument", "baseUrl must not be empty");
    }
    this.baseUrl = trimmed;
    this.scope = options.scope ? normalizeScope(options.scope) : undefined;
    this.bearerToken = options.bearerToken;
    const f = options.fetch ?? globalThis.fetch;
    if (typeof f !== "function") {
      throw new HarnessDbError(
        500,
        "internal",
        "No fetch implementation available; pass options.fetch or run on Node.js 20+",
      );
    }
    this.fetchImpl = f;
  }

  /**
   * Returns a new `HarnessDbClient` bound to a different multi-tenant `Scope`,
   * sharing `baseUrl`, `bearerToken`, and `fetch`.
   */
  withScope(scope: ClientScope): HarnessDbClient {
    return new HarnessDbClient({
      baseUrl: this.baseUrl,
      scope,
      bearerToken: this.bearerToken,
      fetch: this.fetchImpl,
    });
  }

  /** Returns an ergonomic handle scoped to `sessionId`. */
  session(sessionId: SessionId): SessionHandle {
    return new SessionHandle(this, sessionId);
  }

  // --------------------------------------------------------------------------
  // Internal HTTP Transport Helpers
  // --------------------------------------------------------------------------

  private buildHeaders(
    extra?: Record<string, string>,
    includeAuthAndScope = true,
  ): Record<string, string> {
    const headers: Record<string, string> = {};
    if (includeAuthAndScope) {
      if (this.bearerToken !== undefined) {
        headers["Authorization"] = `Bearer ${this.bearerToken}`;
      }
      if (this.scope !== undefined) {
        headers[HEADER_TENANT_ID] = this.scope.tenantId;
        headers[HEADER_OWNER_ID] = this.scope.ownerId;
      }
    }
    if (extra) {
      for (const [k, v] of Object.entries(extra)) {
        headers[k] = v;
      }
    }
    return headers;
  }

  private async requestJson<T>(
    method: string,
    path: string,
    options?: {
      body?: unknown;
      signal?: AbortSignal;
      includeAuthAndScope?: boolean;
    },
  ): Promise<T> {
    const hasBody = options?.body !== undefined;
    const headers = this.buildHeaders(
      hasBody ? { "Content-Type": "application/json" } : undefined,
      options?.includeAuthAndScope ?? true,
    );
    const init: RequestInit = {
      method,
      headers,
      ...(hasBody ? { body: JSON.stringify(options.body) } : {}),
      ...(options?.signal ? { signal: options.signal } : {}),
    };
    const resp = await this.fetchImpl(`${this.baseUrl}${path}`, init);
    if (!resp.ok) {
      throw await parseErrorResponse(resp);
    }
    return (await resp.json()) as T;
  }

  // --------------------------------------------------------------------------
  // Health
  // --------------------------------------------------------------------------

  /** Calls `GET /health` (public endpoint; does not require bearer auth). */
  async health(signal?: AbortSignal): Promise<HealthResponse> {
    return this.requestJson<HealthResponse>("GET", "/health", {
      signal,
      includeAuthAndScope: false,
    });
  }

  // --------------------------------------------------------------------------
  // Sessions
  // --------------------------------------------------------------------------

  /** Creates a new session (`POST /v1/sessions`). */
  async createSession(input: CreateSessionRequest = {}): Promise<Session> {
    return this.requestJson<Session>("POST", "/v1/sessions", { body: input });
  }

  /** Lists all sessions in the caller's multi-tenant scope (`GET /v1/sessions`). */
  async listSessions(): Promise<Session[]> {
    const res = await this.requestJson<{ sessions: Session[] }>("GET", "/v1/sessions");
    return res.sessions;
  }

  /** Retrieves a single session by ID (`GET /v1/sessions/:session_id`). */
  async getSession(sessionId: SessionId): Promise<Session> {
    return this.requestJson<Session>("GET", `/v1/sessions/${encodeSegment(sessionId)}`);
  }

  /** Deletes a session and all of its branches (`DELETE /v1/sessions/:session_id`). */
  async deleteSession(sessionId: SessionId): Promise<boolean> {
    const res = await this.requestJson<{ deleted: boolean }>(
      "DELETE",
      `/v1/sessions/${encodeSegment(sessionId)}`,
    );
    return res.deleted;
  }

  // --------------------------------------------------------------------------
  // O(1) COW Branches, Diff & 3-Way Semantic Merge
  // --------------------------------------------------------------------------

  /** Forks a writable COW branch in O(1) (`POST /v1/sessions/:sid/branches/fork`). */
  async forkBranch(
    sessionId: SessionId,
    fromBranch: BranchName,
    newBranch: BranchName,
    metadata: JsonValue = null,
  ): Promise<BranchInfo> {
    return this.requestJson<BranchInfo>(
      "POST",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/fork`,
      {
        body: {
          from_branch: fromBranch,
          new_branch: newBranch,
          metadata,
        },
      },
    );
  }

  /** Lists all writable branches in a session (`GET /v1/sessions/:sid/branches`). */
  async listBranches(sessionId: SessionId): Promise<BranchInfo[]> {
    const res = await this.requestJson<{ branches: BranchInfo[] }>(
      "GET",
      `/v1/sessions/${encodeSegment(sessionId)}/branches`,
    );
    return res.branches;
  }

  /** Retrieves metadata for one branch (`GET /v1/sessions/:sid/branches/:branch`). */
  async getBranch(sessionId: SessionId, branch: BranchName): Promise<BranchInfo> {
    return this.requestJson<BranchInfo>(
      "GET",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}`,
    );
  }

  /** Computes structural + semantic diff between two branches (`POST /v1/sessions/:sid/branches/diff`). */
  async diffBranches(
    sessionId: SessionId,
    baseBranch: BranchName,
    targetBranch: BranchName,
  ): Promise<BranchDiffReport> {
    return this.requestJson<BranchDiffReport>(
      "POST",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/diff`,
      {
        body: {
          base_branch: baseBranch,
          target_branch: targetBranch,
        },
      },
    );
  }

  /** Performs a 3-way structural + semantic merge (`POST /v1/sessions/:sid/branches/merge`). */
  async mergeBranch(
    sessionId: SessionId,
    srcBranch: BranchName,
    dstBranch: BranchName,
    policy: MergeConflictPolicy = "AbortOnConflict",
  ): Promise<BranchMergeReport> {
    return this.requestJson<BranchMergeReport>(
      "POST",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/merge`,
      {
        body: {
          src_branch: srcBranch,
          dst_branch: dstBranch,
          policy,
        },
      },
    );
  }

  /** Deletes a non-default branch with CAS generation fencing (`DELETE /v1/sessions/:sid/branches/:branch`). */
  async deleteBranch(
    sessionId: SessionId,
    branch: BranchName,
    expectedGeneration: number,
  ): Promise<boolean> {
    const params = new URLSearchParams({
      expected_generation: String(expectedGeneration),
    });
    const res = await this.requestJson<{ deleted: boolean }>(
      "DELETE",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}?${params.toString()}`,
    );
    return res.deleted;
  }

  // --------------------------------------------------------------------------
  // Atomic Execution Frames, Steps, Certified Context, Compaction & Recovery
  // --------------------------------------------------------------------------

  /** Commits an atomic `ExecutionFrame` in ONE ACID WAL transaction (`POST .../frames`). */
  async commitFrame(
    sessionId: SessionId,
    branch: BranchName,
    frame: ExecutionFrame,
  ): Promise<FrameCommitReceipt> {
    return this.requestJson<FrameCommitReceipt>(
      "POST",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}/frames`,
      { body: frame },
    );
  }

  /** Lists steps on a branch starting at `fromOrdinal` (`GET .../steps`). */
  async listSteps(
    sessionId: SessionId,
    branch: BranchName,
    options?: ListStepsOptions,
  ): Promise<StepNode[]> {
    const params = new URLSearchParams();
    if (options?.fromOrdinal !== undefined) {
      params.set("from_ordinal", String(options.fromOrdinal));
    }
    if (options?.limit !== undefined) {
      params.set("limit", String(options.limit));
    }
    const qs = params.toString();
    const res = await this.requestJson<{ steps: StepNode[] }>(
      "GET",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}/steps${qs ? `?${qs}` : ""}`,
    );
    return res.steps;
  }

  /** Fetches a single execution step by `stepId` (`GET .../steps/:step_id`). */
  async getStep(
    sessionId: SessionId,
    branch: BranchName,
    stepId: StepId,
  ): Promise<StepNode> {
    return this.requestJson<StepNode>(
      "GET",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}/steps/${encodeSegment(stepId)}`,
    );
  }

  /**
   * Reads certified O(delta) context steps appended after `cursor` (`POST .../context`).
   * Automatically falls back to a full verified rebuild when `cursor` is omitted or invalidated.
   */
  async readContextSince(
    sessionId: SessionId,
    branch: BranchName,
    cursor?: ContextCursor | null,
  ): Promise<CertifiedContextDelta> {
    return this.requestJson<CertifiedContextDelta>(
      "POST",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}/context`,
      { body: { cursor: cursor ?? null } },
    );
  }

  /** Compacts historical steps `0..=upToOrdinal` into a single summary step (`POST .../compact`). */
  async compactHistory(
    sessionId: SessionId,
    branch: BranchName,
    upToOrdinal: number,
    summaryContent: string,
  ): Promise<StepNode> {
    return this.requestJson<StepNode>(
      "POST",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}/compact`,
      {
        body: {
          up_to_ordinal: upToOrdinal,
          summary_content: summaryContent,
        },
      },
    );
  }

  /** Inspects the durable branch frontier for zero-rework crash recovery (`GET .../recover`). */
  async recoverFrontier(
    sessionId: SessionId,
    branch: BranchName,
  ): Promise<FrontierRecoveryReport> {
    return this.requestJson<FrontierRecoveryReport>(
      "GET",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}/recover`,
    );
  }

  // --------------------------------------------------------------------------
  // Branch-Isolated Hybrid Memory (BM25 + HNSW Vector + RRF)
  // --------------------------------------------------------------------------

  /** Atomically upserts a memory document into a branch's isolated BM25+HNSW index (`POST .../memory/upsert`). */
  async upsertMemory(
    sessionId: SessionId,
    branch: BranchName,
    memory: MemoryUpsert,
  ): Promise<MemoryRecord> {
    return this.requestJson<MemoryRecord>(
      "POST",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}/memory/upsert`,
      { body: memory },
    );
  }

  /** Deletes a memory document from a branch's isolated BM25+HNSW index (`DELETE .../memory/:memory_id`). */
  async deleteMemory(
    sessionId: SessionId,
    branch: BranchName,
    memoryId: MemoryId,
  ): Promise<boolean> {
    const res = await this.requestJson<{ deleted: boolean }>(
      "DELETE",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}/memory/${encodeSegment(memoryId)}`,
    );
    return res.deleted;
  }

  /** Queries a branch's isolated BM25 + HNSW hybrid memory index (`POST .../memory/search`). */
  async searchMemory(
    sessionId: SessionId,
    branch: BranchName,
    query: HybridQuery,
  ): Promise<HybridHit[]> {
    // Fill required wire fields matching `tofu_harness_index::HybridQuery` strictly.
    const wireQuery = {
      text: query.text ?? null,
      embedding: query.embedding ?? null,
      namespace: query.namespace ?? null,
      metadata_eq: query.metadata_eq ?? {},
      limit: query.limit ?? 10,
      rrf_k: query.rrf_k ?? DEFAULT_RRF_K,
      temporal_boost: query.temporal_boost ?? null,
    };
    const res = await this.requestJson<{ hits: HybridHit[] }>(
      "POST",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}/memory/search`,
      { body: wireQuery },
    );
    return res.hits;
  }

  // --------------------------------------------------------------------------
  // Durable Checkpoints & Time-Travel Fork
  // --------------------------------------------------------------------------

  /** Creates a durable O(1) pinned checkpoint on a branch (`POST .../checkpoints`). */
  async putCheckpoint(
    sessionId: SessionId,
    branch: BranchName,
    input: CheckpointInput = {},
  ): Promise<CheckpointRecord> {
    return this.requestJson<CheckpointRecord>(
      "POST",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}/checkpoints`,
      { body: input },
    );
  }

  /**
   * Retrieves a specific checkpoint by `checkpointId`, or the latest checkpoint on
   * `branch` when `checkpointId` is omitted (`GET .../checkpoints`).
   */
  async getCheckpoint(
    sessionId: SessionId,
    branch: BranchName,
    checkpointId?: CheckpointId,
  ): Promise<CheckpointRecord | null> {
    if (checkpointId !== undefined) {
      const params = new URLSearchParams({ checkpoint_id: checkpointId });
      const res = await this.requestJson<{ checkpoint: CheckpointRecord | null }>(
        "GET",
        `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}/checkpoints?${params.toString()}`,
      );
      return res.checkpoint;
    }
    const latest = await this.listCheckpoints(sessionId, branch, 1);
    return latest[latest.length - 1] ?? null;
  }

  /** Lists checkpoints on a branch in chronological order (`GET .../checkpoints`). */
  async listCheckpoints(
    sessionId: SessionId,
    branch: BranchName,
    limit?: number,
  ): Promise<CheckpointRecord[]> {
    const params = new URLSearchParams();
    if (limit !== undefined) {
      params.set("limit", String(limit));
    }
    const qs = params.toString();
    const res = await this.requestJson<{ checkpoints: CheckpointRecord[] }>(
      "GET",
      `/v1/sessions/${encodeSegment(sessionId)}/branches/${encodeSegment(branch)}/checkpoints${qs ? `?${qs}` : ""}`,
    );
    return res.checkpoints;
  }

  /** Spawns a new writable COW branch directly from any historical checkpoint in O(1) (`POST .../checkpoints/:cp_id/fork`). */
  async timeTravelFork(
    sessionId: SessionId,
    checkpointId: CheckpointId,
    newBranch: BranchName,
  ): Promise<BranchInfo> {
    return this.requestJson<BranchInfo>(
      "POST",
      `/v1/sessions/${encodeSegment(sessionId)}/checkpoints/${encodeSegment(checkpointId)}/fork`,
      { body: { new_branch: newBranch } },
    );
  }

  // --------------------------------------------------------------------------
  // Content-Addressed Deduplicated Artifacts
  // --------------------------------------------------------------------------

  /**
   * Stores an arbitrary binary or text artifact (`POST /v1/artifacts`).
   *
   * Uses raw binary upload when `metadata` is omitted and `mimeType` is not
   * `application/json`, avoiding base64 overhead on large blobs. Automatically
   * switches to JSON base64 transport when `metadata` is supplied or when storing
   * an `application/json` artifact so server routing stays unambiguous.
   */
  async putArtifact(
    data: Uint8Array | ArrayBuffer | string,
    options?: PutArtifactOptions,
  ): Promise<ArtifactRef> {
    const bytes = toUint8Array(data);
    const mimeType =
      options?.mimeType ??
      (typeof data === "string" ? "text/plain; charset=utf-8" : "application/octet-stream");
    const hasMetadata = options?.metadata !== undefined && options.metadata !== null;
    const isJsonMime = mimeType.toLowerCase().startsWith("application/json");

    if (hasMetadata || isJsonMime) {
      return this.requestJson<ArtifactRef>("POST", "/v1/artifacts", {
        body: {
          data_base64: bytesToBase64(bytes),
          mime_type: mimeType,
          metadata: options?.metadata ?? null,
        },
      });
    }

    const headers = this.buildHeaders({ "Content-Type": mimeType });
    const resp = await this.fetchImpl(`${this.baseUrl}/v1/artifacts`, {
      method: "POST",
      headers,
      body: bytes,
    });
    if (!resp.ok) {
      throw await parseErrorResponse(resp);
    }
    return (await resp.json()) as ArtifactRef;
  }

  /** Downloads the raw bytes of a stored artifact (`GET /v1/artifacts/:artifact_id`). */
  async getArtifact(artifactId: ArtifactId): Promise<Uint8Array> {
    const headers = this.buildHeaders();
    const resp = await this.fetchImpl(
      `${this.baseUrl}/v1/artifacts/${encodeSegment(artifactId)}`,
      { method: "GET", headers },
    );
    if (!resp.ok) {
      throw await parseErrorResponse(resp);
    }
    const buf = await resp.arrayBuffer();
    return new Uint8Array(buf);
  }

  /** Retrieves metadata for a stored artifact without downloading bytes (`GET /v1/artifacts/:artifact_id?meta=true`). */
  async getArtifactRef(artifactId: ArtifactId): Promise<ArtifactRef> {
    return this.requestJson<ArtifactRef>(
      "GET",
      `/v1/artifacts/${encodeSegment(artifactId)}?meta=true`,
    );
  }

  // --------------------------------------------------------------------------
  // Declarative Analytical SQL, Cloud Object-Storage Sync & Maintenance Stats
  // --------------------------------------------------------------------------

  /** Executes a strictly read-only, tenant-scoped analytical SQL query (`POST /v1/sql`). */
  async querySql(sql: string, params: JsonValue[] = []): Promise<SqlQueryResult> {
    return this.requestJson<SqlQueryResult>("POST", "/v1/sql", {
      body: { sql, params },
    });
  }

  /** Incrementally pushes committed reachable blocks & CAS manifest to cloud/local storage (`POST /v1/cloud/push`). */
  async pushCloud(target: CloudStoreTarget): Promise<CloudPushReport> {
    return this.requestJson<CloudPushReport>("POST", "/v1/cloud/push", {
      body: target,
    });
  }

  /** Pulls a remote branch's missing blocks from cloud/local storage and mounts it locally (`POST /v1/cloud/pull-branch`). */
  async pullBranchFromCloud(req: PullBranchFromCloudRequest): Promise<CloudPullReport> {
    return this.requestJson<CloudPullReport>("POST", "/v1/cloud/pull-branch", {
      body: req,
    });
  }

  /** Retrieves cumulative background auto-maintenance counters (`GET /v1/stats/maintenance`). */
  async maintenanceStats(): Promise<MaintenanceStats> {
    return this.requestJson<MaintenanceStats>("GET", "/v1/stats/maintenance");
  }

  // --------------------------------------------------------------------------
  // Real-Time Scoped SSE Commit Stream
  // --------------------------------------------------------------------------

  /**
   * Subscribes to real-time tenant-scoped commit events (`GET /v1/events/stream`).
   *
   * Stops cleanly without throwing when `options.signal` is aborted or when the
   * caller exits the `for await` loop via `break`/`return`.
   */
  subscribeEvents(options?: SubscribeEventsOptions): AsyncIterable<CommitEvent> {
    const client = this;
    return {
      async *[Symbol.asyncIterator](): AsyncGenerator<CommitEvent, void, undefined> {
        const signal = options?.signal;
        if (signal?.aborted) {
          return;
        }
        const params = new URLSearchParams();
        if (options?.sessionId !== undefined) {
          params.set("session_id", options.sessionId);
        }
        if (options?.branch !== undefined) {
          params.set("branch", options.branch);
        }
        const qs = params.toString();
        const url = `${client.baseUrl}/v1/events/stream${qs ? `?${qs}` : ""}`;
        const headers = client.buildHeaders({ Accept: "text/event-stream" });

        let resp: Response;
        try {
          resp = await client.fetchImpl(url, {
            method: "GET",
            headers,
            ...(signal ? { signal } : {}),
          });
        } catch (err) {
          if (signal?.aborted) {
            return;
          }
          throw err;
        }

        if (!resp.ok) {
          throw await parseErrorResponse(resp);
        }
        if (!resp.body) {
          throw new HarnessDbError(500, "internal", "SSE response contained no readable body");
        }

        for await (const frame of parseSseStream(resp.body, signal)) {
          if (frame.event === "lagged") {
            if (options?.onLagged) {
              try {
                const payload = JSON.parse(frame.data) as { skipped?: unknown };
                const skipped = typeof payload.skipped === "number" ? payload.skipped : 0;
                options.onLagged(skipped);
              } catch {
                options.onLagged(0);
              }
            }
            continue;
          }
          if (frame.event === "frame_committed" || frame.event === "message") {
            let parsed: CommitEvent;
            try {
              parsed = JSON.parse(frame.data) as CommitEvent;
            } catch (err) {
              throw new HarnessDbError(
                500,
                "invalid_json",
                `Malformed SSE commit event payload: ${err instanceof Error ? err.message : String(err)}`,
              );
            }
            yield parsed;
          }
        }
      },
    };
  }
}

// ============================================================================
// Ergonomic SessionHandle & BranchHandle Wrappers
// ============================================================================

/** Lightweight ergonomic wrapper scoped to one `SessionId`. */
export class SessionHandle {
  readonly sessionId: SessionId;
  private readonly client: HarnessDbClient;

  constructor(client: HarnessDbClient, sessionId: SessionId) {
    this.client = client;
    this.sessionId = sessionId;
  }

  /** Retrieves this session's metadata. */
  get(): Promise<Session> {
    return this.client.getSession(this.sessionId);
  }

  /** Deletes this session and all of its branches. */
  delete(): Promise<boolean> {
    return this.client.deleteSession(this.sessionId);
  }

  /** Lists all branches in this session. */
  listBranches(): Promise<BranchInfo[]> {
    return this.client.listBranches(this.sessionId);
  }

  /** Returns an ergonomic `BranchHandle` for `branchName` (defaults to `"main"`). */
  branch(branchName: BranchName = "main"): BranchHandle {
    return new BranchHandle(this.client, this.sessionId, branchName);
  }

  /** Forks a writable COW branch in O(1). */
  forkBranch(
    fromBranch: BranchName,
    newBranch: BranchName,
    metadata: JsonValue = null,
  ): Promise<BranchInfo> {
    return this.client.forkBranch(this.sessionId, fromBranch, newBranch, metadata);
  }

  /** Computes structural + semantic diff between two branches in this session. */
  diffBranches(baseBranch: BranchName, targetBranch: BranchName): Promise<BranchDiffReport> {
    return this.client.diffBranches(this.sessionId, baseBranch, targetBranch);
  }

  /** Performs a 3-way semantic merge between two branches in this session. */
  mergeBranch(
    srcBranch: BranchName,
    dstBranch: BranchName,
    policy: MergeConflictPolicy = "AbortOnConflict",
  ): Promise<BranchMergeReport> {
    return this.client.mergeBranch(this.sessionId, srcBranch, dstBranch, policy);
  }

  /** Spawns a new writable branch directly from a historical checkpoint in O(1). */
  timeTravelFork(checkpointId: CheckpointId, newBranch: BranchName): Promise<BranchInfo> {
    return this.client.timeTravelFork(this.sessionId, checkpointId, newBranch);
  }

  /** Subscribes to real-time SSE commit events filtered to this session. */
  subscribeEvents(
    options?: Omit<SubscribeEventsOptions, "sessionId">,
  ): AsyncIterable<CommitEvent> {
    return this.client.subscribeEvents({ ...options, sessionId: this.sessionId });
  }
}

/** Lightweight ergonomic wrapper scoped to one `(SessionId, BranchName)`. */
export class BranchHandle {
  readonly sessionId: SessionId;
  readonly branchName: BranchName;
  private readonly client: HarnessDbClient;

  constructor(client: HarnessDbClient, sessionId: SessionId, branchName: BranchName) {
    this.client = client;
    this.sessionId = sessionId;
    this.branchName = branchName;
  }

  /** Retrieves metadata for this branch. */
  get(): Promise<BranchInfo> {
    return this.client.getBranch(this.sessionId, this.branchName);
  }

  /** Deletes this branch with CAS generation fencing. */
  delete(expectedGeneration: number): Promise<boolean> {
    return this.client.deleteBranch(this.sessionId, this.branchName, expectedGeneration);
  }

  /** Forks a new writable COW branch from this branch in O(1). */
  fork(newBranch: BranchName, metadata: JsonValue = null): Promise<BranchInfo> {
    return this.client.forkBranch(this.sessionId, this.branchName, newBranch, metadata);
  }

  /** Computes structural + semantic diff from this branch (base) to `targetBranch`. */
  diffTo(targetBranch: BranchName): Promise<BranchDiffReport> {
    return this.client.diffBranches(this.sessionId, this.branchName, targetBranch);
  }

  /** Merges this branch (source) into `dstBranch`. */
  mergeInto(
    dstBranch: BranchName,
    policy: MergeConflictPolicy = "AbortOnConflict",
  ): Promise<BranchMergeReport> {
    return this.client.mergeBranch(this.sessionId, this.branchName, dstBranch, policy);
  }

  /** Merges `srcBranch` into this branch (destination). */
  mergeFrom(
    srcBranch: BranchName,
    policy: MergeConflictPolicy = "AbortOnConflict",
  ): Promise<BranchMergeReport> {
    return this.client.mergeBranch(this.sessionId, srcBranch, this.branchName, policy);
  }

  /** Commits an atomic `ExecutionFrame` onto this branch. */
  commitFrame(frame: ExecutionFrame): Promise<FrameCommitReceipt> {
    return this.client.commitFrame(this.sessionId, this.branchName, frame);
  }

  /** Lists steps on this branch. */
  listSteps(options?: ListStepsOptions): Promise<StepNode[]> {
    return this.client.listSteps(this.sessionId, this.branchName, options);
  }

  /** Retrieves a single step by ID from this branch. */
  getStep(stepId: StepId): Promise<StepNode> {
    return this.client.getStep(this.sessionId, this.branchName, stepId);
  }

  /** Reads certified O(delta) context steps appended after `cursor`. */
  readContextSince(cursor?: ContextCursor | null): Promise<CertifiedContextDelta> {
    return this.client.readContextSince(this.sessionId, this.branchName, cursor);
  }

  /** Compacts historical steps `0..=upToOrdinal` into a summary step. */
  compactHistory(upToOrdinal: number, summaryContent: string): Promise<StepNode> {
    return this.client.compactHistory(this.sessionId, this.branchName, upToOrdinal, summaryContent);
  }

  /** Inspects the durable branch frontier for zero-rework crash recovery. */
  recover(): Promise<FrontierRecoveryReport> {
    return this.client.recoverFrontier(this.sessionId, this.branchName);
  }

  /** Alias for `recover()` matching `HarnessDbClient.recoverFrontier`. */
  recoverFrontier(): Promise<FrontierRecoveryReport> {
    return this.client.recoverFrontier(this.sessionId, this.branchName);
  }

  /** Upserts a document into this branch's isolated BM25+HNSW hybrid index. */
  upsertMemory(memory: MemoryUpsert): Promise<MemoryRecord> {
    return this.client.upsertMemory(this.sessionId, this.branchName, memory);
  }

  /** Deletes a document from this branch's isolated BM25+HNSW hybrid index. */
  deleteMemory(memoryId: MemoryId): Promise<boolean> {
    return this.client.deleteMemory(this.sessionId, this.branchName, memoryId);
  }

  /** Queries this branch's isolated BM25+HNSW hybrid memory index. */
  searchMemory(query: HybridQuery): Promise<HybridHit[]> {
    return this.client.searchMemory(this.sessionId, this.branchName, query);
  }

  /** Creates a durable O(1) pinned checkpoint on this branch. */
  putCheckpoint(input?: CheckpointInput): Promise<CheckpointRecord> {
    return this.client.putCheckpoint(this.sessionId, this.branchName, input);
  }

  /** Retrieves a specific checkpoint or the latest checkpoint on this branch. */
  getCheckpoint(checkpointId?: CheckpointId): Promise<CheckpointRecord | null> {
    return this.client.getCheckpoint(this.sessionId, this.branchName, checkpointId);
  }

  /** Lists checkpoints on this branch in chronological order. */
  listCheckpoints(limit?: number): Promise<CheckpointRecord[]> {
    return this.client.listCheckpoints(this.sessionId, this.branchName, limit);
  }

  /** Subscribes to real-time SSE commit events filtered to this session and branch. */
  subscribeEvents(
    options?: Omit<SubscribeEventsOptions, "sessionId" | "branch">,
  ): AsyncIterable<CommitEvent> {
    return this.client.subscribeEvents({
      ...options,
      sessionId: this.sessionId,
      branch: this.branchName,
    });
  }
}
