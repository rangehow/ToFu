/**
 * Runnable quickstart for `@tofu/harness-db`.
 *
 * Demonstrates: session -> atomic commit -> 16-branch O(1) COW fork ->
 * branch-isolated BM25+Vector hybrid search -> structural diff & 3-way merge ->
 * zero-rework crash frontier recovery.
 *
 * Run from `packages/tofu-harness-ts` after building `tofu-harness-db` & `dist/`:
 *   node --experimental-strip-types examples/quickstart.ts
 */

import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { ManagedHarnessServer, ZERO_DIGEST } from "../dist/index.js";

const dataDir = mkdtempSync(join(tmpdir(), "tofu-harness-quickstart-"));
const binaryPath = resolve("../tofu-harness-db/target/debug/tofu-harness-db");

const server = await ManagedHarnessServer.start({
  dataDir,
  binaryPath,
  durability: "strict",
  scope: { tenantId: "acme", ownerId: "agent-ts" },
});

try {
  const session = await server.client.createSession({ title: "Query planner exploration" });
  const main = server.client.session(session.session_id).branch("main");

  // 1. Atomic ExecutionFrame commit (step + completed tool + hybrid memory + KV)
  const receipt = await main.commitFrame({
    command_id: "turn-1",
    steps: [{ role: "user", content: "Optimize TPC-H Q9 latency below 150ms" }],
    tool_effects: [{
      call_id: "bench-baseline",
      tool_name: "run_benchmark",
      args_hash: ZERO_DIGEST,
      state: { kind: "completed", output: { p99_ms: 480 } },
    }],
    memory_upserts: [{
      id: "baseline",
      namespace: "bench",
      text: "Baseline TPC-H Q9 p99 latency is 480ms",
      embedding: [0.9, 0.1, 0.0, 0.0],
    }],
  });

  // 2. O(1) COW fork into 16 parallel exploration branches
  await Promise.all(
    Array.from({ length: 16 }, (_, i) => main.fork(`exp-${String(i).padStart(2, "0")}`)),
  );
  const winner = server.client.session(session.session_id).branch("exp-07");
  await winner.commitFrame({
    steps: [{ role: "assistant", content: "SIMD bloom-filter join achieves 112ms p99" }],
    memory_upserts: [{
      id: "simd-win",
      namespace: "bench",
      text: "Vectorized SIMD bloom-filter join reaches 112ms p99",
      embedding: [0.1, 0.9, 0.0, 0.0],
      metadata: { winner: true },
    }],
    kv_puts: { winning_strategy: "simd-bloom-join" },
  });

  // 3. Branch-isolated BM25+HNSW hybrid search, structural diff, and 3-way merge
  const hits = await winner.searchMemory({ text: "SIMD bloom-filter", embedding: [0.1, 0.9, 0.0, 0.0], limit: 3 });
  const diff = await main.diffTo("exp-07");
  const merge = await winner.mergeInto("main", "AbortOnConflict");
  const delta = await main.readContextSince(receipt.cursor);
  const recovery = await main.recover();

  console.log({
    topHit: hits[0]?.doc_id,
    stepsAddedInDiff: diff.steps_added.length,
    merged: merge.merged,
    certifiedDeltaScanned: delta.steps_scanned,
    reusableTools: Object.keys(recovery.completed_tool_calls),
  });
} finally {
  await server.close();
  rmSync(dataDir, { recursive: true, force: true });
}
