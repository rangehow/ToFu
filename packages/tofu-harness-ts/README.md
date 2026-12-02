# `@tofu/harness-db`

**Zero-dependency TypeScript / Node.js SDK for [`tofu-harness-db`](../tofu-harness-db)** — the standalone pure-Rust Agent Harness Database built for Claude Agent SDK, Vercel AI SDK, Mastra, OpenClaw, LangGraph.js, and custom TypeScript agent harnesses.

- **Zero runtime dependencies** — uses native Fetch, Web Streams (`ReadableStream`), `AbortController`, and `node:child_process` (Node.js 20+ / 22+).
- **100% strict TypeScript** — complete wire-exact interfaces, discriminated unions (`ToolEffectState`), typed `HarnessDbError`, and full `.d.ts` declarations.
- **Multi-tenant by construction** — explicit `Scope` (`X-Tofu-Tenant-Id`, `X-Tofu-Owner-Id`) and constant-time bearer auth on every request and SSE stream.
- **Dual-licensed** under `MIT OR Apache-2.0`.

---

## Core Capabilities

1. **O(1) COW Writable Branches, Structural Diff & 3-Way Semantic Merge** — fork live agent sessions into 16–256+ parallel exploration branches, diff while skipping identical COW B+Tree subtrees, and merge winning branches across steps, KV state, tool ledgers, and hybrid memories.
2. **Atomic `ExecutionFrame` Commits** — persist steps (BLAKE3 Merkle hash chain), tool side-effect ledgers, BM25 + HNSW hybrid memory mutations, structured KV, and transactional outbox events in ONE ACID WAL transaction with idempotent `command_id` receipts and CAS generation fencing.
3. **Certified O(delta) Context Continuation** — resume long-running sessions via cryptographically verified `ContextCursor`s that scan only new delta steps and automatically fall back to a verified full rebuild after compaction or edits.
4. **Zero-Rework Crash Frontier Recovery** — `recoverFrontier()` cleanly separates reusable completed steps and tool outputs from unresolved `intent` / `running` tool calls (`disposition: "outcome_unknown"`).
5. **Branch-Isolated Hybrid Memory, Time-Travel Checkpoints, Content-Addressed Artifacts & Real-Time SSE** — Okapi BM25 + HNSW vector search with Reciprocal Rank Fusion, O(1) pinned checkpoints with `timeTravelFork`, deduplicated binary/JSON artifacts, and scoped `subscribeEvents()` SSE streaming.

---

## Quickstart

```ts
import { ManagedHarnessServer, ZERO_DIGEST } from "@tofu/harness-db";

// Launch a managed local tofu-harness-db server (also supports TypeScript `await using`)
const server = await ManagedHarnessServer.start({
  dataDir: "./my-agent-db",
  durability: "strict",
  scope: { tenantId: "acme", ownerId: "agent-1" },
});

try {
  const session = await server.client.createSession({ title: "Query optimizer" });
  const main = server.client.session(session.session_id).branch("main");

  // Atomic execution frame: step + tool effect + hybrid memory + KV
  const receipt = await main.commitFrame({
    command_id: "turn-1",
    steps: [{ role: "user", content: "Optimize TPC-H Q9 below 150ms" }],
    tool_effects: [
      {
        call_id: "bench-0",
        tool_name: "run_benchmark",
        args_hash: ZERO_DIGEST,
        state: { kind: "completed", output: { p99_ms: 480 } },
      },
    ],
    memory_upserts: [
      {
        id: "baseline",
        namespace: "bench",
        text: "Baseline TPC-H Q9 p99 latency is 480ms",
        embedding: [0.9, 0.1, 0.0, 0.0],
      },
    ],
  });

  // Fork 16 isolated exploration branches in O(1)
  await Promise.all(
    Array.from({ length: 16 }, (_, i) => main.fork(`exp-${String(i).padStart(2, "0")}`)),
  );

  const winner = server.client.session(session.session_id).branch("exp-07");
  await winner.commitFrame({
    steps: [{ role: "assistant", content: "SIMD bloom-filter join achieves 112ms p99" }],
    memory_upserts: [
      {
        id: "simd-win",
        namespace: "bench",
        text: "Vectorized SIMD bloom-filter join reaches 112ms p99",
        embedding: [0.1, 0.9, 0.0, 0.0],
      },
    ],
  });

  // Branch-isolated BM25 + HNSW hybrid search
  const hits = await winner.searchMemory({
    text: "SIMD bloom-filter",
    embedding: [0.1, 0.9, 0.0, 0.0],
    limit: 5,
  });

  // Diff, 3-way merge into main, and certified O(delta) continuation
  const diff = await main.diffTo("exp-07");
  const merge = await winner.mergeInto("main", "AbortOnConflict");
  const delta = await main.readContextSince(receipt.cursor);
  const recovery = await main.recover();
} finally {
  await server.close();
}
```

---

## Connecting to an Existing Server & Real-Time SSE

```ts
import { HarnessDbClient } from "@tofu/harness-db";

const client = new HarnessDbClient({
  baseUrl: "http://127.0.0.1:7432",
  bearerToken: process.env.TOFU_HARNESS_TOKEN, // passed explicitly by your app
  scope: { tenantId: "acme", ownerId: "agent-1" },
});

const ac = new AbortController();
for await (const event of client.subscribeEvents({ signal: ac.signal })) {
  console.log(event.session_id, event.branch, event.branch_generation, event.step_count);
}
```

Use `client.withScope({ tenantId, ownerId })` to share a connection across multi-tenant requests with strict isolation.

---

## API Surface

| Domain | `HarnessDbClient` Methods | `BranchHandle` Shorthands |
|---|---|---|
| **Health** | `health()` | — |
| **Sessions** | `createSession`, `listSessions`, `getSession`, `deleteSession`, `session(id)` | `SessionHandle`: `.get()`, `.delete()`, `.listBranches()`, `.branch(name)` |
| **COW Branches** | `forkBranch`, `listBranches`, `getBranch`, `diffBranches`, `mergeBranch`, `deleteBranch` | `.fork()`, `.get()`, `.delete()`, `.diffTo()`, `.mergeInto()`, `.mergeFrom()` |
| **Execution & Context** | `commitFrame`, `listSteps`, `getStep`, `readContextSince`, `compactHistory`, `recoverFrontier` | `.commitFrame()`, `.listSteps()`, `.getStep()`, `.readContextSince()`, `.compactHistory()`, `.recover()` |
| **Hybrid Memory** | `upsertMemory`, `deleteMemory`, `searchMemory` | `.upsertMemory()`, `.deleteMemory()`, `.searchMemory()` |
| **Checkpoints** | `putCheckpoint`, `getCheckpoint`, `listCheckpoints`, `timeTravelFork` | `.putCheckpoint()`, `.getCheckpoint()`, `.listCheckpoints()` |
| **Artifacts** | `putArtifact`, `getArtifact`, `getArtifactRef` | — |
| **Real-Time Events** | `subscribeEvents(options?)` | `.subscribeEvents(options?)` |
| **Process Lifecycle** | `ManagedHarnessServer.start(options)` -> `.client`, `.clientFor(scope)`, `.kill()`, `.close()`, `[Symbol.asyncDispose]()` | — |

---

## Building & Testing Locally

```bash
# 1. Build the Rust tofu-harness-db server binary
cargo build --offline --manifest-path packages/tofu-harness-db/Cargo.toml --bin tofu-harness-db

# 2. Typecheck & compile TypeScript to dist/ (ESM + .d.ts)
cd packages/tofu-harness-ts
npm run typecheck
npm run build

# 3. Run full end-to-end integration tests (including live SIGKILL crash recovery)
node --test tests/integration.test.mjs

# 4. Run the quickstart example (Node 22.6+)
node --experimental-strip-types examples/quickstart.ts
```

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option.
