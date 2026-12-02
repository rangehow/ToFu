/**
 * Real end-to-end integration test suite for `@tofu/harness-db`.
 *
 * Spawns the REAL compiled Rust `tofu-harness-db` binary via `ManagedHarnessServer`
 * and verifies every HTTP route, auth/scope boundary, O(1) COW 16-branch fork,
 * branch-isolated BM25+HNSW hybrid search, diff/merge, checkpoint time-travel,
 * binary/JSON artifacts, real-time SSE streaming, chunk-boundary SSE parsing,
 * and genuine `SIGKILL` crash frontier recovery!
 */

import assert from "node:assert/strict";
import { mkdtempSync, rmSync, existsSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, it } from "node:test";

import {
  HarnessDbClient,
  HarnessDbError,
  ManagedHarnessServer,
  ZERO_DIGEST,
  parseSseStream,
} from "../dist/index.js";

const __dirname = dirname(fileURLToPath(import.meta.url));
const BINARY_PATH = resolve(
  __dirname,
  "../../tofu-harness-db/target/debug/tofu-harness-db",
);

assert.ok(
  existsSync(BINARY_PATH),
  `Compiled Rust binary not found at ${BINARY_PATH}. Run: cargo build --offline --manifest-path packages/tofu-harness-db/Cargo.toml --bin tofu-harness-db`,
);

function withTempDir(prefix, fn) {
  const dir = mkdtempSync(join(tmpdir(), prefix));
  return Promise.resolve()
    .then(() => fn(dir))
    .finally(() => {
      rmSync(dir, { recursive: true, force: true });
    });
}

async function withServer(options, fn) {
  const server = await ManagedHarnessServer.start({
    binaryPath: BINARY_PATH,
    durability: "strict",
    ...options,
  });
  try {
    return await fn(server);
  } finally {
    await server.close();
  }
}

function digestByte(hexByte) {
  return hexByte.repeat(32);
}

describe("@tofu/harness-db live Rust server integration tests", () => {
  it("1. verifies health, bearer auth 401 rejection, explicit scope enforcement, and multi-tenant isolation", async () => {
    await withTempDir("tofu-ts-auth-", async (dataDir) => {
      const token = "super-secret-bearer-token-2026";
      await withServer(
        {
          dataDir,
          bearerToken: token,
          scope: { tenantId: "tenant-alpha", ownerId: "alice" },
        },
        async (server) => {
          // Public /health succeeds without bearer auth
          const unauthClient = new HarnessDbClient({ baseUrl: server.baseUrl });
          const health = await unauthClient.health();
          assert.equal(health.status, "ok");
          assert.equal(typeof health.store_uuid, "string");
          assert.ok(health.store_uuid.length > 0);
          assert.equal(typeof health.current_sequence, "number");

          // Missing bearer token -> 401 unauthorized
          await assert.rejects(
            () => unauthClient.listSessions(),
            (err) =>
              err instanceof HarnessDbError &&
              err.status === 401 &&
              err.code === "unauthorized",
          );

          // Wrong bearer token -> 401 unauthorized
          const wrongTokenClient = new HarnessDbClient({
            baseUrl: server.baseUrl,
            bearerToken: "wrong-token",
            scope: { tenantId: "tenant-alpha", ownerId: "alice" },
          });
          await assert.rejects(
            () => wrongTokenClient.listSessions(),
            (err) =>
              err instanceof HarnessDbError &&
              err.status === 401 &&
              err.code === "unauthorized",
          );

          // Valid bearer token but missing explicit scope headers -> 400 invalid_argument
          const missingScopeClient = new HarnessDbClient({
            baseUrl: server.baseUrl,
            bearerToken: token,
          });
          await assert.rejects(
            () => missingScopeClient.listSessions(),
            (err) =>
              err instanceof HarnessDbError &&
              err.status === 400 &&
              err.code === "invalid_argument",
          );

          // Multi-tenant Scope isolation: Tenant A creates a session; Tenant B cannot see it
          const tenantA = server.client;
          const tenantB = tenantA.withScope({ tenantId: "tenant-beta", ownerId: "bob" });

          const created = await tenantA.createSession({
            session_id: "sess-tenant-a",
            title: "Alpha Private Run",
            metadata: { env: "prod" },
          });
          assert.equal(created.session_id, "sess-tenant-a");
          assert.equal(created.default_branch, "main");
          assert.deepEqual(created.metadata, { env: "prod" });

          const listA = await tenantA.listSessions();
          assert.equal(listA.length, 1);
          assert.equal(listA[0]?.session_id, "sess-tenant-a");

          const listB = await tenantB.listSessions();
          assert.equal(listB.length, 0);

          await assert.rejects(
            () => tenantB.getSession("sess-tenant-a"),
            (err) =>
              err instanceof HarnessDbError &&
              err.status === 404 &&
              err.code === "session_not_found",
          );

          // Delete session in Tenant A
          const deleted = await tenantA.deleteSession("sess-tenant-a");
          assert.equal(deleted, true);
          assert.equal((await tenantA.listSessions()).length, 0);
        },
      );
    });
  });

  it("2. verifies session CRUD, atomic commitFrame, idempotent command_id replay, CAS fencing, compaction & certified O(delta) readContextSince", async () => {
    await withTempDir("tofu-ts-frames-", async (dataDir) => {
      await withServer(
        {
          dataDir,
          scope: { tenantId: "acme", ownerId: "harness-1" },
        },
        async (server) => {
          const client = server.client;

          const session = await client.createSession({
            session_id: "sess-atomic",
            title: "Atomic Frame Verification",
          });
          const fetched = await client.getSession(session.session_id);
          assert.equal(fetched.title, "Atomic Frame Verification");

          const frame1 = {
            command_id: "cmd-turn-1",
            steps: [
              {
                step_id: "step-u1",
                role: "user",
                content: "Run diagnostics on storage engine",
                token_usage: { input_tokens: 120, output_tokens: 0, cached_tokens: 20, cost_micro_usd: 15 },
              },
              {
                step_id: "step-a1",
                role: "assistant",
                content: "Diagnostics completed cleanly.",
                tool_calls: [
                  {
                    call_id: "call-diag-1",
                    tool_name: "check_wal",
                    arguments: { strict: true },
                    args_hash: digestByte("1a"),
                  },
                ],
                token_usage: { input_tokens: 140, output_tokens: 60, cached_tokens: 20, cost_micro_usd: 45 },
              },
            ],
            tool_effects: [
              {
                call_id: "call-diag-1",
                tool_name: "check_wal",
                args_hash: digestByte("1a"),
                state: { kind: "completed", output: { healthy: true, frames: 9 } },
              },
            ],
            memory_upserts: [
              {
                id: "mem-wal",
                namespace: "ops",
                text: "WAL integrity verified with zero torn frames",
                embedding: [0.9, 0.1, 0.0, 0.0],
                metadata: { component: "wal" },
              },
            ],
            kv_puts: { stage: "verified", retries: 0 },
            outbox_events: [
              { event_id: "evt-1", topic: "diagnostics.done", payload: { ok: true } },
            ],
          };

          const receipt1 = await client.commitFrame(session.session_id, "main", frame1);
          assert.equal(receipt1.steps_appended, 2);
          assert.equal(receipt1.tool_effects_recorded, 1);
          assert.equal(receipt1.memories_upserted, 1);
          assert.equal(receipt1.kv_keys_written, 2);
          assert.equal(receipt1.outbox_events_recorded, 1);
          assert.equal(receipt1.first_ordinal, 0);
          assert.equal(receipt1.last_ordinal, 1);
          assert.deepEqual(receipt1.step_ids, ["step-u1", "step-a1"]);

          // Exact idempotent replay returns identical cached receipt with zero step duplication
          const replay1 = await client.commitFrame(session.session_id, "main", frame1);
          assert.deepEqual(replay1, receipt1);
          assert.equal((await client.listSteps(session.session_id, "main")).length, 2);

          // Replaying same command_id with mutated payload fails closed (409 idempotency_conflict)
          await assert.rejects(
            () =>
              client.commitFrame(session.session_id, "main", {
                command_id: "cmd-turn-1",
                steps: [{ role: "user", content: "TAMPERED PAYLOAD" }],
              }),
            (err) =>
              err instanceof HarnessDbError &&
              err.status === 409 &&
              err.code === "idempotency_conflict",
          );

          // CAS branch generation fence fails closed on stale generation (409 generation_mismatch)
          await assert.rejects(
            () =>
              client.commitFrame(session.session_id, "main", {
                expected_branch_generation: receipt1.branch_generation + 99,
                steps: [{ role: "user", content: "Should fail CAS" }],
              }),
            (err) =>
              err instanceof HarnessDbError &&
              err.status === 409 &&
              err.code === "generation_mismatch",
          );

          // Commit 2 more steps with exact CAS generation match
          const receipt2 = await client.commitFrame(session.session_id, "main", {
            command_id: "cmd-turn-2",
            expected_branch_generation: receipt1.branch_generation,
            steps: [
              { step_id: "step-u2", role: "user", content: "Now benchmark compaction" },
              { step_id: "step-a2", role: "assistant", content: "Compaction benchmark complete." },
            ],
          });
          assert.equal(receipt2.first_ordinal, 2);
          assert.equal(receipt2.last_ordinal, 3);

          // Certified O(delta) continuation from receipt1.cursor scans ONLY the 2 new steps!
          const delta = await client.readContextSince(session.session_id, "main", receipt1.cursor);
          assert.equal(delta.full_rebuild, false);
          assert.equal(delta.invalidation_reason, null);
          assert.equal(delta.steps_scanned, 2);
          assert.deepEqual(
            delta.steps.map((s) => s.step_id),
            ["step-u2", "step-a2"],
          );

          // Reading at current tip scans 0 steps!
          const emptyDelta = await client.readContextSince(session.session_id, "main", delta.cursor);
          assert.equal(emptyDelta.full_rebuild, false);
          assert.equal(emptyDelta.steps_scanned, 0);
          assert.equal(emptyDelta.steps.length, 0);

          // listSteps pagination + getStep
          const page = await client.listSteps(session.session_id, "main", {
            fromOrdinal: 2,
            limit: 1,
          });
          assert.equal(page.length, 1);
          assert.equal(page[0]?.step_id, "step-u2");
          const single = await client.getStep(session.session_id, "main", "step-a1");
          assert.equal(single.content, "Diagnostics completed cleanly.");
          assert.equal(single.content_hash.length, 64);
          assert.equal(single.chain_digest.length, 64);

          // Compaction invalidates pre-compaction cursor cleanly -> triggers verified full_rebuild
          const compacted = await client.compactHistory(
            session.session_id,
            "main",
            2,
            "Summary of diagnostics and benchmark prompt",
          );
          assert.equal(compacted.role, "compaction");
          const afterCompact = await client.readContextSince(
            session.session_id,
            "main",
            receipt1.cursor,
          );
          assert.equal(afterCompact.full_rebuild, true);
          assert.ok(afterCompact.invalidation_reason !== null);
        },
      );
    });
  });

  it("3. verifies 16-branch O(1) COW fork, branch-isolated BM25+HNSW hybrid search, diffBranches, 3-way mergeBranch & deleteBranch", async () => {
    await withTempDir("tofu-ts-cow16-", async (dataDir) => {
      await withServer(
        {
          dataDir,
          scope: { tenantId: "acme", ownerId: "planner" },
        },
        async (server) => {
          const client = server.client;
          const session = await client.createSession({ title: "16-Branch Tree Search" });
          const sessHandle = client.session(session.session_id);
          const main = sessHandle.branch("main");

          // Baseline state on main
          await main.commitFrame({
            command_id: "base-0",
            steps: [{ role: "user", content: "Explore 16 optimization strategies in parallel" }],
            memory_upserts: [
              {
                id: "mem-base",
                namespace: "facts",
                text: "Shared baseline query latency is 500 milliseconds",
                embedding: [1.0, 0.0, 0.0, 0.0],
                metadata: { kind: "baseline" },
              },
            ],
            kv_puts: { shared_key: "v0", budget: 100 },
          });

          // Fork 16 writable COW branches in parallel!
          const branchNames = Array.from(
            { length: 16 },
            (_, i) => `exp-${String(i).padStart(2, "0")}`,
          );
          const forkedInfos = await Promise.all(
            branchNames.map((name, i) => main.fork(name, { candidate: i })),
          );
          assert.equal(forkedInfos.length, 16);

          const allBranches = await sessHandle.listBranches();
          assert.equal(allBranches.length, 17);

          // Mutate all 16 branches independently with isolated steps, memories & KV
          await Promise.all(
            branchNames.map((name, i) =>
              sessHandle.branch(name).commitFrame({
                steps: [
                  {
                    role: "assistant",
                    content: `Candidate ${name} tested technique #${i}`,
                  },
                ],
                memory_upserts: [
                  {
                    id: `mem-${name}`,
                    namespace: "facts",
                    text:
                      i === 7
                        ? "Vectorized SIMD bloom-filter join achieves 110ms latency"
                        : `Candidate ${name} heuristic variant ${i} latency ${400 - i}ms`,
                    embedding:
                      i === 7 ? [0.0, 1.0, 0.0, 0.0] : [0.5, 0.0, (i + 1) / 20, 0.5],
                    metadata: { candidate: i, winner: i === 7 },
                  },
                ],
                kv_puts: { [`cand_${i}`]: i, ...(i === 7 ? { selected: "simd-bloom" } : {}) },
              }),
            ),
          );

          // Verify strict branch isolation of BM25+HNSW hybrid search:
          // exp-07 finds mem-exp-07 at rank 1; main & exp-03 MUST NOT see exp-07's memory!
          const winnerBranch = sessHandle.branch("exp-07");
          const winnerHits = await winnerBranch.searchMemory({
            text: "SIMD bloom-filter join",
            embedding: [0.0, 1.0, 0.0, 0.0],
            limit: 5,
          });
          assert.ok(winnerHits.length >= 1);
          assert.equal(winnerHits[0]?.doc_id, "mem-exp-07");

          const mainHitsBefore = await main.searchMemory({
            text: "SIMD bloom-filter join",
            embedding: [0.0, 1.0, 0.0, 0.0],
            limit: 5,
          });
          assert.ok(!mainHitsBefore.some((h) => h.doc_id === "mem-exp-07"));

          const peerHits = await sessHandle.branch("exp-03").searchMemory({
            text: "SIMD bloom-filter join",
            embedding: [0.0, 1.0, 0.0, 0.0],
            limit: 5,
          });
          assert.ok(!peerHits.some((h) => h.doc_id === "mem-exp-07"));

          // Upsert & delete memory directly via branch handle (isolated to exp-02)
          const exp02 = sessHandle.branch("exp-02");
          await exp02.upsertMemory({
            id: "mem-temp",
            namespace: "scratch",
            text: "Temporary scratchpad memory",
          });
          assert.equal(await exp02.deleteMemory("mem-temp"), true);
          assert.equal(await exp02.deleteMemory("mem-temp"), false);

          // Structural + semantic diff between main and exp-07
          const diff = await main.diffTo("exp-07");
          assert.equal(diff.base_branch, "main");
          assert.equal(diff.target_branch, "exp-07");
          assert.equal(diff.steps_added.length, 1);
          assert.equal(diff.memories_added.length, 1);
          assert.equal(diff.memories_added[0]?.id, "mem-exp-07");
          assert.equal(diff.kv_added["selected"], "simd-bloom");
          assert.ok(diff.diff_stats.added > 0);

          // Merge winning branch exp-07 into main cleanly
          const merge = await winnerBranch.mergeInto("main", "AbortOnConflict");
          assert.equal(merge.merged, true);
          assert.equal(merge.conflicts.length, 0);
          assert.equal(merge.steps_merged, 1);
          assert.equal(merge.memories_merged, 1);
          assert.ok(merge.kv_keys_merged >= 1);

          // After merge, main's hybrid search immediately indexes & returns mem-exp-07!
          const mainHitsAfter = await main.searchMemory({
            text: "SIMD bloom-filter join",
            embedding: [0.0, 1.0, 0.0, 0.0],
            limit: 5,
          });
          assert.equal(mainHitsAfter[0]?.doc_id, "mem-exp-07");

          // 3-way conflict detection (AbortOnConflict -> fails with conflict details; SourceWins -> merges)
          await main.commitFrame({ kv_puts: { shared_key: "main-edit" } });
          await sessHandle.branch("exp-01").commitFrame({ kv_puts: { shared_key: "branch-edit" } });

          const conflictReport = await sessHandle.mergeBranch("exp-01", "main", "AbortOnConflict");
          assert.equal(conflictReport.merged, false);
          assert.ok(
            conflictReport.conflicts.some((c) => c.domain === "kv" && c.key === "shared_key"),
          );

          const resolvedReport = await sessHandle.mergeBranch("exp-01", "main", "SourceWins");
          assert.equal(resolvedReport.merged, true);

          // Delete non-default branch with CAS generation fencing; default branch rejects deletion
          const exp00Info = await sessHandle.branch("exp-00").get();
          assert.equal(await sessHandle.branch("exp-00").delete(exp00Info.generation), true);

          const mainInfo = await main.get();
          await assert.rejects(
            () => main.delete(mainInfo.generation),
            (err) =>
              err instanceof HarnessDbError &&
              err.status === 400 &&
              err.code === "cannot_delete_default_branch",
          );
        },
      );
    });
  });

  it("4. verifies checkpoint CRUD, timeTravelFork, and binary + JSON/metadata artifact round-trips", async () => {
    await withTempDir("tofu-ts-cp-art-", async (dataDir) => {
      await withServer(
        {
          dataDir,
          scope: { tenantId: "acme", ownerId: "langgraph-worker" },
        },
        async (server) => {
          const client = server.client;
          const session = await client.createSession({ title: "Checkpoints & Artifacts" });
          const main = client.session(session.session_id).branch("main");

          // Step 0 + checkpoint cp-1
          await main.commitFrame({
            steps: [{ step_id: "s0", role: "user", content: "Plan step 0" }],
          });
          const cp1 = await main.putCheckpoint({
            checkpoint_id: "cp-1",
            namespace: "graph/root",
            state: { node: "plan", iteration: 1 },
            metadata: { tag: "v1" },
          });
          assert.equal(cp1.checkpoint_id, "cp-1");
          assert.equal(cp1.step_ordinal, 0);

          // Steps 1..2 + checkpoint cp-2
          await main.commitFrame({
            steps: [
              { step_id: "s1", role: "assistant", content: "Executed step 1" },
              { step_id: "s2", role: "assistant", content: "Executed step 2" },
            ],
          });
          const cp2 = await main.putCheckpoint({
            checkpoint_id: "cp-2",
            namespace: "graph/root",
            state: { node: "execute", iteration: 2 },
          });
          assert.equal(cp2.parent_checkpoint_id, "cp-1");

          // getCheckpoint by ID, latest (omitted ID), and listCheckpoints
          const got1 = await main.getCheckpoint("cp-1");
          assert.deepEqual(got1?.state, { node: "plan", iteration: 1 });
          const latest = await main.getCheckpoint();
          assert.equal(latest?.checkpoint_id, "cp-2");
          const allCps = await main.listCheckpoints();
          assert.deepEqual(
            allCps.map((c) => c.checkpoint_id),
            ["cp-1", "cp-2"],
          );

          // Time-travel fork directly from cp-1 -> must only have step s0, NOT s1/s2!
          const ttInfo = await client.timeTravelFork(session.session_id, "cp-1", "rewind-v1");
          assert.equal(ttInfo.branch, "rewind-v1");
          const rewindSteps = await client.listSteps(session.session_id, "rewind-v1");
          assert.deepEqual(
            rewindSteps.map((s) => s.step_id),
            ["s0"],
          );

          // Binary artifact containing all 256 byte values (0x00..0xFF repeated)
          const binaryPayload = new Uint8Array(4096);
          for (let i = 0; i < binaryPayload.length; i++) {
            binaryPayload[i] = i & 0xff;
          }
          const binRef = await client.putArtifact(binaryPayload, {
            mimeType: "application/octet-stream",
          });
          assert.equal(binRef.byte_len, binaryPayload.length);
          assert.equal(binRef.mime_type, "application/octet-stream");
          assert.equal(binRef.sha256_hex.length, 64);

          const downloadedBin = await client.getArtifact(binRef.artifact_id);
          assert.deepEqual(downloadedBin, binaryPayload);

          const fetchedBinRef = await client.getArtifactRef(binRef.artifact_id);
          assert.equal(fetchedBinRef.artifact_id, binRef.artifact_id);
          assert.equal(fetchedBinRef.sha256_hex, binRef.sha256_hex);

          // JSON artifact WITH metadata (exercises JSON base64 upload path cleanly)
          const jsonText = JSON.stringify({ trace: "ok", items: [1, 2, 3] });
          const jsonRef = await client.putArtifact(jsonText, {
            mimeType: "application/json",
            metadata: { kind: "tool-trace", step: "s1" },
          });
          assert.deepEqual(jsonRef.metadata, { kind: "tool-trace", step: "s1" });
          assert.equal(jsonRef.mime_type, "application/json");
          const downloadedJson = new TextDecoder().decode(
            await client.getArtifact(jsonRef.artifact_id),
          );
          assert.equal(downloadedJson, jsonText);
        },
      );
    });
  });

  it("5. verifies real-time subscribeEvents SSE stream, multi-tenant event isolation, clean abort, and 1-byte chunk boundary parsing", async () => {
    // 5a. Synthetic 1-byte-chunk SSE parser stress test (UTF-8 multi-byte, split CRLF, comments, lagged)
    const rawSse =
      ": connected\r\n\r\n" +
      ": ping\n\n" +
      "event: lagged\r\ndata: {\"skipped\":4}\r\n\r\n" +
      "event: frame_committed\r\n" +
      "data: {\"msg\":\"你好🚀\"}\r\n\r\n";
    const encoded = new TextEncoder().encode(rawSse);
    const oneByteStream = new ReadableStream({
      start(controller) {
        for (let i = 0; i < encoded.length; i++) {
          controller.enqueue(encoded.subarray(i, i + 1));
        }
        controller.close();
      },
    });
    const parsedFrames = [];
    for await (const frame of parseSseStream(oneByteStream)) {
      parsedFrames.push(frame);
    }
    assert.equal(parsedFrames.length, 2);
    assert.equal(parsedFrames[0]?.event, "lagged");
    assert.equal(parsedFrames[0]?.data, "{\"skipped\":4}");
    assert.equal(parsedFrames[1]?.event, "frame_committed");
    assert.deepEqual(JSON.parse(parsedFrames[1]?.data ?? "{}"), { msg: "你好🚀" });

    // 5b. Live SSE stream against the Rust server
    await withTempDir("tofu-ts-sse-", async (dataDir) => {
      await withServer(
        {
          dataDir,
          scope: { tenantId: "tenant-sse-a", ownerId: "alice" },
        },
        async (server) => {
          const tenantA = server.client;
          const tenantB = tenantA.withScope({ tenantId: "tenant-sse-b", ownerId: "bob" });

          const sessA = await tenantA.createSession({ session_id: "sse-s1", title: "Live SSE" });

          const acA = new AbortController();
          const acB = new AbortController();
          const receivedA = [];
          const receivedB = [];

          const readerA = (async () => {
            for await (const evt of tenantA.subscribeEvents({
              sessionId: sessA.session_id,
              signal: acA.signal,
            })) {
              receivedA.push(evt);
              if (receivedA.length >= 3) {
                acA.abort();
              }
            }
          })();

          const readerB = (async () => {
            for await (const evt of tenantB.subscribeEvents({ signal: acB.signal })) {
              receivedB.push(evt);
            }
          })();

          // Give both SSE subscriptions a brief moment to register on the server broadcast channel
          await new Promise((r) => setTimeout(r, 120));

          // Commit 3 frames on Tenant A
          for (let i = 1; i <= 3; i++) {
            await tenantA.commitFrame(sessA.session_id, "main", {
              command_id: `sse-cmd-${i}`,
              steps: [{ role: "user", content: `Live SSE event #${i} — 你好` }],
            });
          }

          // Await Tenant A receiving all 3 events and cleanly aborting
          let sseTimer;
          try {
            await Promise.race([
              readerA,
              new Promise((_, reject) => {
                sseTimer = setTimeout(
                  () => reject(new Error("Timed out waiting for 3 SSE CommitEvents")),
                  5000,
                );
              }),
            ]);
          } finally {
            clearTimeout(sseTimer);
          }

          // Abort Tenant B and verify ZERO cross-tenant event leakage
          await new Promise((r) => setTimeout(r, 120));
          acB.abort();
          await readerB;

          assert.equal(receivedA.length, 3);
          assert.deepEqual(
            receivedA.map((e) => e.command_id),
            ["sse-cmd-1", "sse-cmd-2", "sse-cmd-3"],
          );
          for (const evt of receivedA) {
            assert.deepEqual(evt.scope, { tenant_id: "tenant-sse-a", owner_id: "alice" });
            assert.equal(evt.session_id, "sse-s1");
            assert.equal(evt.branch, "main");
            assert.equal(evt.step_count, 1);
          }
          assert.equal(receivedB.length, 0, "Tenant B must never receive Tenant A SSE events");
        },
      );
    });
  });

  it("6. survives REAL SIGKILL crash -> restarts on same dataDir -> recoverFrontier returns reusable tools & OutcomeUnknown intent", async () => {
    await withTempDir("tofu-ts-sigkill-", async (dataDir) => {
      const scope = { tenantId: "acme-crash", ownerId: "agent-durable" };

      // Phase 1: Start live Rust server, commit completed work + unresolved tool intent, then SIGKILL!
      const server1 = await ManagedHarnessServer.start({
        dataDir,
        binaryPath: BINARY_PATH,
        durability: "strict",
        scope,
      });
      const pid1 = server1.pid;
      assert.equal(typeof pid1, "number");

      const sess = await server1.client.createSession({
        session_id: "sess-crash-proof",
        title: "SIGKILL Recovery Test",
      });
      const main1 = server1.client.session(sess.session_id).branch("main");

      // Commit completed steps, completed tool call, checkpoint, and outbox event
      await main1.commitFrame({
        command_id: "pre-crash-completed",
        steps: [
          { step_id: "s-user", role: "user", content: "Fetch revenue report and wire payout" },
          { step_id: "s-fetch", role: "assistant", content: "Fetched revenue report cleanly." },
        ],
        tool_effects: [
          {
            call_id: "tool-fetch-report",
            tool_name: "query_warehouse",
            args_hash: digestByte("aa"),
            state: { kind: "completed", output: { total_usd: 125000, rows: 42 } },
            idempotency_key: "warehouse-q4",
          },
        ],
        outbox_events: [
          { event_id: "outbox-audit-1", topic: "audit.report", payload: { rows: 42 } },
        ],
      });
      await main1.putCheckpoint({
        checkpoint_id: "cp-before-payout",
        state: { phase: "awaiting_payout" },
      });

      // Commit pre-execution tool INTENT + failed tool + running step right before crash!
      await main1.commitFrame({
        command_id: "pre-crash-intent",
        steps: [
          {
            step_id: "s-payout-running",
            role: "tool",
            content: "Invoking wire_transfer...",
            status: "running",
          },
        ],
        tool_effects: [
          {
            call_id: "tool-wire-payout",
            tool_name: "wire_transfer",
            args_hash: digestByte("bb"),
            state: { kind: "intent" },
            idempotency_key: "payout-inv-99",
          },
          {
            call_id: "tool-invalid-check",
            tool_name: "validate_iban",
            args_hash: digestByte("cc"),
            state: { kind: "failed", error: "checksum mismatch" },
          },
        ],
      });

      // Deliver genuine OS SIGKILL (non-catchable abrupt process termination!)
      await server1.kill("SIGKILL");
      assert.equal(server1.exited, true);

      // Phase 2: Restart a brand-new Rust server on the EXACT SAME dataDir!
      const server2 = await ManagedHarnessServer.start({
        dataDir,
        binaryPath: BINARY_PATH,
        durability: "strict",
        scope,
      });
      try {
        assert.notEqual(server2.pid, pid1);

        const report = await server2.client
          .session("sess-crash-proof")
          .branch("main")
          .recover();

        assert.equal(report.session_id, "sess-crash-proof");
        assert.equal(report.branch, "main");
        assert.equal(report.total_steps, 3);

        // Completed steps are reusable (zero wasted LLM tokens!)
        assert.deepEqual(
          report.reusable_steps.map((s) => s.step_id),
          ["s-user", "s-fetch"],
        );
        // Interrupted running step surfaced explicitly
        assert.deepEqual(
          report.incomplete_steps.map((s) => s.step_id),
          ["s-payout-running"],
        );

        // Completed tool output is preserved for zero-rework replay!
        const reused = report.completed_tool_calls["tool-fetch-report"];
        assert.ok(reused !== undefined);
        assert.equal(reused.tool_name, "query_warehouse");
        assert.equal(reused.args_hash, digestByte("aa"));
        assert.deepEqual(reused.output, { total_usd: 125000, rows: 42 });
        assert.equal(reused.idempotency_key, "warehouse-q4");

        // Unresolved pre-crash tool intent is explicitly flagged OutcomeUnknown!
        assert.equal(report.unresolved_tool_calls.length, 1);
        const unresolved = report.unresolved_tool_calls[0];
        assert.equal(unresolved?.disposition, "outcome_unknown");
        assert.equal(unresolved?.record.call_id, "tool-wire-payout");
        assert.equal(unresolved?.record.tool_name, "wire_transfer");
        assert.equal(unresolved?.record.args_hash, digestByte("bb"));
        assert.deepEqual(unresolved?.record.state, { kind: "intent" });
        assert.equal(unresolved?.record.idempotency_key, "payout-inv-99");

        // Deterministically failed tool call preserved distinctly
        assert.equal(report.failed_tool_calls.length, 1);
        assert.equal(report.failed_tool_calls[0]?.call_id, "tool-invalid-check");
        assert.deepEqual(report.failed_tool_calls[0]?.state, {
          kind: "failed",
          error: "checksum mismatch",
        });

        // Latest checkpoint & transactional outbox survived SIGKILL intact!
        assert.equal(report.latest_checkpoint?.checkpoint_id, "cp-before-payout");
        assert.deepEqual(report.latest_checkpoint?.state, { phase: "awaiting_payout" });
        assert.equal(report.outbox_events.length, 1);
        assert.equal(report.outbox_events[0]?.event_id, "outbox-audit-1");
      } finally {
        // Explicitly exercise [Symbol.asyncDispose]() teardown!
        await server2[Symbol.asyncDispose]();
        assert.equal(server2.exited, true);
      }
    });
  });

  it("7. verifies analytical SQL (GROUP BY, JOIN, 403 authorizer), cloud push/pull-branch, and maintenanceStats()", async () => {
    await withTempDir("tofu-ts-wave5-", async (rootDir) => {
      const dataDirA = join(rootDir, "pod-a");
      const dataDirB = join(rootDir, "pod-b");
      const cloudStoreDir = join(rootDir, "cloud-local");
      const scopeA = { tenantId: "tenant-ts-sql", ownerId: "analyst" };
      const scopeB = { tenantId: "tenant-ts-other", ownerId: "stranger" };

      await withServer(
        {
          dataDir: dataDirA,
          scope: scopeA,
          autoMaintenance: true,
          quantization: "sq8",
        },
        async (serverA) => {
          const clientA = serverA.client;
          const clientOther = clientA.withScope(scopeB);

          // 1. Seed session, branches, and token-tracked steps
          await clientA.createSession({
            session_id: "sess-sql-1",
            title: "Wave 5 Analytical Session",
          });
          await clientA.commitFrame("sess-sql-1", "main", {
            steps: [
              {
                role: "user",
                content: "Analyze latency",
                token_usage: { input_tokens: 100, output_tokens: 0, cached_tokens: 20, cost_micro_usd: 150 },
              },
              {
                role: "assistant",
                content: "SQ8 cache latency is 0.12ms",
                token_usage: { input_tokens: 80, output_tokens: 160, cached_tokens: 40, cost_micro_usd: 600 },
              },
            ],
            memory_upserts: [
              {
                id: "m-ts-sq8",
                namespace: "bench",
                text: "SQ8 quantization with COW-root hybrid read cache",
                embedding: [0.95, 0.05, 0.0, 0.0],
              },
            ],
          });
          await clientA.forkBranch("sess-sql-1", "main", "exp-sql");
          await clientA.commitFrame("sess-sql-1", "exp-sql", {
            steps: [
              {
                role: "assistant",
                content: "Experimental optimization pass",
                token_usage: { input_tokens: 40, output_tokens: 90, cached_tokens: 10, cost_micro_usd: 250 },
              },
            ],
          });

          // 2. Analytical SQL: JOIN + GROUP BY + positional ? binding
          const sqlRes = await clientA.querySql(
            `SELECT s.title, st.branch, COUNT(*) AS step_cnt, SUM(st.cost_micro_usd) AS cost
             FROM sessions s
             JOIN steps st ON st.session_id = s.session_id
             WHERE st.session_id = ?
             GROUP BY s.title, st.branch
             ORDER BY st.branch ASC`,
            ["sess-sql-1"],
          );
          assert.deepEqual(sqlRes.columns, ["title", "branch", "step_cnt", "cost"]);
          assert.equal(sqlRes.row_count, 2);
          assert.equal(typeof sqlRes.elapsed_us, "number");
          assert.deepEqual(sqlRes.rows, [
            ["Wave 5 Analytical Session", "exp-sql", 3, 1000],
            ["Wave 5 Analytical Session", "main", 2, 750],
          ]);

          // Tenant isolation in SQL
          const otherRes = await clientOther.querySql("SELECT COUNT(*) FROM steps");
          assert.deepEqual(otherRes.rows, [[0]]);

          // 403 sql_authorizer_denied on mutating DDL!
          await assert.rejects(
            () => clientA.querySql("DROP TABLE sessions"),
            (err) =>
              err instanceof HarnessDbError &&
              err.status === 403 &&
              err.code === "sql_authorizer_denied",
          );

          // 3. maintenanceStats() telemetry
          const mstats = await clientA.maintenanceStats();
          assert.equal(typeof mstats.auto_checkpoints, "number");
          assert.equal(typeof mstats.auto_packs, "number");
          assert.equal(typeof mstats.auto_gcs, "number");
          assert.equal(typeof mstats.last_wal_bytes_reclaimed, "number");

          // 4. pushCloud (local object store) + incremental dedup on 2nd push
          const push1 = await clientA.pushCloud({ local_store: cloudStoreDir });
          assert.equal(push1.manifest_generation, 1);
          assert.ok(push1.blocks_uploaded > 0);
          assert.equal(push1.blocks_skipped_dedup, 0);

          const push2 = await clientA.pushCloud({ local_store: cloudStoreDir });
          assert.equal(push2.manifest_generation, 2);
          assert.ok(push2.blocks_skipped_dedup >= push1.blocks_uploaded - 2);

          // 5. pullBranchFromCloud into a second independent Rust server!
          await withServer(
            {
              dataDir: dataDirB,
              scope: scopeA,
            },
            async (serverB) => {
              const pullRep = await serverB.client.pullBranchFromCloud({
                session_id: "sess-sql-1",
                remote_branch: "exp-sql",
                local_branch: "pulled-exp",
                local_store: cloudStoreDir,
              });
              assert.equal(pullRep.branches_hydrated, 1);
              assert.ok(pullRep.blocks_downloaded > 0);

              const pulledSteps = await serverB.client.listSteps("sess-sql-1", "pulled-exp");
              assert.equal(pulledSteps.length, 3);
              assert.equal(pulledSteps[2]?.content, "Experimental optimization pass");

              const pulledHits = await serverB.client.searchMemory("sess-sql-1", "pulled-exp", {
                text: "SQ8 quantization",
                embedding: [1.0, 0.0, 0.0, 0.0],
              });
              assert.equal(pulledHits[0]?.doc_id, "m-ts-sq8");
            },
          );
        },
      );
    });
  });
});
