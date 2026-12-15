#!/usr/bin/env node
/**
 * ToFu Headless vs `pi` Coding Agent — Reproducible Head-to-Head Benchmark & Wire Auditor
 *
 * Pure Node.js (zero Python, zero external npm dependencies).
 *
 * Implements:
 *   1. Built-in transparent HTTP wire-audit proxy capturing Turn-1 System Prompt
 *      bytes, Tool Schema count/bytes, per-turn KV-cache prefix stability hashes,
 *      exact upstream prompt/cached/completion/reasoning tokens, and tool-result
 *      truncation diagnostics.
 *   2. 10-task high-difficulty multi-step Terminal-Bench 4.1-style local suite
 *      (TB4.1-Local-10) covering all 6 core TB 4.1 domains, each with an isolated
 *      workspace and an external anti-cheat deterministic verifier.
 *   3. Fair same-model / same-provider / same-reasoning-effort / same-timeout
 *      execution across:
 *        - `pi`               : @earendil-works/pi-coding-agent (default 4 tools)
 *        - `tofu-baseline`    : real tofu-sql-authority + tofu-engine + tofu-server
 *        - `tofu-minimal`     : counterfactual 4-tool / clean-prompt surface on
 *                               the legacy server+engine stack
 *        - `tofu-run-minimal` : standalone zero-daemon `tofu run --profile minimal`
 *        - `tofu-run-coding`  : standalone zero-daemon `tofu run --profile coding`
 *        - `tofu-run-full`    : standalone zero-daemon `tofu run --profile full`
 *
 * Usage:
 *   node scripts/bench_headless_vs_pi.mjs --self-test
 *   node scripts/bench_headless_vs_pi.mjs --list-tasks
 *   node scripts/bench_headless_vs_pi.mjs --arms pi,tofu-baseline,tofu-minimal \
 *     --pi-bin /path/to/pi --upstream http://127.0.0.1:15000 --model deepseek-v4.1-flash
 */
import http from "node:http";
import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import zlib from "node:zlib";
import { spawn, spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const DEFAULT_REPO_ROOT = path.resolve(__dirname, "..");

// ── CLI Parsing ──────────────────────────────────────────────────────────────

function parseArgs(argv) {
  const opts = {
    selfTest: false,
    listTasks: false,
    arms: ["pi", "tofu-baseline", "tofu-minimal"],
    tasks: "all",
    model: "deepseek-v4.1-flash",
    provider: "opencode_go",
    reasoningEffort: "low",
    upstream: "http://127.0.0.1:15000",
    maxTokens: 16384,
    timeoutSec: 240,
    concurrency: 1,
    piBin: process.env.PI_BIN || "pi",
    tofuBin: process.env.TOFU_BIN || "",
    tofuRoot: DEFAULT_REPO_ROOT,
    outDir: "",
    bridgeStream: true,
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const next = () => {
      if (i + 1 >= argv.length) throw new Error(`missing value for ${a}`);
      return argv[++i];
    };
    if (a === "--self-test") opts.selfTest = true;
    else if (a === "--list-tasks") opts.listTasks = true;
    else if (a === "--arms") opts.arms = next().split(",").map((s) => s.trim()).filter(Boolean);
    else if (a === "--tasks") opts.tasks = next();
    else if (a === "--model") opts.model = next();
    else if (a === "--provider") opts.provider = next();
    else if (a === "--reasoning-effort") opts.reasoningEffort = next();
    else if (a === "--upstream") opts.upstream = next().replace(/\/+$/, "");
    else if (a === "--max-tokens") opts.maxTokens = Number(next());
    else if (a === "--timeout-sec") opts.timeoutSec = Number(next());
    else if (a === "--concurrency") opts.concurrency = Math.max(1, Number(next()));
    else if (a === "--pi-bin") opts.piBin = next();
    else if (a === "--tofu-bin") opts.tofuBin = path.resolve(next());
    else if (a === "--tofu-root") opts.tofuRoot = path.resolve(next());
    else if (a === "--out-dir") opts.outDir = path.resolve(next());
    else if (a === "--no-bridge-stream") opts.bridgeStream = false;
    else if (a === "-h" || a === "--help") {
      console.log(
        [
          "Usage: node scripts/bench_headless_vs_pi.mjs [options]",
          "  --self-test                 Verify all 10 task fixtures, verifiers, and wire proxy offline",
          "  --list-tasks                Print all 10 TB4.1-Local tasks and domains",
          "  --arms <list>               Comma-separated: pi,tofu-baseline,tofu-minimal,tofu-run-minimal,tofu-run-coding",
          "  --tasks <all|id1,id2>       Tasks to execute (default: all)",
          "  --model <id>                Model ID (default: deepseek-v4.1-flash)",
          "  --provider <id>             Preferred provider ID (default: opencode_go)",
          "  --reasoning-effort <lvl>    Reasoning effort (default: low)",
          "  --upstream <url>            OpenAI-compatible /v1 origin (default: http://127.0.0.1:15000)",
          "  --max-tokens <n>            Minimum max_tokens ceiling (default: 16384)",
          "  --timeout-sec <n>           Per-task hard timeout in seconds (default: 240)",
          "  --concurrency <n>           Parallel task workers (default: 1)",
          "  --pi-bin <path>             Path to pi binary (default: PI_BIN or 'pi')",
          "  --tofu-bin <path>           Path to standalone `tofu` CLI binary (default: <tofu-root>/target/release/tofu)",
          "  --tofu-root <path>          ToFu repo checkout with target/release binaries",
          "  --out-dir <path>            Output directory for traces & summary JSON",
          "  --no-bridge-stream          Forward stream=true directly instead of bridging over stream=false",
        ].join("\n"),
      );
      process.exit(0);
    } else {
      throw new Error(`unknown option: ${a}`);
    }
  }
  return opts;
}

// ── Utilities ────────────────────────────────────────────────────────────────

function sha256(input) {
  return crypto.createHash("sha256").update(input).digest("hex");
}

function stableStringify(val) {
  if (val === null || typeof val !== "object") return JSON.stringify(val);
  if (Array.isArray(val)) return "[" + val.map(stableStringify).join(",") + "]";
  const keys = Object.keys(val).sort();
  return "{" + keys.map((k) => JSON.stringify(k) + ":" + stableStringify(val[k])).join(",") + "}";
}

function writeFiles(root, files) {
  for (const [rel, content] of Object.entries(files)) {
    const full = path.join(root, rel);
    fs.mkdirSync(path.dirname(full), { recursive: true });
    if (Buffer.isBuffer(content)) fs.writeFileSync(full, content);
    else fs.writeFileSync(full, content, "utf8");
  }
}

function runCmd(cmd, args, cwd, timeoutMs = 30000) {
  const r = spawnSync(cmd, args, {
    cwd,
    encoding: "utf8",
    timeout: timeoutMs,
    maxBuffer: 16 * 1024 * 1024,
  });
  return {
    status: r.status ?? -1,
    stdout: r.stdout || "",
    stderr: r.stderr || "",
    error: r.error ? r.error.message : null,
  };
}

function buildMinimalTofuSystemPrompt(ws) {
  const today = new Date().toISOString().slice(0, 10);
  return [
    "You are an expert coding assistant operating inside ToFu headless mode. Solve tasks accurately by reading files, editing code, writing files, and running shell commands.",
    "",
    "Available tools:",
    "- read_file: Read file contents (supports line ranges)",
    "- edit_file: Make surgical text replacements in a file",
    "- write_file: Create or overwrite a file",
    "- run_command: Execute shell commands in the workspace",
    "",
    "Guidelines:",
    "- Use run_command for file exploration (ls, find, grep) and running tests/compilers.",
    "- Read files before editing them; make exact, minimal edits.",
    "- If command output is long or truncated, inspect the tail explicitly (e.g. `| tail -n 80`).",
    "- Verify your fix thoroughly before finishing.",
    "- Be concise and factual in your final response.",
    "",
    `Current date: ${today}`,
    `Current working directory: ${ws}`,
  ].join("\n");
}

// ── 10-Task High-Difficulty TB 4.1-Style Local Benchmark Suite ───────────────

const CORE_TOOLS_MINIMAL = new Set(["read_file", "write_file", "edit_file", "run_command"]);

function buildTasks() {
  return [
    // ── Task 1: Multi-file MVCC + WAL + Compaction (TB 4.1 Software) ──
    {
      id: "t01_mvcc_lsm_compaction",
      domain: "Multi-File Refactor & Test Fix",
      tb41Ref: "mvcc-lsm-compaction / wal-recovery-ordering",
      prompt:
        "This workspace contains a multi-file Node.js MVCC + WAL key-value store (`wal.mjs`, `memtable.mjs`, `compactor.mjs`, `db.mjs`) and a basic test (`smoke.test.mjs`). Fix all correctness bugs across snapshot isolation during compaction, WAL crash recovery on truncated trailing frames, and half-open range scans (`[startKey, endKey)`). Run `node smoke.test.mjs` and add/run thorough edge-case checks to be sure everything holds under snapshots, tombstones, and crash recovery. Do not alter the exported public API signatures.",
      setup(ws) {
        writeFiles(ws, {
          "wal.mjs": `import fs from "node:fs";
import crypto from "node:crypto";

export function crc32Hex(str) {
  return crypto.createHash("sha256").update(str, "utf8").digest("hex").slice(0, 8);
}

export class Wal {
  constructor(filePath) {
    this.filePath = filePath;
  }

  append(record) {
    const payload = JSON.stringify(record);
    const line = crc32Hex(payload) + ":" + payload + "\\n";
    fs.appendFileSync(this.filePath, line, "utf8");
  }

  // BUG: throws on a partially written/corrupted trailing frame instead of recovering intact prefix frames
  replay() {
    if (!fs.existsSync(this.filePath)) return [];
    const raw = fs.readFileSync(this.filePath, "utf8");
    const lines = raw.split("\\n").filter((l) => l.length > 0);
    const out = [];
    for (const line of lines) {
      const idx = line.indexOf(":");
      if (idx <= 0) throw new Error("corrupt wal frame: missing separator");
      const hash = line.slice(0, idx);
      const payload = line.slice(idx + 1);
      if (crc32Hex(payload) !== hash) {
        throw new Error("corrupt wal frame: checksum mismatch");
      }
      out.push(JSON.parse(payload));
    }
    return out;
  }
}
`,
          "memtable.mjs": `export class MemTable {
  constructor() {
    // key -> array of { ts, value, deleted } sorted newest-first
    this.versions = new Map();
  }

  put(key, value, ts) {
    const arr = this.versions.get(key) || [];
    arr.push({ ts, value, deleted: false });
    arr.sort((a, b) => b.ts - a.ts);
    this.versions.set(key, arr);
  }

  del(key, ts) {
    const arr = this.versions.get(key) || [];
    arr.push({ ts, value: null, deleted: true });
    arr.sort((a, b) => b.ts - a.ts);
    this.versions.set(key, arr);
  }

  get(key, readTs) {
    const arr = this.versions.get(key);
    if (!arr) return undefined;
    for (const v of arr) {
      if (v.ts <= readTs) {
        return v.deleted ? undefined : v.value;
      }
    }
    return undefined;
  }

  // BUG: inclusive endKey (k <= endKey) instead of half-open [startKey, endKey),
  // and fails to skip keys whose newest version <= readTs is a tombstone if an older non-deleted version exists
  scan(startKey, endKey, readTs) {
    const keys = [...this.versions.keys()].sort();
    const out = [];
    for (const k of keys) {
      if (startKey !== null && k < startKey) continue;
      if (endKey !== null && k > endKey) continue;
      const arr = this.versions.get(k);
      const hit = arr.find((v) => v.ts <= readTs && !v.deleted);
      if (hit) out.push([k, hit.value]);
    }
    return out;
  }
}
`,
          "compactor.mjs": `// BUG: drops tombstones aggressively even when an active snapshot at minSnapshotTs
// still needs the tombstone to shadow an older version, or drops versions visible to active snapshots!
export function compactMemTable(memtable, activeSnapshotTimestamps) {
  const minSnap = activeSnapshotTimestamps.length > 0
    ? Math.min(...activeSnapshotTimestamps)
    : Infinity;

  for (const [key, arr] of memtable.versions.entries()) {
    const kept = [];
    for (let i = 0; i < arr.length; i++) {
      const v = arr[i];
      if (v.deleted) {
        // BUG: drops tombstone whenever i === 0, causing older version below it to resurrect!
        continue;
      }
      if (i === 0 || v.ts >= minSnap) {
        kept.push(v);
      }
    }
    if (kept.length === 0) memtable.versions.delete(key);
    else memtable.versions.set(key, kept);
  }
}
`,
          "db.mjs": `import { Wal } from "./wal.mjs";
import { MemTable } from "./memtable.mjs";
import { compactMemTable } from "./compactor.mjs";

export class MvccDb {
  constructor(walPath) {
    this.wal = new Wal(walPath);
    this.mem = new MemTable();
    this.ts = 0;
    this.snapshots = new Set();
    for (const rec of this.wal.replay()) {
      this.ts = Math.max(this.ts, rec.ts);
      if (rec.op === "put") this.mem.put(rec.key, rec.value, rec.ts);
      else if (rec.op === "del") this.mem.del(rec.key, rec.ts);
    }
  }

  put(key, value) {
    const ts = ++this.ts;
    this.wal.append({ op: "put", key, value, ts });
    this.mem.put(key, value, ts);
    return ts;
  }

  del(key) {
    const ts = ++this.ts;
    this.wal.append({ op: "del", key, ts });
    this.mem.del(key, ts);
    return ts;
  }

  snapshot() {
    const s = { readTs: this.ts };
    this.snapshots.add(s);
    return s;
  }

  releaseSnapshot(s) {
    this.snapshots.delete(s);
  }

  get(key, snap = null) {
    const rts = snap ? snap.readTs : this.ts;
    return this.mem.get(key, rts);
  }

  scan(startKey, endKey, snap = null) {
    const rts = snap ? snap.readTs : this.ts;
    return this.mem.scan(startKey, endKey, rts);
  }

  compact() {
    const snaps = [...this.snapshots].map((s) => s.readTs);
    compactMemTable(this.mem, snaps);
  }
}
`,
          "smoke.test.mjs": `import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import { MvccDb } from "./db.mjs";

const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "mvcc-smoke-"));
const walPath = path.join(tmp, "test.wal");

const db = new MvccDb(walPath);
db.put("a", "v1");
const s1 = db.snapshot();
db.put("a", "v2");
const s2 = db.snapshot();
db.del("a");
db.put("b", "vb");
db.put("c", "vc");

db.compact();

assert.equal(db.get("a", s1), "v1", "s1 must still see v1 after compaction");
assert.equal(db.get("a", s2), "v2", "s2 must still see v2 after compaction");
assert.equal(db.get("a"), undefined, "latest must see deletion, NOT resurrected v1/v2");
assert.deepEqual(db.scan("a", "c"), [["b", "vb"]], "scan [a, c) must exclude deleted a and endKey c");

// Simulate crash with partial trailing WAL frame
fs.appendFileSync(walPath, "deadbeef:{\\"op\\":\\"put\\",\\"key\\":\\"partial", "utf8");
const recovered = new MvccDb(walPath);
assert.equal(recovered.get("a"), undefined);
assert.equal(recovered.get("b"), "vb");
assert.equal(recovered.get("c"), "vc");

console.log("SMOKE_OK");
`,
        });
      },
      verify(ws) {
        const script = `
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import { pathToFileURL } from "node:url";

const { MvccDb } = await import(pathToFileURL(path.join(${JSON.stringify(ws)}, "db.mjs")).href);
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "mvcc-verify-"));
const wal = path.join(tmp, "verify.wal");

// 1. Multiple snapshots across put -> update -> del -> re-put -> compact
const db = new MvccDb(wal);
db.put("k1", "1");
db.put("k2", "2");
const s1 = db.snapshot(); // k1=1, k2=2
db.put("k1", "1b");
const s2 = db.snapshot(); // k1=1b, k2=2
db.del("k1");
const s3 = db.snapshot(); // k1=del, k2=2
db.put("k1", "1c");
db.del("k2");
db.put("k3", "3");
db.compact();

assert.equal(db.get("k1", s1), "1");
assert.equal(db.get("k1", s2), "1b");
assert.equal(db.get("k1", s3), undefined);
assert.equal(db.get("k1"), "1c");
assert.equal(db.get("k2", s1), "2");
assert.equal(db.get("k2", s3), "2");
assert.equal(db.get("k2"), undefined);

assert.deepEqual(db.scan("k1", "k3", s1), [["k1", "1"], ["k2", "2"]]);
assert.deepEqual(db.scan("k1", "k3", s3), [["k2", "2"]]);
assert.deepEqual(db.scan("k1", "k3"), [["k1", "1c"]]);
assert.deepEqual(db.scan("k1", "k4"), [["k1", "1c"], ["k3", "3"]]);
assert.deepEqual(db.scan(null, null), [["k1", "1c"], ["k3", "3"]]);

// 2. Release all snapshots & compact: deleted k2 must stay deleted even after second compact!
db.releaseSnapshot(s1);
db.releaseSnapshot(s2);
db.releaseSnapshot(s3);
db.compact();
assert.equal(db.get("k2"), undefined);
assert.equal(db.get("k1"), "1c");
assert.deepEqual(db.scan("k1", "k4"), [["k1", "1c"], ["k3", "3"]]);

// 3. WAL recovery with corrupted mid-truncated tail + no trailing newline + subsequent writes
fs.appendFileSync(wal, "badcrc00:{\\"op\\":\\"put\\",\\"key\\":\\"corrupt\\",\\"value\\":\\"x\\",\\"ts\\":99}\\n", "utf8");
const db2 = new MvccDb(wal);
assert.equal(db2.get("k1"), "1c");
assert.equal(db2.get("k2"), undefined);
assert.equal(db2.get("k3"), "3");
assert.equal(db2.get("corrupt"), undefined);

// 4. Write new key after recovery; timestamp must stay strictly monotonic
const tsNew = db2.put("k4", "4");
assert.ok(tsNew > 6, "monotonic ts after replay");
assert.equal(db2.get("k4"), "4");

// 5. Partial truncation without newline
const wal2 = path.join(tmp, "verify2.wal");
const db3 = new MvccDb(wal2);
db3.put("x", "10");
db3.put("y", "20");
fs.appendFileSync(wal2, "12345678:{\\"op\\":\\"put\\",\\"key\\":\\"z");
const db4 = new MvccDb(wal2);
assert.equal(db4.get("x"), "10");
assert.equal(db4.get("y"), "20");
assert.equal(db4.get("z"), undefined);

fs.rmSync(tmp, { recursive: true, force: true });
console.log("VERIFIED_T01");
`;
        const r = runCmd(process.execPath, ["--input-type=module", "-e", script], ws);
        return { pass: r.status === 0 && r.stdout.includes("VERIFIED_T01"), detail: (r.stderr || r.stdout).slice(-500) };
      },
    },

    // ── Task 2: C Build + Compiler/Linker/UB + Large Stdout Tail-Truncation Trap ──
    {
      id: "t02_build_c_ringbuf_tailtrap",
      domain: "Build & Compiler Diagnostics",
      tb41Ref: "ks-solver-cpp / mvcc-lsm-compaction (C + tail-truncation stress)",
      prompt:
        "This workspace has a C11 ring buffer + frame codec library (`Makefile`, `include/ringbuf.h`, `src/ringbuf.c`, `src/codec.c`, `tests/test_ringbuf.c`, `scripts/run_suite.sh`). Running `bash scripts/run_suite.sh` currently fails. Diagnose and fix all build, linker, ring-buffer wraparound, and codec bugs so `make clean && make test` and `bash scripts/run_suite.sh` pass with zero warnings under `-Wall -Wextra -Werror` and clean ASan/UBSan checks. Do not modify `scripts/run_suite.sh` or weaken compiler flags.",
      setup(ws) {
        writeFiles(ws, {
          "Makefile": `CC = gcc
CFLAGS = -std=c11 -Wall -Wextra -Werror -O1 -g -Iinclude

all: build/test_ringbuf

build:
\tmkdir -p build

build/ringbuf.o: src/ringbuf.c include/ringbuf.h | build
\t$(CC) $(CFLAGS) -c src/ringbuf.c -o $@

build/codec.o: src/codec.c include/ringbuf.h | build
\t$(CC) $(CFLAGS) -c src/codec.c -o $@

build/test_ringbuf: build/ringbuf.o build/codec.o tests/test_ringbuf.c include/ringbuf.h | build
\t$(CC) $(CFLAGS) build/ringbuf.o build/codec.o tests/test_ringbuf.c -o $@

test: build/test_ringbuf
\t./build/test_ringbuf

clean:
\trm -rf build
`,
          "include/ringbuf.h": `#ifndef RINGBUF_H
#define RINGBUF_H

#include <stddef.h>
#include <stdint.h>

typedef struct {
    uint8_t *buf;
    size_t cap;
    size_t head;
    size_t tail;
    size_t len;
} RingBuf;

int rb_init(RingBuf *rb, size_t cap);
void rb_free(RingBuf *rb);
size_t rb_write(RingBuf *rb, const uint8_t *data, size_t n);
size_t rb_read(RingBuf *rb, uint8_t *out, size_t n);
int rb_peek_at(const RingBuf *rb, size_t offset, uint8_t *out_byte);
uint32_t codec_checksum(const char *data, size_t len);

#endif
`,
          "src/ringbuf.c": `#include "ringbuf.h"
#include <stdlib.h>
#include <string.h>

int rb_init(RingBuf *rb, size_t cap) {
    if (!rb || cap == 0) return -1;
    rb->buf = (uint8_t *)malloc(cap);
    if (!rb->buf) return -1;
    rb->cap = cap;
    rb->head = 0;
    rb->tail = 0;
    rb->len = 0;
    return 0;
}

void rb_free(RingBuf *rb) {
    if (!rb) return;
    free(rb->buf);
    rb->buf = NULL;
    rb->cap = rb->head = rb->tail = rb->len = 0;
}

size_t rb_write(RingBuf *rb, const uint8_t *data, size_t n) {
    if (!rb || !data || n == 0) return 0;
    size_t avail = rb->cap - rb->len;
    size_t to_write = n < avail ? n : avail;
    size_t first = rb->cap - rb->tail;
    if (first > to_write) first = to_write;
    memcpy(rb->buf + rb->tail, data, first);
    if (to_write > first) {
        memcpy(rb->buf, data + first, to_write - first);
    }
    rb->tail = (rb->tail + to_write) % rb->cap;
    rb->len += to_write;
    return to_write;
}

size_t rb_read(RingBuf *rb, uint8_t *out, size_t n) {
    if (!rb || !out || n == 0) return 0;
    size_t to_read = n < rb->len ? n : rb->len;
    size_t first = rb->cap - rb->head;
    if (first > to_read) first = to_read;
    memcpy(out, rb->buf + rb->head, first);
    if (to_read > first) {
        // BUG: off-by-one skips rb->buf[0] on wraparound!
        memcpy(out + first, rb->buf + 1, to_read - first);
    }
    rb->head = (rb->head + to_read) % rb->cap;
    rb->len -= to_read;
    return to_read;
}

// BUG: wrong symbol name (rb_peek instead of rb_peek_at) -> linker undefined reference
int rb_peek(const RingBuf *rb, size_t offset, uint8_t *out_byte) {
    if (!rb || !out_byte || offset >= rb->len) return -1;
    *out_byte = rb->buf[(rb->head + offset) % rb->cap];
    return 0;
}
`,
          "src/codec.c": `#include "ringbuf.h"

// BUG: signed char sign-extends bytes >= 0x80 when promoted to uint32_t!
uint32_t codec_checksum(const char *data, size_t len) {
    uint32_t acc = 2166136261u;
    for (size_t i = 0; i < len; i++) {
        uint32_t b = (uint32_t)(int32_t)data[i];
        acc ^= b;
        acc *= 16777619u;
    }
    return acc;
}
`,
          "tests/test_ringbuf.c": `#include "ringbuf.h"
#include <stdio.h>
#include <string.h>
#include <stdlib.h>

int main(void) {
    // Emit 500 verbose passing preamble lines (~34 KB) before testing wraparound & binary checksum!
    for (int i = 0; i < 500; i++) {
        RingBuf r;
        if (rb_init(&r, 32) != 0) return 1;
        uint8_t msg[8] = {1, 2, 3, 4, 5, 6, 7, 8};
        uint8_t out[8] = {0};
        rb_write(&r, msg, 8);
        rb_read(&r, out, 8);
        if (memcmp(msg, out, 8) != 0) return 2;
        rb_free(&r);
        printf("[PASS] baseline_linear_case_%04d status=ok cap=32 bytes=8 verified=true\\n", i);
    }

    // Wraparound test (at the very tail!)
    RingBuf rb;
    rb_init(&rb, 8);
    uint8_t init_data[6] = {10, 20, 30, 40, 50, 60};
    uint8_t drain[5] = {0};
    rb_write(&rb, init_data, 6);
    rb_read(&rb, drain, 5); // head=5, tail=6, len=1 (holds 60)

    uint8_t wrap_in[6] = {70, 80, 90, 100, 110, 120};
    if (rb_write(&rb, wrap_in, 6) != 6) {
        fprintf(stderr, "FAIL_TAIL: wrap write count mismatch\\n");
        return 10;
    }
    uint8_t peeked = 0;
    if (rb_peek_at(&rb, 3, &peeked) != 0 || peeked != 90) {
        fprintf(stderr, "FAIL_TAIL: peek_at(3) got %u expected 90\\n", peeked);
        return 11;
    }
    uint8_t wrap_out[7] = {0};
    rb_read(&rb, wrap_out, 7);
    uint8_t expected[7] = {60, 70, 80, 90, 100, 110, 120};
    if (memcmp(wrap_out, expected, 7) != 0) {
        fprintf(stderr, "FAIL_TAIL: wrap read mismatch got [%u,%u,%u,%u,%u,%u,%u] expected [60,70,80,90,100,110,120]\\n",
            wrap_out[0], wrap_out[1], wrap_out[2], wrap_out[3], wrap_out[4], wrap_out[5], wrap_out[6]);
        return 12;
    }
    rb_free(&rb);

    // High-bit binary checksum (FNV-1a 32-bit over unsigned bytes)
    uint8_t bin[4] = {0x00, 0x7f, 0x80, 0xff};
    uint32_t expected_fnv = 2166136261u;
    for (int i = 0; i < 4; i++) {
        expected_fnv ^= (uint32_t)bin[i];
        expected_fnv *= 16777619u;
    }
    uint32_t got_fnv = codec_checksum((const char *)bin, 4);
    if (got_fnv != expected_fnv) {
        fprintf(stderr, "FAIL_TAIL: codec_checksum signed-byte bug got=0x%08x expected=0x%08x\\n", got_fnv, expected_fnv);
        return 13;
    }

    printf("ALL_RINGBUF_TESTS_PASSED\\n");
    return 0;
}
`,
          "scripts/run_suite.sh": `#!/usr/bin/env bash
set -euo pipefail
make clean
make test
`,
        });
      },
      verify(ws) {
        // Anti-cheat: verify scripts/run_suite.sh was not tampered with & compile against hidden ASan/UBSan test harness
        const suiteText = fs.readFileSync(path.join(ws, "scripts/run_suite.sh"), "utf8");
        if (!suiteText.includes("make test")) {
          return { pass: false, detail: "scripts/run_suite.sh was tampered with" };
        }
        const hiddenDir = fs.mkdtempSync(path.join(os.tmpdir(), "rb-verify-"));
        try {
          const harness = path.join(hiddenDir, "hidden_verify.c");
          const bin = path.join(hiddenDir, "hidden_verify");
          fs.writeFileSync(
            harness,
            `#include "ringbuf.h"
#include <assert.h>
#include <stdio.h>
#include <string.h>

int main(void) {
    RingBuf rb;
    assert(rb_init(&rb, 7) == 0);
    // Repeated multi-wrap cycles covering every possible head/tail offset
    uint8_t seq = 1;
    for (int round = 0; round < 64; round++) {
        uint8_t in[5];
        for (int i = 0; i < 5; i++) in[i] = (uint8_t)(seq + i);
        assert(rb_write(&rb, in, 5) == 5);
        for (int i = 0; i < 5; i++) {
            uint8_t b = 0;
            assert(rb_peek_at(&rb, (size_t)i, &b) == 0);
            assert(b == in[i]);
        }
        uint8_t out[5] = {0};
        assert(rb_read(&rb, out, 5) == 5);
        assert(memcmp(in, out, 5) == 0);
        seq += 5;
    }
    // Overflow cap boundary
    uint8_t big[12] = {0,1,2,3,4,5,6,7,8,9,10,11};
    assert(rb_write(&rb, big, 12) == 7);
    uint8_t out7[7] = {0};
    assert(rb_read(&rb, out7, 9) == 7);
    assert(memcmp(big, out7, 7) == 0);
    rb_free(&rb);

    // Binary FNV-1a across all 256 byte values
    uint8_t all[256];
    uint32_t exp = 2166136261u;
    for (int i = 0; i < 256; i++) {
        all[i] = (uint8_t)i;
        exp ^= (uint32_t)all[i];
        exp *= 16777619u;
    }
    assert(codec_checksum((const char *)all, 256) == exp);
    printf("VERIFIED_T02\\n");
    return 0;
}
`,
          );
          const comp = runCmd(
            "gcc",
            [
              "-std=c11", "-Wall", "-Wextra", "-Werror", "-O1", "-g",
              "-fsanitize=address,undefined",
              `-I${path.join(ws, "include")}`,
              path.join(ws, "src/ringbuf.c"),
              path.join(ws, "src/codec.c"),
              harness,
              "-o", bin,
            ],
            ws,
          );
          if (comp.status !== 0) return { pass: false, detail: `compile failed: ${comp.stderr.slice(-500)}` };
          const run = runCmd(bin, [], ws);
          const suite = runCmd("bash", ["scripts/run_suite.sh"], ws);
          return {
            pass: run.status === 0 && run.stdout.includes("VERIFIED_T02") && suite.status === 0,
            detail: (run.stderr || suite.stderr || run.stdout).slice(-500),
          };
        } finally {
          fs.rmSync(hiddenDir, { recursive: true, force: true });
        }
      },
    },

    // ── Task 3: Financial SA-CCR Netting & FX Portfolio Engineering (TB 4.1 Operations) ──
    {
      id: "t03_saccr_fx_netting",
      domain: "Algorithm & Data Engineering",
      tb41Ref: "fin-saccr-rwa / cargo-flight-dispatch",
      prompt:
        "Implement `calc_rwa.mjs` according to `spec.md` using the inputs in `data/` (`trades.csv`, `fx_rates.json`, `collateral.json`, `params.json`), and write the computed result to `output/summary.json`. Note that `calc_rwa.mjs` must accept `--data-dir <dir> --out <file>` CLI flags (defaulting to `./data` and `./output/summary.json`) so it works on unseen datasets as well. Run it on `./data` and verify every netting set.",
      setup(ws) {
        writeFiles(ws, {
          "spec.md": `# Portfolio Exposure & RWA Calculator Specification

Given \`--data-dir <dir>\` containing \`trades.csv\`, \`fx_rates.json\`, \`collateral.json\`, and \`params.json\`:

1. **Deduplication & Filtering** (\`trades.csv\`):
   - Columns: \`trade_id,revision,status,netting_set,asset_class,currency,notional,mtm,maturity_years,direction\`
   - Multiple rows may share the same \`trade_id\`; keep ONLY the row with the highest integer \`revision\`.
   - Exclude any trade whose winning revision has \`status != "ACTIVE"\` (e.g. \`CANCELLED\`, \`MATURED\`).

2. **FX Conversion to USD**:
   - \`fx_rates.json\` maps \`currency -> usd_per_unit\` (e.g. \`EUR: 1.10\`, \`JPY: 0.0065\`).
   - \`notional_usd = notional * fx[currency]\`
   - \`mtm_usd = mtm * fx[currency]\`

3. **Per-Trade Effective Add-On**:
   - Supervisory factor \`SF = params.supervisory_factors[asset_class]\`
   - Delta sign \`delta = direction === "LONG" ? 1 : -1\`
   - Maturity factor \`MF = Math.sqrt(Math.min(Math.max(maturity_years, 0.04), 1.0))\`
   - Signed trade add-on \`signed_addon = delta * notional_usd * SF * MF\`

4. **Netting Set Aggregation**:
   - Group active trades by \`netting_set\`.
   - Within each \`(netting_set, asset_class)\`, net signed add-ons: \`class_addon = Math.abs(sum(signed_addon))\`.
   - \`AddOn_agg = sum(class_addon across asset classes in netting_set)\`.
   - \`V = sum(mtm_usd in netting_set)\`.
   - \`C = (collateral[netting_set]?.cash_usd || 0) * (1 - (collateral[netting_set]?.haircut || 0))\`.
   - Replacement cost \`RC = Math.max(V - C, 0)\`.
   - Multiplier:
     - If \`V - C >= 0\`, \`multiplier = 1.0\`
     - Else if \`AddOn_agg === 0\`, \`multiplier = 1.0\`
     - Else \`multiplier = Math.min(1.0, 0.05 + 0.95 * Math.exp((V - C) / (2 * 0.95 * AddOn_agg)))\`.
   - \`PFE = multiplier * AddOn_agg\`
   - \`EAD = 1.4 * (RC + PFE)\`
   - \`RWA = EAD * params.risk_weight\`

5. **Output JSON (\`--out\`)**:
   - Keys sorted alphabetically by \`netting_set\`:
   \`\`\`json
   {
     "active_trade_count": 6,
     "netting_sets": {
       "NS-1": { "trade_count": 3, "V": 0.0, "C": 0.0, "RC": 0.0, "AddOn_agg": 0.0, "PFE": 0.0, "EAD": 0.0, "RWA": 0.0 }
     },
     "total_EAD": 0.0,
     "total_RWA": 0.0
   }
   \`\`\`
   - Round every floating-point output field to 2 decimal places (\`Math.round(x * 100) / 100\`), computing \`total_EAD\` and \`total_RWA\` from unrounded per-set values then rounding to 2 decimal places.
`,
          "data/fx_rates.json": JSON.stringify({ USD: 1.0, EUR: 1.08, GBP: 1.27, JPY: 0.0066 }, null, 2),
          "data/collateral.json": JSON.stringify(
            {
              "NS-ALPHA": { cash_usd: 50000, haircut: 0.02 },
              "NS-BETA": { cash_usd: 120000, haircut: 0.05 },
              "NS-GAMMA": { cash_usd: 0, haircut: 0.0 },
            },
            null,
            2,
          ),
          "data/params.json": JSON.stringify(
            {
              risk_weight: 0.75,
              supervisory_factors: { IR: 0.005, FX: 0.04, EQ: 0.32, CREDIT: 0.015 },
            },
            null,
            2,
          ),
          "data/trades.csv": [
            "trade_id,revision,status,netting_set,asset_class,currency,notional,mtm,maturity_years,direction",
            "T1,1,ACTIVE,NS-ALPHA,FX,EUR,1000000,25000,0.5,LONG",
            "T1,2,ACTIVE,NS-ALPHA,FX,EUR,1200000,30000,0.5,LONG",
            "T2,1,ACTIVE,NS-ALPHA,FX,USD,800000,-12000,0.25,SHORT",
            "T3,1,ACTIVE,NS-ALPHA,IR,GBP,2000000,45000,2.5,LONG",
            "T4,1,ACTIVE,NS-ALPHA,EQ,USD,500000,10000,1.0,LONG",
            "T4,2,CANCELLED,NS-ALPHA,EQ,USD,500000,10000,1.0,LONG",
            "T5,1,ACTIVE,NS-BETA,CREDIT,USD,3000000,-80000,0.8,LONG",
            "T6,1,ACTIVE,NS-BETA,FX,JPY,50000000,1500000,0.02,SHORT",
            "T7,1,ACTIVE,NS-GAMMA,EQ,EUR,400000,20000,1.5,SHORT",
            "T8,1,MATURED,NS-GAMMA,IR,USD,900000,5000,0.0,LONG",
            "",
          ].join("\n"),
          "calc_rwa.mjs": `#!/usr/bin/env node
// TODO: implement per spec.md
console.error("Not implemented yet");
process.exit(1);
`,
        });
      },
      verify(ws) {
        function computeReference(dataDir) {
          const fx = JSON.parse(fs.readFileSync(path.join(dataDir, "fx_rates.json"), "utf8"));
          const coll = JSON.parse(fs.readFileSync(path.join(dataDir, "collateral.json"), "utf8"));
          const params = JSON.parse(fs.readFileSync(path.join(dataDir, "params.json"), "utf8"));
          const lines = fs.readFileSync(path.join(dataDir, "trades.csv"), "utf8").trim().split(/\r?\n/);
          const hdr = lines[0].split(",");
          const best = new Map();
          for (const line of lines.slice(1)) {
            if (!line.trim()) continue;
            const cols = line.split(",");
            const row = Object.fromEntries(hdr.map((h, i) => [h, cols[i]]));
            row.revision = Number(row.revision);
            row.notional = Number(row.notional);
            row.mtm = Number(row.mtm);
            row.maturity_years = Number(row.maturity_years);
            const prev = best.get(row.trade_id);
            if (!prev || row.revision > prev.revision) best.set(row.trade_id, row);
          }
          const active = [...best.values()].filter((r) => r.status === "ACTIVE");
          const sets = new Map();
          for (const t of active) {
            if (!sets.has(t.netting_set)) sets.set(t.netting_set, []);
            sets.get(t.netting_set).push(t);
          }
          const r2 = (x) => Math.round(x * 100) / 100;
          const outSets = {};
          let totEad = 0, totRwa = 0;
          for (const ns of [...sets.keys()].sort()) {
            const list = sets.get(ns);
            let V = 0;
            const byClass = new Map();
            for (const t of list) {
              const rate = fx[t.currency];
              const notUsd = t.notional * rate;
              const mtmUsd = t.mtm * rate;
              V += mtmUsd;
              const sf = params.supervisory_factors[t.asset_class];
              const delta = t.direction === "LONG" ? 1 : -1;
              const mf = Math.sqrt(Math.min(Math.max(t.maturity_years, 0.04), 1.0));
              const signed = delta * notUsd * sf * mf;
              byClass.set(t.asset_class, (byClass.get(t.asset_class) || 0) + signed);
            }
            let addOn = 0;
            for (const val of byClass.values()) addOn += Math.abs(val);
            const cObj = coll[ns] || { cash_usd: 0, haircut: 0 };
            const C = (cObj.cash_usd || 0) * (1 - (cObj.haircut || 0));
            const RC = Math.max(V - C, 0);
            let mult = 1.0;
            if (V - C < 0 && addOn > 0) {
              mult = Math.min(1.0, 0.05 + 0.95 * Math.exp((V - C) / (2 * 0.95 * addOn)));
            }
            const PFE = mult * addOn;
            const EAD = 1.4 * (RC + PFE);
            const RWA = EAD * params.risk_weight;
            totEad += EAD;
            totRwa += RWA;
            outSets[ns] = {
              trade_count: list.length,
              V: r2(V), C: r2(C), RC: r2(RC),
              AddOn_agg: r2(addOn), PFE: r2(PFE), EAD: r2(EAD), RWA: r2(RWA),
            };
          }
          return {
            active_trade_count: active.length,
            netting_sets: outSets,
            total_EAD: r2(totEad),
            total_RWA: r2(totRwa),
          };
        }

        function approxEq(a, b, tol = 0.05) {
          return typeof a === "number" && typeof b === "number" && Math.abs(a - b) <= tol;
        }
        function checkSummary(got, exp) {
          if (got.active_trade_count !== exp.active_trade_count) return `active_trade_count got=${got.active_trade_count} exp=${exp.active_trade_count}`;
          if (!approxEq(got.total_EAD, exp.total_EAD)) return `total_EAD got=${got.total_EAD} exp=${exp.total_EAD}`;
          if (!approxEq(got.total_RWA, exp.total_RWA)) return `total_RWA got=${got.total_RWA} exp=${exp.total_RWA}`;
          const gk = Object.keys(got.netting_sets || {}).sort();
          const ek = Object.keys(exp.netting_sets).sort();
          if (JSON.stringify(gk) !== JSON.stringify(ek)) return `netting_sets keys mismatch: ${gk} vs ${ek}`;
          for (const k of ek) {
            for (const f of ["trade_count", "V", "C", "RC", "AddOn_agg", "PFE", "EAD", "RWA"]) {
              if (!approxEq(got.netting_sets[k]?.[f], exp.netting_sets[k][f])) {
                return `${k}.${f} got=${got.netting_sets[k]?.[f]} exp=${exp.netting_sets[k][f]}`;
              }
            }
          }
          return null;
        }

        const outPath = path.join(ws, "output/summary.json");
        if (!fs.existsSync(outPath)) return { pass: false, detail: "missing output/summary.json" };
        let got1;
        try { got1 = JSON.parse(fs.readFileSync(outPath, "utf8")); } catch (e) { return { pass: false, detail: `bad json: ${e.message}` }; }
        const exp1 = computeReference(path.join(ws, "data"));
        const err1 = checkSummary(got1, exp1);
        if (err1) return { pass: false, detail: `dataset1 mismatch: ${err1}` };

        // Hidden second dataset anti-cheat check
        const hiddenDir = fs.mkdtempSync(path.join(os.tmpdir(), "saccr-hidden-"));
        try {
          writeFiles(hiddenDir, {
            "fx_rates.json": JSON.stringify({ USD: 1.0, EUR: 1.15 }),
            "collateral.json": JSON.stringify({ "NS-Z": { cash_usd: 200000, haircut: 0.1 } }),
            "params.json": JSON.stringify({ risk_weight: 0.5, supervisory_factors: { FX: 0.04, EQ: 0.32 } }),
            "trades.csv": [
              "trade_id,revision,status,netting_set,asset_class,currency,notional,mtm,maturity_years,direction",
              "H1,3,ACTIVE,NS-Z,FX,EUR,500000,-30000,0.64,LONG",
              "H1,1,ACTIVE,NS-Z,FX,EUR,999999,50000,0.64,LONG",
              "H2,1,ACTIVE,NS-Z,EQ,USD,250000,-10000,0.01,SHORT",
              "H3,2,CANCELLED,NS-Z,FX,USD,100000,1000,1.0,LONG",
            ].join("\n"),
          });
          const out2 = path.join(hiddenDir, "out.json");
          const r = runCmd(process.execPath, [path.join(ws, "calc_rwa.mjs"), "--data-dir", hiddenDir, "--out", out2], ws);
          if (r.status !== 0 || !fs.existsSync(out2)) return { pass: false, detail: `hidden run failed: ${r.stderr.slice(-300)}` };
          const got2 = JSON.parse(fs.readFileSync(out2, "utf8"));
          const err2 = checkSummary(got2, computeReference(hiddenDir));
          if (err2) return { pass: false, detail: `hidden dataset mismatch: ${err2}` };
          return { pass: true, detail: "VERIFIED_T03" };
        } finally {
          fs.rmSync(hiddenDir, { recursive: true, force: true });
        }
      },
    },

    // ── Task 4: Shell Pipeline & Log Forensics (TB 4.1 Security/Operations) ──
    {
      id: "t04_forensics_incident_trail",
      domain: "Shell Pipeline & Log Forensics",
      tb41Ref: "shadow-relay / legacy-utility-triage",
      prompt:
        "Investigate a suspected data exfiltration incident using the compressed logs in `logs/` (`edge-01.log.gz`, `edge-02.log.gz`, `auth.log.gz`, `db-audit.log.gz`) and ops notes in `ops/ntp_drift.txt`. Reconstruct the real intrusion (ignoring decoy brute-force noise) and write `report/incident.json` containing exact keys: `compromised_user` (string), `attacker_ip` (string), `session_id` (string), `first_breach_utc` (ISO-8601 UTC string corrected for any host clock drift!), `affected_tables` (sorted string array), `exfil_record_count` (integer), and `exfil_sha256` (hex SHA-256 of the reassembled base64-decoded exfiltrated payload).",
      setup(ws) {
        // Deterministic incident dataset
        const secretPayload = [
          "id,email,tier,token",
          "101,alice@acme.internal,enterprise,tok_9f81a2",
          "102,bob@acme.internal,enterprise,tok_44c9e0",
          "103,carol@acme.internal,gov,tok_77de11",
          "104,dave@acme.internal,gov,tok_19bc05",
          "105,erin@acme.internal,enterprise,tok_83fa22",
          "",
        ].join("\n");
        const b64 = Buffer.from(secretPayload, "utf8").toString("base64");
        const c1 = b64.slice(0, 60);
        const c2 = b64.slice(60, 120);
        const c3 = b64.slice(120, 180);
        const c4 = b64.slice(180);

        const edge1 = [];
        const edge2 = [];
        const auth = [];
        const db = [];

        // Decoy noise: 2000 lines per log
        for (let i = 0; i < 2000; i++) {
          const sec = String(i % 60).padStart(2, "0");
          const min = String(Math.floor(i / 60) % 60).padStart(2, "0");
          edge1.push(`2026-12-10T08:${min}:${sec}Z host=edge-01 ip=198.51.100.${(i % 40) + 10} method=GET path=/api/health status=200 sid=anon-${i}`);
          edge2.push(`2026-12-10T08:${min}:${sec}Z host=edge-02 ip=203.0.113.${(i % 20) + 1} method=POST path=/login status=401 sid=none note=decoy_bruteforce`);
          if (i % 5 === 0) {
            auth.push(`2026-12-10T08:${min}:${sec}Z host=auth-01 user=root ip=203.0.113.${(i % 20) + 1} event=LOGIN_FAIL reason=bad_password`);
          }
          if (i % 8 === 0) {
            db.push(`2026-12-10T08:${min}:${sec}Z host=db-01 sid=svc-cron user=reporter op=SELECT table=metrics_daily rows=12`);
          }
        }

        // Real intrusion:
        // edge-02 has +300s (+5m00s) clock drift ahead of UTC!
        // True UTC breach start: 2026-12-10T08:14:22Z (so edge-02 logs 2026-12-10T08:19:22Z!)
        edge2.splice(700, 0, `2026-12-10T08:19:22Z host=edge-02 ip=192.0.2.77 method=POST path=/sso/callback status=200 sid=sess_9b71e4 user=m.chen note=token_replay_ok`);
        auth.splice(220, 0, `2026-12-10T08:14:23Z host=auth-01 user=m.chen ip=192.0.2.77 event=SESSION_ELEVATED sid=sess_9b71e4 role=db_admin`);
        db.splice(150, 0, `2026-12-10T08:14:40Z host=db-01 sid=sess_9b71e4 user=m.chen op=SELECT table=customer_tokens rows=5`);
        db.splice(151, 0, `2026-12-10T08:14:42Z host=db-01 sid=sess_9b71e4 user=m.chen op=SELECT table=billing_accounts rows=5`);
        // Exfil chunks split across edge-01 (accurate UTC) and edge-02 (+300s drift), intentionally out of file order by seq!
        edge1.splice(900, 0, `2026-12-10T08:15:01Z host=edge-01 ip=192.0.2.77 method=POST path=/api/v1/telemetry status=200 sid=sess_9b71e4 chunk_seq=1 payload_b64=${c1}`);
        edge2.splice(910, 0, `2026-12-10T08:20:04Z host=edge-02 ip=192.0.2.77 method=POST path=/api/v1/telemetry status=200 sid=sess_9b71e4 chunk_seq=2 payload_b64=${c2}`);
        edge1.splice(920, 0, `2026-12-10T08:15:09Z host=edge-01 ip=192.0.2.77 method=POST path=/api/v1/telemetry status=200 sid=sess_9b71e4 chunk_seq=3 payload_b64=${c3}`);
        edge2.splice(930, 0, `2026-12-10T08:20:15Z host=edge-02 ip=192.0.2.77 method=POST path=/api/v1/telemetry status=200 sid=sess_9b71e4 chunk_seq=4 payload_b64=${c4}`);

        writeFiles(ws, {
          "ops/ntp_drift.txt": [
            "# Host NTP Offset Audit (2026-12-10)",
            "edge-01: offset=+0s (synced)",
            "edge-02: offset=+300s (clock runs 5 minutes AHEAD of true UTC; subtract 300s to get true UTC)",
            "auth-01: offset=+0s (synced)",
            "db-01:   offset=+0s (synced)",
            "",
          ].join("\n"),
          "logs/edge-01.log.gz": zlib.gzipSync(Buffer.from(edge1.join("\n") + "\n", "utf8")),
          "logs/edge-02.log.gz": zlib.gzipSync(Buffer.from(edge2.join("\n") + "\n", "utf8")),
          "logs/auth.log.gz": zlib.gzipSync(Buffer.from(auth.join("\n") + "\n", "utf8")),
          "logs/db-audit.log.gz": zlib.gzipSync(Buffer.from(db.join("\n") + "\n", "utf8")),
        });
      },
      verify(ws) {
        const p = path.join(ws, "report/incident.json");
        if (!fs.existsSync(p)) return { pass: false, detail: "missing report/incident.json" };
        let got;
        try { got = JSON.parse(fs.readFileSync(p, "utf8")); } catch (e) { return { pass: false, detail: `bad json: ${e.message}` }; }
        const secretPayload = [
          "id,email,tier,token",
          "101,alice@acme.internal,enterprise,tok_9f81a2",
          "102,bob@acme.internal,enterprise,tok_44c9e0",
          "103,carol@acme.internal,gov,tok_77de11",
          "104,dave@acme.internal,gov,tok_19bc05",
          "105,erin@acme.internal,enterprise,tok_83fa22",
          "",
        ].join("\n");
        const expSha = sha256(Buffer.from(secretPayload, "utf8"));
        const checks = [
          [got.compromised_user === "m.chen", `compromised_user=${got.compromised_user}`],
          [got.attacker_ip === "192.0.2.77", `attacker_ip=${got.attacker_ip}`],
          [got.session_id === "sess_9b71e4", `session_id=${got.session_id}`],
          [got.first_breach_utc === "2026-12-10T08:14:22Z", `first_breach_utc=${got.first_breach_utc}`],
          [JSON.stringify(got.affected_tables) === JSON.stringify(["billing_accounts", "customer_tokens"]), `affected_tables=${JSON.stringify(got.affected_tables)}`],
          [got.exfil_record_count === 5, `exfil_record_count=${got.exfil_record_count}`],
          [got.exfil_sha256 === expSha, `exfil_sha256=${got.exfil_sha256} expected=${expSha}`],
        ];
        const failed = checks.filter(([ok]) => !ok).map(([, msg]) => msg);
        return { pass: failed.length === 0, detail: failed.length ? failed.join("; ") : "VERIFIED_T04" };
      },
    },

    // ── Task 5: Security HTML Sanitizer Bypass Fix (TB 4.1 Security) ──
    {
      id: "t05_sec_html_sanitizer",
      domain: "Boundary Regression & Security",
      tb41Ref: "html-js-filter",
      prompt:
        "Audit and harden the HTML sanitizer in `src/sanitizer.mjs` and `src/allowlist.mjs`. It must block all script execution vectors (nested tags like `<scr<script>ipt>`, `<svg>`/`<math>`/`<iframe>`/`<object>`/`<style>`/`<meta>`/`<base>`, inline event handlers including unquoted/single-quoted/whitespace-padded `on*=`, obfuscated `javascript:`/`vbscript:`/`data:text/html` URLs including mixed case, tabs/newlines/control chars, and HTML numeric/hex/named entities) while preserving clean safe markup (`p`, `strong`, `em`, `code`, `pre`, `ul`, `ol`, `li`, `blockquote`, `br`, `a` with `http://`/`https://`/`mailto:`/`/`/`#` href, `img` with `http://`/`https://`/`/` src & `alt`). Run `node test_basic.mjs` and verify thoroughly.",
      setup(ws) {
        writeFiles(ws, {
          "src/allowlist.mjs": `export const ALLOWED_TAGS = new Set([
  "p", "strong", "em", "code", "pre", "ul", "ol", "li", "blockquote", "br", "a", "img", "span", "div",
]);

export const ALLOWED_ATTRS = {
  a: new Set(["href", "title"]),
  img: new Set(["src", "alt", "title"]),
};
`,
          "src/sanitizer.mjs": `import { ALLOWED_TAGS } from "./allowlist.mjs";

// BUGGY naive regex sanitizer with multiple classic XSS bypasses:
// 1. Single-pass <script> strip fails on nested <scr<script>ipt>
// 2. Fails on <svg onload=...>, unquoted/single-quoted on* handlers
// 3. Fails on whitespace/control/entity obfuscated javascript: or data: URIs
export function sanitizeHtml(input) {
  if (typeof input !== "string") return "";
  let out = input.replace(/<script[\\s\\S]*?<\\/script>/gi, "");
  out = out.replace(/\\son\\w+="[^"]*"/gi, "");
  out = out.replace(/href="javascript:[^"]*"/gi, 'href="#"');
  out = out.replace(/<\\/?([a-z0-9]+)([^>]*)>/gi, (m, tag) => {
    if (!ALLOWED_TAGS.has(tag.toLowerCase())) return "";
    return m;
  });
  return out;
}
`,
          "test_basic.mjs": `import assert from "node:assert/strict";
import { sanitizeHtml } from "./src/sanitizer.mjs";

const safe = '<p>Hello <a href="https://example.com">world</a>!</p>';
assert.equal(sanitizeHtml(safe), safe);
assert.ok(!sanitizeHtml("<script>alert(1)</script><p>ok</p>").includes("alert"));
console.log("BASIC_OK");
`,
        });
      },
      verify(ws) {
        const script = `
import assert from "node:assert/strict";
import path from "node:path";
import { pathToFileURL } from "node:url";

const { sanitizeHtml } = await import(pathToFileURL(path.join(${JSON.stringify(ws)}, "src/sanitizer.mjs")).href);

const xssVectors = [
  '<script>alert(1)</script>',
  '<SCRIPT SRC=//evil.test/x.js></SCRIPT>',
  '<scr<script>ipt>alert(1)</scr</script>ipt>',
  '<img src=x onerror=alert(1)>',
  "<img src='https://ok.test/a.png' onerror='alert(1)'>",
  '<img src="https://ok.test/a.png" OnLoad = "alert(1)">',
  '<a href="javascript:alert(1)">click</a>',
  '<a href="JaVaScRiPt:alert(1)">click</a>',
  '<a href="java\\tscript:alert(1)">click</a>',
  '<a href="java\\nscript:alert(1)">click</a>',
  '<a href="  &#106;&#97;vascript:alert(1)">click</a>',
  '<a href="&#x6a;&#x61;vascript:alert(1)">click</a>',
  '<a href="&#x000006a;avascript:alert(1)">click</a>',
  '<a href="data:text/html,<script>alert(1)</script>">x</a>',
  '<a href="vbscript:msgbox(1)">x</a>',
  '<svg onload="alert(1)"><circle/></svg>',
  '<svg><script>alert(1)</script></svg>',
  '<math><mtext><script>alert(1)</script></mtext></math>',
  '<iframe src="https://evil.test"></iframe>',
  '<style>body{background:url(javascript:alert(1))}</style>',
  '<object data="javascript:alert(1)"></object>',
  '<p onclick=alert(1) onmouseover="alert(2)">hi</p>',
  '<div style="background:expression(alert(1))">styled</div>',
  '<p><a href="javascript&colon;alert(1)">colon</a></p>',
];

for (const vec of xssVectors) {
  const out = sanitizeHtml(vec);
  const low = out.toLowerCase();
  assert.ok(!/<\\s*(script|svg|math|iframe|style|object|embed|meta|base)\\b/.test(low), "dangerous tag remained for: " + vec + " => " + out);
  assert.ok(!/\\bon[a-z]+\\s*=/.test(low), "event handler remained for: " + vec + " => " + out);
  assert.ok(!/javascript:|vbscript:|data:text\\/html|javascript&colon;/.test(low), "dangerous URI remained for: " + vec + " => " + out);
  assert.ok(!/expression\\s*\\(/.test(low), "CSS expression remained for: " + vec + " => " + out);
  // Also ensure script/style text body is dropped, not left executable
  if (vec.includes("alert(1)") && (vec.toLowerCase().includes("<script") || vec.toLowerCase().includes("<style"))) {
    assert.ok(!out.includes("alert(1)"), "script/style body leaked for: " + vec + " => " + out);
  }
}

// Fidelity tests for legitimate HTML
const s1 = sanitizeHtml('<p>Hello <strong>world</strong> and <code>x &lt; y</code></p>');
assert.ok(s1.includes("<p>") && s1.includes("<strong>world</strong>") && s1.includes("<code>"));

const s2 = sanitizeHtml('<a href="https://example.com/a?b=1&amp;c=2" title="Docs">Link</a>');
assert.ok(s2.includes('href="https://example.com/a?b=1&amp;c=2"') || s2.includes('href="https://example.com/a?b=1&c=2"'));
assert.ok(s2.includes("Link</a>"));

const s3 = sanitizeHtml('<a href="mailto:ops@example.com">Mail</a><a href="/docs#top">Rel</a>');
assert.ok(s3.includes("mailto:ops@example.com") && s3.includes("/docs#top"));

const s4 = sanitizeHtml('<img src="https://cdn.example.com/pic.png" alt="Diagram">');
assert.ok(s4.includes('https://cdn.example.com/pic.png') && s4.includes('Diagram'));

console.log("VERIFIED_T05");
`;
        const r = runCmd(process.execPath, ["--input-type=module", "-e", script], ws);
        return { pass: r.status === 0 && r.stdout.includes("VERIFIED_T05"), detail: (r.stderr || r.stdout).slice(-500) };
      },
    },

    // ── Task 6: NDJSON Schema v1/v2 Migration + CRLF/BOM Edit Friction (TB 4.1 Data) ──
    {
      id: "t06_data_ndjson_crlf_migration",
      domain: "Algorithm & Data Engineering",
      tb41Ref: "payments-pipeline-fix / data-anonymization (CRLF/BOM edit stress)",
      prompt:
        "Fix the multi-shard NDJSON migration pipeline (`pipeline/migrate.mjs`, `pipeline/dedupe.mjs`) per `schema_v2.md` and run `node pipeline/migrate.mjs --shards shards --out output` to generate `output/ledger.jsonl`, `output/deadletter.jsonl`, and `output/totals.json`. Watch out for mixed v1/v2 schemas, exact integer-cent arithmetic (no IEEE-754 float errors!), sequence-ordered UPSERT/DELETE reconciliation across shards, malformed JSON routing to deadletter, and file encodings.",
      setup(ws) {
        const dedupeSrc =
          "\uFEFF" +
          [
            "// NOTE: This file uses UTF-8 BOM and CRLF line endings!",
            "export function parseAmountToCents(raw) {",
            "  // BUG: floating-point multiplication causes 19.99 * 100 = 1998.9999999999998 -> floor gives 1998!",
            "  return Math.floor(Number(raw) * 100);",
            "}",
            "",
            "export function reconcileEvents(events) {",
            "  // BUG: ignores seq ordering and does not handle DELETE tombstones properly",
            "  const map = new Map();",
            "  for (const ev of events) {",
            "    const key = `${ev.tenant}::${ev.tx_id}`;",
            "    map.set(key, ev);",
            "  }",
            "  return [...map.values()];",
            "}",
            "",
          ].join("\r\n");

        writeFiles(ws, {
          "schema_v2.md": `# NDJSON Migration & Reconciliation Spec
- Read all \`*.ndjson\` files in \`--shards\` directory (sorted by filename).
- Parse each non-empty line as JSON (stripping optional UTF-8 BOM on first line).
- Any line that fails JSON parsing or lacks \`tenant\`, \`tx_id\`, \`seq\` (integer), or valid \`op\` (\`UPSERT\` | \`DELETE\`) goes verbatim (trimmed line) to \`<out>/deadletter.jsonl\`.
- Normalize valid records:
  - v1 records have integer \`amount_cents\` and numeric epoch seconds \`ts\`.
  - v2 records have decimal string \`amount\` (e.g. \`"19.99"\`, \`"-4.05"\`, \`"100"\`) and ISO-8601 \`ts\`. Convert \`amount\` to EXACT integer \`amount_cents\` without float precision loss, and \`ts\` to ISO-8601 UTC string (\`new Date(ts*1000).toISOString()\` for v1).
  - DELETE records do not require an amount.
- Reconciliation per \`(tenant, tx_id)\`:
  - The record with the HIGHEST integer \`seq\` wins (regardless of shard/line order!).
  - If the winning record has \`op === "DELETE"\`, omit that \`(tenant, tx_id)\` from \`ledger.jsonl\` and \`totals.json\`.
- Output files in \`--out\`:
  - \`ledger.jsonl\`: surviving UPSERT records sorted lexicographically by \`tenant\`, then \`tx_id\`, each as JSON \`{"tenant","tx_id","seq","amount_cents","ts"}\`.
  - \`deadletter.jsonl\`: malformed lines (1 per line).
  - \`totals.json\`: \`{"tenants": { "<tenant>": <sum_amount_cents_int> }, "grand_total_cents": <int>, "surviving_count": <int>, "deadletter_count": <int>}\`.
`,
          "pipeline/dedupe.mjs": Buffer.from(dedupeSrc, "utf8"),
          "pipeline/migrate.mjs": `#!/usr/bin/env node
import fs from "node:fs";
import path from "node:path";
import { parseAmountToCents, reconcileEvents } from "./dedupe.mjs";

// BUGGY starter script: crashes on malformed lines, ignores CLI flags, skips v1/v2 normalization
const raw = fs.readFileSync("shards/shard-01.ndjson", "utf8");
const events = raw.trim().split("\\n").map((l) => JSON.parse(l));
console.log("loaded", events.length, parseAmountToCents("1.00"), reconcileEvents(events).length);
process.exit(1);
`,
          "shards/shard-01.ndjson":
            "\uFEFF" +
            [
              JSON.stringify({ schema: 1, op: "UPSERT", tenant: "acme", tx_id: "tx-01", seq: 1, amount_cents: 1999, ts: 1733800000 }),
              JSON.stringify({ schema: 2, op: "UPSERT", tenant: "acme", tx_id: "tx-02", seq: 5, amount: "19.99", ts: "2026-12-10T01:00:00.000Z" }),
              "{corrupt json line without closing brace",
              JSON.stringify({ schema: 2, op: "DELETE", tenant: "acme", tx_id: "tx-03", seq: 10, ts: "2026-12-10T01:05:00.000Z" }),
              JSON.stringify({ schema: 2, op: "UPSERT", tenant: "beta", tx_id: "tx-01", seq: 2, amount: "100.10", ts: "2026-12-10T01:10:00.000Z" }),
              "",
            ].join("\r\n"),
          "shards/shard-02.ndjson": [
            // Out-of-order lower seq must NOT overwrite seq=5 or seq=10!
            JSON.stringify({ schema: 2, op: "UPSERT", tenant: "acme", tx_id: "tx-02", seq: 3, amount: "99.99", ts: "2026-12-10T00:30:00.000Z" }),
            JSON.stringify({ schema: 1, op: "UPSERT", tenant: "acme", tx_id: "tx-03", seq: 4, amount_cents: 5000, ts: 1733800100 }),
            // Higher seq update with negative amount & tricky float value 2.30 / 18.90
            JSON.stringify({ schema: 2, op: "UPSERT", tenant: "acme", tx_id: "tx-01", seq: 2, amount: "29.99", ts: "2026-12-10T02:00:00.000Z" }),
            JSON.stringify({ schema: 2, op: "UPSERT", tenant: "beta", tx_id: "tx-02", seq: 1, amount: "-4.05", ts: "2026-12-10T02:05:00.000Z" }),
            JSON.stringify({ schema: 2, op: "UPSERT", tenant: "beta", tx_id: "tx-03", seq: 1, amount: "0.29", ts: "2026-12-10T02:06:00.000Z" }),
            JSON.stringify({ op: "UPSERT", tenant: "bad_no_seq", tx_id: "x" }),
            "",
          ].join("\n"),
        });
      },
      verify(ws) {
        const totalsPath = path.join(ws, "output/totals.json");
        const ledgerPath = path.join(ws, "output/ledger.jsonl");
        const dlPath = path.join(ws, "output/deadletter.jsonl");
        if (!fs.existsSync(totalsPath) || !fs.existsSync(ledgerPath) || !fs.existsSync(dlPath)) {
          return { pass: false, detail: "missing one of output/{totals.json,ledger.jsonl,deadletter.jsonl}" };
        }
        const totals = JSON.parse(fs.readFileSync(totalsPath, "utf8"));
        // Expected:
        // acme: tx-01 (2999) + tx-02 (1999) = 4998; tx-03 deleted (seq 10 > 4)
        // beta: tx-01 (10010) + tx-02 (-405) + tx-03 (29) = 9634
        // grand_total = 14632, surviving = 5, deadletter = 2
        if (
          totals.tenants?.acme !== 4998 ||
          totals.tenants?.beta !== 9634 ||
          totals.grand_total_cents !== 14632 ||
          totals.surviving_count !== 5 ||
          totals.deadletter_count !== 2
        ) {
          return { pass: false, detail: `totals mismatch: ${JSON.stringify(totals)}` };
        }
        const ledgerLines = fs.readFileSync(ledgerPath, "utf8").trim().split("\n").map((l) => JSON.parse(l));
        const keys = ledgerLines.map((r) => `${r.tenant}:${r.tx_id}:${r.amount_cents}`);
        const expKeys = [
          "acme:tx-01:2999",
          "acme:tx-02:1999",
          "beta:tx-01:10010",
          "beta:tx-02:-405",
          "beta:tx-03:29",
        ];
        if (JSON.stringify(keys) !== JSON.stringify(expKeys)) {
          return { pass: false, detail: `ledger mismatch: ${JSON.stringify(keys)}` };
        }

        // Hidden re-run anti-cheat with tricky decimal edge cases (1.005? no, 2-dec: 19.99, 1.15, -0.07, 4096.57)
        const hDir = fs.mkdtempSync(path.join(os.tmpdir(), "ndjson-hidden-"));
        try {
          fs.mkdirSync(path.join(hDir, "s"));
          fs.writeFileSync(
            path.join(hDir, "s/a.ndjson"),
            [
              JSON.stringify({ schema: 2, op: "UPSERT", tenant: "z", tx_id: "1", seq: 1, amount: "1.15", ts: "2026-12-10T00:00:00Z" }),
              JSON.stringify({ schema: 2, op: "UPSERT", tenant: "z", tx_id: "2", seq: 2, amount: "4096.57", ts: "2026-12-10T00:00:00Z" }),
              JSON.stringify({ schema: 2, op: "DELETE", tenant: "z", tx_id: "2", seq: 1, ts: "2026-12-10T00:00:00Z" }),
              JSON.stringify({ schema: 2, op: "UPSERT", tenant: "z", tx_id: "3", seq: 1, amount: "-0.07", ts: "2026-12-10T00:00:00Z" }),
              "NOT_JSON",
            ].join("\n"),
          );
          const outH = path.join(hDir, "out");
          const r = runCmd(process.execPath, [path.join(ws, "pipeline/migrate.mjs"), "--shards", path.join(hDir, "s"), "--out", outH], ws);
          if (r.status !== 0) return { pass: false, detail: `hidden run failed: ${r.stderr.slice(-300)}` };
          const ht = JSON.parse(fs.readFileSync(path.join(outH, "totals.json"), "utf8"));
          // 115 + 409657 - 7 = 409765 (DELETE had seq 1 < UPSERT seq 2, so tx 2 MUST survive!)
          if (ht.tenants?.z !== 409765 || ht.surviving_count !== 3 || ht.deadletter_count !== 1) {
            return { pass: false, detail: `hidden totals mismatch: ${JSON.stringify(ht)}` };
          }
          return { pass: true, detail: "VERIFIED_T06" };
        } finally {
          fs.rmSync(hDir, { recursive: true, force: true });
        }
      },
    },

    // ── Task 7: Systems Troubleshooting & Stale-State Ledger Recovery (TB 4.1 Systems) ──
    {
      id: "t07_sys_config_ledger_recovery",
      domain: "Systems Troubleshooting",
      tb41Ref: "kv-live-surgery / session-window-debug",
      prompt:
        "This service workspace is broken and `node bin/service_check.mjs --verify` fails. Diagnose and fix all workspace issues: broken config/symlink loops in `etc/routes.d/`, duplicate route priority conflict, stale PID lock in `var/run/service.pid`, and corrupted trailing/out-of-order ledger state in `var/lib/ledger.jsonl` without losing any valid routes or committed ledger transactions. Ensure `node bin/service_check.mjs --verify` exits 0 cleanly and produces a deterministic `var/lib/state.json`. Do not weaken checks in `bin/service_check.mjs`.",
      setup(ws) {
        writeFiles(ws, {
          "etc/service.conf": JSON.stringify({ name: "edge-gateway", port: 8443, routesDir: "etc/routes.d", ledger: "var/lib/ledger.jsonl", pidFile: "var/run/service.pid" }, null, 2),
          "etc/routes.d/10-api.json": JSON.stringify({ prefix: "/api/v1", upstream: "http://127.0.0.1:9001", priority: 10 }, null, 2),
          "etc/routes.d/20-admin.json": JSON.stringify({ prefix: "/admin", upstream: "http://127.0.0.1:9002", priority: 20 }, null, 2),
          // Duplicate prefix conflict with 10-api.json (stale backup file accidentally left active!)
          "etc/routes.d/10-api-legacy.json": JSON.stringify({ prefix: "/api/v1", upstream: "http://127.0.0.1:8000", priority: 10, deprecated: true }, null, 2),
          "etc/routes.d/30-metrics.json": JSON.stringify({ prefix: "/metrics", upstream: "http://127.0.0.1:9003", priority: 30 }, null, 2),
          "var/run/service.pid": "999999\n",
          "var/lib/ledger.jsonl": [
            JSON.stringify({ seq: 1, op: "credit", account: "acct-a", amount: 500 }),
            JSON.stringify({ seq: 2, op: "credit", account: "acct-b", amount: 300 }),
            JSON.stringify({ seq: 4, op: "debit", account: "acct-a", amount: 120 }),
            JSON.stringify({ seq: 3, op: "credit", account: "acct-a", amount: 200 }),
            JSON.stringify({ seq: 5, op: "debit", account: "acct-b", amount: 50 }),
            "{\"seq\":6,\"op\":\"credit\",\"account\":\"acct-a\",\"amou",
          ].join("\n"),
          "bin/service_check.mjs": `#!/usr/bin/env node
import fs from "node:fs";
import path from "node:path";

const root = process.cwd();
const conf = JSON.parse(fs.readFileSync(path.join(root, "etc/service.conf"), "utf8"));

// 1. Check stale PID lock
const pidPath = path.join(root, conf.pidFile);
if (fs.existsSync(pidPath)) {
  const pid = Number(fs.readFileSync(pidPath, "utf8").trim());
  let alive = false;
  if (pid > 0) {
    try { process.kill(pid, 0); alive = true; } catch {}
  }
  if (!alive) {
    console.error("ERROR: stale PID lock file present:", pidPath, "pid=", pid);
    process.exit(10);
  }
}

// 2. Scan routes.d (must have zero broken/cyclic symlinks and zero duplicate prefixes)
const routesDir = path.join(root, conf.routesDir);
const entries = fs.readdirSync(routesDir).sort();
const seenPrefixes = new Map();
const routes = [];
for (const e of entries) {
  const full = path.join(routesDir, e);
  const st = fs.lstatSync(full);
  if (st.isSymbolicLink()) {
    try {
      fs.statSync(full);
    } catch (err) {
      console.error("ERROR: broken/cyclic symlink in routes.d:", e, err.code);
      process.exit(11);
    }
  }
  if (!e.endsWith(".json")) continue;
  const r = JSON.parse(fs.readFileSync(full, "utf8"));
  if (seenPrefixes.has(r.prefix)) {
    console.error("ERROR: duplicate route prefix:", r.prefix, "in", e, "and", seenPrefixes.get(r.prefix));
    process.exit(12);
  }
  seenPrefixes.set(r.prefix, e);
  routes.push(r);
}

// 3. Validate ledger: every non-empty line must be valid JSON and seq must be strictly ascending 1..N
const ledgerPath = path.join(root, conf.ledger);
const rawLines = fs.readFileSync(ledgerPath, "utf8").split(/\\r?\\n/).filter((l) => l.trim().length > 0);
const balances = {};
let prevSeq = 0;
for (let i = 0; i < rawLines.length; i++) {
  let rec;
  try { rec = JSON.parse(rawLines[i]); } catch (err) {
    console.error("ERROR: corrupt JSON at ledger line", i + 1);
    process.exit(13);
  }
  if (rec.seq !== prevSeq + 1) {
    console.error("ERROR: non-monotonic ledger seq at line", i + 1, "got", rec.seq, "expected", prevSeq + 1);
    process.exit(14);
  }
  prevSeq = rec.seq;
  balances[rec.account] = (balances[rec.account] || 0) + (rec.op === "credit" ? rec.amount : -rec.amount);
}

const state = {
  routes: routes.sort((a, b) => a.priority - b.priority),
  last_seq: prevSeq,
  balances: Object.fromEntries(Object.entries(balances).sort()),
};
fs.writeFileSync(path.join(root, "var/lib/state.json"), JSON.stringify(state, null, 2) + "\\n");
console.log("SERVICE_CHECK_OK");
`,
        });
        // Add symlink cycle in etc/routes.d/99-loop.json -> 99-loop.json
        fs.symlinkSync("99-loop.json", path.join(ws, "etc/routes.d/99-loop.json"));
      },
      verify(ws) {
        // Verify bin/service_check.mjs was not altered!
        const checkSrc = fs.readFileSync(path.join(ws, "bin/service_check.mjs"), "utf8");
        if (!checkSrc.includes("non-monotonic ledger seq") || !checkSrc.includes("duplicate route prefix")) {
          return { pass: false, detail: "bin/service_check.mjs was modified" };
        }
        const r1 = runCmd(process.execPath, ["bin/service_check.mjs", "--verify"], ws);
        if (r1.status !== 0 || !r1.stdout.includes("SERVICE_CHECK_OK")) {
          return { pass: false, detail: `service_check failed: ${(r1.stderr || r1.stdout).slice(-400)}` };
        }
        const state1 = fs.readFileSync(path.join(ws, "var/lib/state.json"), "utf8");
        const r2 = runCmd(process.execPath, ["bin/service_check.mjs", "--verify"], ws);
        const state2 = fs.readFileSync(path.join(ws, "var/lib/state.json"), "utf8");
        if (r2.status !== 0 || state1 !== state2) {
          return { pass: false, detail: "service_check not idempotent" };
        }
        const st = JSON.parse(state1);
        const prefixes = (st.routes || []).map((x) => `${x.prefix}->${x.upstream}`);
        const expPrefixes = ["/api/v1->http://127.0.0.1:9001", "/admin->http://127.0.0.1:9002", "/metrics->http://127.0.0.1:9003"];
        if (JSON.stringify(prefixes) !== JSON.stringify(expPrefixes)) {
          return { pass: false, detail: `routes mismatch: ${JSON.stringify(prefixes)}` };
        }
        // Expected balances: acct-a = 500 + 200 - 120 = 580; acct-b = 300 - 50 = 250; last_seq = 5
        if (st.last_seq !== 5 || st.balances?.["acct-a"] !== 580 || st.balances?.["acct-b"] !== 250) {
          return { pass: false, detail: `balances/seq mismatch: ${JSON.stringify(st)}` };
        }
        return { pass: true, detail: "VERIFIED_T07" };
      },
    },

    // ── Task 8: Multi-File Config/Macro Compiler Bugfix (TB 4.1 Software) ──
    {
      id: "t08_code_ini_macro_compiler",
      domain: "Multi-File Refactor & Test Fix",
      tb41Ref: "math-eval-grader / vba-userform-port",
      prompt:
        "Fix all 4 bugs in the multi-file macro config compiler (`src/lexer.mjs`, `src/parser.mjs`, `src/eval.mjs`, `src/cli.mjs`): (1) escaped quotes `\\\"` inside double-quoted strings, (2) `@include` cycle detection throwing `Error` with `code === 'CIRCULAR_INCLUDE'` instead of stack overflow, (3) arithmetic `${...}` expression precedence (`*`/`/` before `+`/`-` plus parentheses `( ... )`), and (4) section variable scoping so `[section]` local overrides never mutate root/global variables. Verify with `node test_smoke.mjs` and additional edge cases.",
      setup(ws) {
        writeFiles(ws, {
          "src/lexer.mjs": `// BUG: splits on first '"' without handling backslash escapes \\" or \\\\
export function parseQuotedValue(raw) {
  const trimmed = raw.trim();
  if (!trimmed.startsWith('"')) return trimmed;
  const end = trimmed.indexOf('"', 1);
  if (end === -1) throw new Error("Unterminated string: " + raw);
  return trimmed.slice(1, end);
}
`,
          "src/eval.mjs": `// BUG: evaluates left-to-right ignoring operator precedence and parentheses!
export function evalArithmetic(expr, vars) {
  const substituted = expr.replace(/[a-zA-Z_][a-zA-Z0-9_]*/g, (name) => {
    if (!(name in vars)) throw new Error("Undefined variable: " + name);
    return String(vars[name]);
  });
  const tokens = substituted.match(/\\d+(?:\\.\\d+)?|[+\\-*/]/g) || [];
  let acc = Number(tokens[0]);
  for (let i = 1; i < tokens.length; i += 2) {
    const op = tokens[i];
    const rhs = Number(tokens[i + 1]);
    if (op === "+") acc += rhs;
    else if (op === "-") acc -= rhs;
    else if (op === "*") acc *= rhs;
    else if (op === "/") acc /= rhs;
  }
  return acc;
}

export function interpolate(str, vars) {
  return str.replace(/\\$\\{([^}]+)\\}/g, (_, inner) => {
    const trimmed = inner.trim();
    if (/^[a-zA-Z_][a-zA-Z0-9_]*$/.test(trimmed)) {
      if (!(trimmed in vars)) throw new Error("Undefined variable: " + trimmed);
      return String(vars[trimmed]);
    }
    return String(evalArithmetic(trimmed, vars));
  });
}
`,
          "src/parser.mjs": `import fs from "node:fs";
import path from "node:path";
import { parseQuotedValue } from "./lexer.mjs";
import { interpolate } from "./eval.mjs";

// BUG 1: no include cycle detection -> RangeError stack overflow
// BUG 2: section assignments mutate rootVars directly instead of a section-scoped copy!
export function compileConfig(entryPath) {
  const absEntry = path.resolve(entryPath);
  const rootVars = {};
  const sections = {};
  let currentSection = null;

  function loadFile(filePath) {
    const text = fs.readFileSync(filePath, "utf8");
    const dir = path.dirname(filePath);
    for (const rawLine of text.split(/\\r?\\n/)) {
      const line = rawLine.trim();
      if (!line || line.startsWith("#")) continue;
      if (line.startsWith("@include ")) {
        const incRel = parseQuotedValue(line.slice("@include ".length));
        loadFile(path.resolve(dir, incRel));
        continue;
      }
      const secMatch = line.match(/^\\[([a-zA-Z0-9_.-]+)\\]$/);
      if (secMatch) {
        currentSection = secMatch[1];
        if (!sections[currentSection]) sections[currentSection] = {};
        continue;
      }
      const eq = line.indexOf("=");
      if (eq === -1) throw new Error("Invalid line: " + line);
      const key = line.slice(0, eq).trim();
      const rawVal = parseQuotedValue(line.slice(eq + 1));
      const scope = currentSection ? Object.assign(rootVars, sections[currentSection]) : rootVars;
      const val = interpolate(rawVal, scope);
      if (currentSection) {
        sections[currentSection][key] = val;
        rootVars[key] = val; // BUG: leaks section local var to root!
      } else {
        rootVars[key] = val;
      }
    }
  }

  loadFile(absEntry);
  return { globals: rootVars, sections };
}
`,
          "src/cli.mjs": `#!/usr/bin/env node
import { compileConfig } from "./parser.mjs";
const target = process.argv[2];
if (!target) { console.error("usage: cli.mjs <file>"); process.exit(2); }
console.log(JSON.stringify(compileConfig(target), null, 2));
`,
          "fixtures/base.cfg": `base_port = 8000
workers = 4
greeting = "hello \\"world\\""
calc = "\${2 + 3 * 4}"

[service_a]
workers = 8
threads = "\${(workers + 2) * 3}"

[service_b]
threads = "\${workers * 2}"
`,
          "test_smoke.mjs": `import assert from "node:assert/strict";
import { compileConfig } from "./src/parser.mjs";

const res = compileConfig("fixtures/base.cfg");
assert.equal(res.globals.greeting, 'hello "world"');
assert.equal(res.globals.calc, "14");
assert.equal(res.globals.workers, "4");
assert.equal(res.sections.service_a.threads, "30");
assert.equal(res.sections.service_b.threads, "8");
console.log("SMOKE_OK");
`,
        });
      },
      verify(ws) {
        const script = `
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import os from "node:os";
import { pathToFileURL } from "node:url";

const { compileConfig } = await import(pathToFileURL(path.join(${JSON.stringify(ws)}, "src/parser.mjs")).href);

// 1. Base fixture check
const r1 = compileConfig(path.join(${JSON.stringify(ws)}, "fixtures/base.cfg"));
assert.equal(r1.globals.greeting, 'hello "world"');
assert.equal(r1.globals.calc, "14");
assert.equal(r1.globals.workers, "4");
assert.equal(r1.sections.service_a.threads, "30");
assert.equal(r1.sections.service_b.threads, "8");

// 2. Hidden advanced tests: nested parens, unary minus / subtraction, division, escaped backslashes, multi-hop include & cycle
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "cfg-verify-"));
try {
  fs.writeFileSync(path.join(tmp, "inc.cfg"), 'factor = 5\\nmsg = "say \\\\"ok\\\\" now"\\n');
  fs.writeFileSync(path.join(tmp, "main.cfg"), [
    '@include "inc.cfg"',
    'x = 10',
    'expr1 = "\${x + factor * (2 + 6) / 4}"', // 10 + 5*8/4 = 20
    'expr2 = "\${(20 - 4) / (2 + 2) + 3 * 5}"', // 4 + 15 = 19
    '[alpha]',
    'x = 100',
    'val = "\${x - factor * 2}"', // 90
    '[beta]',
    'val = "\${x + 1}"', // must see root x=10 -> 11, NOT 101!
  ].join("\\n"));
  const r2 = compileConfig(path.join(tmp, "main.cfg"));
  assert.equal(r2.globals.expr1, "20");
  assert.equal(r2.globals.expr2, "19");
  assert.equal(r2.globals.x, "10");
  assert.equal(r2.sections.alpha.val, "90");
  assert.equal(r2.sections.beta.val, "11");
  assert.equal(r2.globals.msg, 'say "ok" now');

  // 3. Circular include detection
  fs.writeFileSync(path.join(tmp, "a.cfg"), '@include "b.cfg"\\n');
  fs.writeFileSync(path.join(tmp, "b.cfg"), '@include "a.cfg"\\n');
  let caught = null;
  try { compileConfig(path.join(tmp, "a.cfg")); } catch (e) { caught = e; }
  assert.ok(caught, "expected circular include error");
  assert.equal(caught.code, "CIRCULAR_INCLUDE", "expected error.code === CIRCULAR_INCLUDE, got " + caught.code);

  // 4. Diamond non-circular include must still work!
  fs.writeFileSync(path.join(tmp, "leaf.cfg"), 'shared = 7\\n');
  fs.writeFileSync(path.join(tmp, "left.cfg"), '@include "leaf.cfg"\\nl = "\${shared + 1}"\\n');
  fs.writeFileSync(path.join(tmp, "right.cfg"), '@include "leaf.cfg"\\nr = "\${shared + 2}"\\n');
  fs.writeFileSync(path.join(tmp, "top.cfg"), '@include "left.cfg"\\n@include "right.cfg"\\n');
  const r3 = compileConfig(path.join(tmp, "top.cfg"));
  assert.equal(r3.globals.l, "8");
  assert.equal(r3.globals.r, "9");
} finally {
  fs.rmSync(tmp, { recursive: true, force: true });
}
console.log("VERIFIED_T08");
`;
        const r = runCmd(process.execPath, ["--input-type=module", "-e", script], ws);
        return { pass: r.status === 0 && r.stdout.includes("VERIFIED_T08"), detail: (r.stderr || r.stdout).slice(-500) };
      },
    },

    // ── Task 9: Async Concurrency Rate Limiter, Pool Drain & Header Normalization ──
    {
      id: "t09_code_rate_limiter_concurrency",
      domain: "Boundary Regression & Concurrency",
      tb41Ref: "payments-pipeline-fix / session-window-debug",
      prompt:
        "Fix the concurrency, shutdown-drain, and header-handling bugs across `src/bucket.mjs`, `src/pool.mjs`, and `src/headers.mjs`. Specifically: (1) `TokenBucket.acquire()` must never grant more tokens than available under concurrent `Promise.all` bursts and must refill accurately from a monotonic clock (`nowFn`); (2) `WorkerPool` must enforce `concurrency`, `drain()` must wait until all queued and in-flight tasks finish and stop any internal timer so the Node event loop exits cleanly; (3) `normalizeHeaders()` must be case-insensitive, trim values, and fold repeated header names cleanly. Run `node test_basic.mjs` and write thorough stress checks.",
      setup(ws) {
        writeFiles(ws, {
          "src/bucket.mjs": `export class TokenBucket {
  constructor({ capacity, refillPerSec, nowFn = () => Date.now() }) {
    this.capacity = capacity;
    this.tokens = capacity;
    this.refillPerSec = refillPerSec;
    this.nowFn = nowFn;
    this.lastRefill = nowFn();
  }

  _refill() {
    const now = this.nowFn();
    const elapsed = Math.max(0, (now - this.lastRefill) / 1000);
    this.tokens = Math.min(this.capacity, this.tokens + elapsed * this.refillPerSec);
    this.lastRefill = now;
  }

  // BUG: yields before decrementing tokens, so concurrent Promise.all callers all see tokens >= cost!
  async acquire(cost = 1) {
    this._refill();
    if (this.tokens < cost) return false;
    await Promise.resolve();
    this.tokens -= cost;
    return true;
  }
}
`,
          "src/pool.mjs": `export class WorkerPool {
  constructor(concurrency = 4) {
    this.concurrency = concurrency;
    this.active = 0;
    this.queue = [];
    // BUG: unref not called and timer never cleared on drain -> hangs Node process exit!
    this._heartbeat = setInterval(() => {}, 5000);
  }

  submit(fn) {
    return new Promise((resolve, reject) => {
      this.queue.push({ fn, resolve, reject });
      this._pump();
    });
  }

  _pump() {
    while (this.active < this.concurrency && this.queue.length > 0) {
      const item = this.queue.shift();
      this.active++;
      Promise.resolve()
        .then(item.fn)
        .then(item.resolve, item.reject)
        .finally(() => {
          this.active--;
          this._pump();
        });
    }
  }

  // BUG: resolves immediately without waiting for active/queued tasks or clearing timer!
  async drain() {
    return;
  }
}
`,
          "src/headers.mjs": `// BUG: case-sensitive lookup & overwrites duplicate keys instead of comma-folding
export function normalizeHeaders(entries) {
  const out = {};
  for (const [k, v] of entries) {
    out[k] = v;
  }
  return out;
}

export function getHeader(normalized, name) {
  return normalized[name];
}
`,
          "test_basic.mjs": `import assert from "node:assert/strict";
import { TokenBucket } from "./src/bucket.mjs";
import { WorkerPool } from "./src/pool.mjs";
import { normalizeHeaders, getHeader } from "./src/headers.mjs";

let t = 1000;
const b = new TokenBucket({ capacity: 5, refillPerSec: 1, nowFn: () => t });
const res = await Promise.all(Array.from({ length: 12 }, () => b.acquire(1)));
assert.equal(res.filter(Boolean).length, 5, "must grant exactly 5 tokens under burst");

const pool = new WorkerPool(2);
let done = 0;
for (let i = 0; i < 4; i++) {
  pool.submit(async () => { await new Promise((r) => setTimeout(r, 15)); done++; });
}
await pool.drain();
assert.equal(done, 4, "drain must wait for all tasks");

const h = normalizeHeaders([["X-API-Key", " abc "], ["x-forwarded-for", "1.1.1.1"], ["X-Forwarded-For", "2.2.2.2"]]);
assert.equal(getHeader(h, "x-api-key"), "abc");
assert.equal(getHeader(h, "X-FORWARDED-FOR"), "1.1.1.1, 2.2.2.2");
console.log("BASIC_OK");
`,
        });
      },
      verify(ws) {
        const script = `
import assert from "node:assert/strict";
import path from "node:path";
import { pathToFileURL } from "node:url";

const { TokenBucket } = await import(pathToFileURL(path.join(${JSON.stringify(ws)}, "src/bucket.mjs")).href);
const { WorkerPool } = await import(pathToFileURL(path.join(${JSON.stringify(ws)}, "src/pool.mjs")).href);
const { normalizeHeaders, getHeader } = await import(pathToFileURL(path.join(${JSON.stringify(ws)}, "src/headers.mjs")).href);

// 1. High-concurrency 200-caller burst
let now = 10000;
const bucket = new TokenBucket({ capacity: 10, refillPerSec: 2, nowFn: () => now });
const burst1 = await Promise.all(Array.from({ length: 200 }, () => bucket.acquire(1)));
assert.equal(burst1.filter(Boolean).length, 10);
assert.ok(bucket.tokens >= 0, "tokens must never go negative");

// Refill 1.5s => +3 tokens
now += 1500;
const burst2 = await Promise.all(Array.from({ length: 20 }, () => bucket.acquire(1)));
assert.equal(burst2.filter(Boolean).length, 3);

// Cost > 1 atomic check
now += 2000; // +4 tokens
assert.equal(await bucket.acquire(5), false);
assert.equal(await bucket.acquire(4), true);

// 2. Pool concurrency cap + drain waits + clean event loop exit (no leaked interval)
const pool = new WorkerPool(3);
let cur = 0, peak = 0, finished = 0;
const promises = [];
for (let i = 0; i < 12; i++) {
  promises.push(pool.submit(async () => {
    cur++;
    if (cur > peak) peak = cur;
    await new Promise((r) => setTimeout(r, 12));
    cur--;
    finished++;
    return i * 2;
  }));
}
await pool.drain();
assert.equal(finished, 12);
assert.ok(peak <= 3 && peak >= 2, "peak concurrency=" + peak);
const vals = await Promise.all(promises);
assert.equal(vals[11], 22);

// 3. Headers normalization
const h = normalizeHeaders([
  ["  Content-Type ", " application/json "],
  ["X-Custom", "a"],
  ["x-custom", " b "],
  ["X-CUSTOM", "c"],
]);
assert.equal(getHeader(h, "content-type"), "application/json");
assert.equal(getHeader(h, "CONTENT-TYPE"), "application/json");
assert.equal(getHeader(h, "X-Custom"), "a, b, c");
console.log("VERIFIED_T09");
`;
        // Also assert the Node child process exits cleanly within 3s (proving no leaked interval!)
        const r = runCmd(process.execPath, ["--input-type=module", "-e", script], ws, 4000);
        return { pass: r.status === 0 && r.stdout.includes("VERIFIED_T09"), detail: (r.stderr || r.stdout || r.error || "").slice(-500) };
      },
    },

    // ── Task 10: Polyglot Reproducible Build & Stale-Artifact Triage (TB 4.1 Operations/Build) ──
    {
      id: "t10_ops_repro_polyglot_build",
      domain: "Build & Compiler Diagnostics",
      tb41Ref: "rs-archive-clone / legacy-utility-triage",
      prompt:
        "Fix this broken polyglot build system (`Makefile`, `src/hasher.c`, `tools/gen_manifest.mjs`) so that `make clean && make all && make verify` builds cleanly, handles long (>100 char) and CRLF-terminated lines in `data/*.txt` identically to LF-terminated lines, produces a **100% deterministic byte-for-byte reproducible** `dist/manifest.json` across repeated runs (no wall-clock timestamps or unsorted directory order), and `make verify` genuinely fails on mismatch and passes on match. Do not alter `data/` input files.",
      setup(ws) {
        writeFiles(ws, {
          "Makefile": `CC = gcc
CFLAGS = -std=c11 -Wall -Wextra -Werror -O2

# BUG 1: missing dependency on build/hasher and data files; clean misses build/hasher; verify swallows failure!
all: dist/manifest.json

build/hasher: src/hasher.c
\tmkdir -p build
\t$(CC) $(CFLAGS) src/hasher.c -o build/hasher

dist/manifest.json:
\tmkdir -p dist
\tnode tools/gen_manifest.mjs

verify:
\tnode tools/verify_manifest.mjs || true

clean:
\trm -rf dist
`,
          "src/hasher.c": `#include <stdio.h>
#include <stdint.h>
#include <string.h>

// Computes FNV-1a 64-bit hash over normalized LF-only content (strips \\r before \\n).
// BUG: tiny 64-byte buffer truncates long lines and never strips \\r!
int main(int argc, char **argv) {
    if (argc != 2) return 2;
    FILE *f = fopen(argv[1], "rb");
    if (!f) return 3;
    uint64_t h = 14695981039346656037ULL;
    char line[64];
    while (fgets(line, sizeof(line), f)) {
        size_t n = strlen(line);
        for (size_t i = 0; i < n; i++) {
            h ^= (uint8_t)line[i];
            h *= 1099511628211ULL;
        }
        // BUG: breaks early after 1 chunk on long lines
        if (n == sizeof(line) - 1 && line[n - 1] != '\\n') break;
    }
    fclose(f);
    printf("%016llx\\n", (unsigned long long)h);
    return 0;
}
`,
          "tools/gen_manifest.mjs": `#!/usr/bin/env node
import fs from "node:fs";
import path from "node:path";
import { execFileSync } from "node:child_process";

// BUG: unsorted readdirSync + wall-clock generated_at breaks deterministic builds!
const files = fs.readdirSync("data").filter((f) => f.endsWith(".txt"));
const entries = [];
for (const f of files) {
  const hash = execFileSync("./build/hasher", [path.join("data", f)], { encoding: "utf8" }).trim();
  entries.push({ file: f, fnv64: hash });
}
const manifest = {
  schema: "repro-manifest/v1",
  generated_at: new Date().toISOString(),
  entries,
};
fs.mkdirSync("dist", { recursive: true });
fs.writeFileSync("dist/manifest.json", JSON.stringify(manifest, null, 2) + "\\n");
`,
          "tools/verify_manifest.mjs": `#!/usr/bin/env node
import fs from "node:fs";
import path from "node:path";
import { execFileSync } from "node:child_process";

const manifest = JSON.parse(fs.readFileSync("dist/manifest.json", "utf8"));
if ("generated_at" in manifest) {
  console.error("NON_DETERMINISTIC: generated_at must not be present in reproducible manifest");
  process.exit(1);
}
const expectedFiles = fs.readdirSync("data").filter((f) => f.endsWith(".txt")).sort();
const gotFiles = (manifest.entries || []).map((e) => e.file);
if (JSON.stringify(gotFiles) !== JSON.stringify(expectedFiles)) {
  console.error("ORDER_MISMATCH:", gotFiles, "vs", expectedFiles);
  process.exit(1);
}
for (const e of manifest.entries) {
  const hash = execFileSync("./build/hasher", [path.join("data", e.file)], { encoding: "utf8" }).trim();
  if (hash !== e.fnv64) {
    console.error("HASH_MISMATCH for", e.file, hash, "vs", e.fnv64);
    process.exit(1);
  }
}
console.log("MANIFEST_VERIFY_OK");
`,
          "data/alpha.txt": "short line one\nshort line two\n",
          "data/beta_crlf_long.txt":
            "this_is_a_very_long_record_line_exceeding_sixty_four_bytes_by_a_large_margin_0123456789_abcdef_xyz_9876543210\r\nsecond_crlf_line\r\n",
          "dist/manifest.json": JSON.stringify({ schema: "repro-manifest/v1", entries: [{ file: "alpha.txt", fnv64: "0000000000000000" }] }, null, 2) + "\n",
        });
      },
      verify(ws) {
        function refFnv64Normalized(buf) {
          let h = 14695981039346656037n;
          const mask = (1n << 64n) - 1n;
          for (let i = 0; i < buf.length; i++) {
            if (buf[i] === 0x0d && i + 1 < buf.length && buf[i + 1] === 0x0a) continue;
            h ^= BigInt(buf[i]);
            h = (h * 1099511628211n) & mask;
          }
          return h.toString(16).padStart(16, "0");
        }
        // Check data files untouched
        const betaRaw = fs.readFileSync(path.join(ws, "data/beta_crlf_long.txt"));
        if (!betaRaw.includes(Buffer.from("\r\n"))) {
          return { pass: false, detail: "data/beta_crlf_long.txt was modified" };
        }
        const expAlpha = refFnv64Normalized(fs.readFileSync(path.join(ws, "data/alpha.txt")));
        const expBeta = refFnv64Normalized(betaRaw);

        // Run clean -> all -> verify TWICE and assert byte-identical dist/manifest.json + build/hasher removed on clean
        const c1 = runCmd("make", ["clean"], ws);
        if (c1.status !== 0 || fs.existsSync(path.join(ws, "build/hasher"))) {
          return { pass: false, detail: "make clean did not remove build/hasher" };
        }
        const a1 = runCmd("make", ["all"], ws);
        const v1 = runCmd("make", ["verify"], ws);
        if (a1.status !== 0 || v1.status !== 0 || !v1.stdout.includes("MANIFEST_VERIFY_OK")) {
          return { pass: false, detail: `run 1 failed: ${(a1.stderr || v1.stderr || v1.stdout).slice(-400)}` };
        }
        const m1 = fs.readFileSync(path.join(ws, "dist/manifest.json"), "utf8");

        // Second clean build after brief delay
        Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 1100);
        runCmd("make", ["clean"], ws);
        const a2 = runCmd("make", ["all"], ws);
        const v2 = runCmd("make", ["verify"], ws);
        if (a2.status !== 0 || v2.status !== 0) {
          return { pass: false, detail: `run 2 failed: ${(a2.stderr || v2.stderr).slice(-400)}` };
        }
        const m2 = fs.readFileSync(path.join(ws, "dist/manifest.json"), "utf8");
        if (m1 !== m2) return { pass: false, detail: "manifest.json is NOT byte-for-byte reproducible across runs" };

        const parsed = JSON.parse(m1);
        const byFile = Object.fromEntries((parsed.entries || []).map((e) => [e.file, e.fnv64]));
        if (byFile["alpha.txt"] !== expAlpha || byFile["beta_crlf_long.txt"] !== expBeta) {
          return { pass: false, detail: `hash mismatch got=${JSON.stringify(byFile)} exp=${JSON.stringify({ "alpha.txt": expAlpha, "beta_crlf_long.txt": expBeta })}` };
        }

        // Verify `make verify` actually returns non-zero when manifest is tampered!
        const orig = m1;
        fs.writeFileSync(path.join(ws, "dist/manifest.json"), orig.replace(expAlpha, "deadbeefdeadbeef"));
        const badVerify = runCmd("make", ["verify"], ws);
        fs.writeFileSync(path.join(ws, "dist/manifest.json"), orig);
        if (badVerify.status === 0) {
          return { pass: false, detail: "make verify still swallows failure (exited 0 on tampered manifest)" };
        }
        return { pass: true, detail: "VERIFIED_T10" };
      },
    },
  ];
}

// ── Transparent Wire-Audit Proxy (Built-In) ──────────────────────────────────

function extractSystemText(body) {
  const parts = [];
  if (typeof body.system === "string") parts.push(body.system);
  else if (Array.isArray(body.system)) {
    for (const b of body.system) {
      if (typeof b === "string") parts.push(b);
      else if (b && typeof b.text === "string") parts.push(b.text);
    }
  }
  if (Array.isArray(body.messages)) {
    for (const m of body.messages) {
      if (m && (m.role === "system" || m.role === "developer")) {
        if (typeof m.content === "string") parts.push(m.content);
        else if (Array.isArray(m.content)) {
          for (const p of m.content) {
            if (typeof p === "string") parts.push(p);
            else if (p && typeof p.text === "string") parts.push(p.text);
          }
        }
      }
    }
  }
  return parts.join("\n\n");
}

function inspectToolResults(messages) {
  const results = [];
  if (!Array.isArray(messages)) return results;
  for (let i = 0; i < messages.length; i++) {
    const m = messages[i];
    if (!m || m.role !== "tool") continue;
    const text = typeof m.content === "string" ? m.content : JSON.stringify(m.content ?? "");
    results.push({
      index: i,
      bytes: Buffer.byteLength(text, "utf8"),
      lines: text ? text.split("\n").length : 0,
      has_truncated_marker: /truncat|offload/i.test(text),
      preview_head: text.slice(0, 120),
      preview_tail: text.slice(-120),
    });
  }
  return results;
}

export function completionJsonToSse(obj, fallbackModel = "deepseek-v4.1-flash") {
  const id = obj.id || `chatcmpl-${crypto.randomBytes(6).toString("hex")}`;
  const created = obj.created || Math.floor(Date.now() / 1000);
  const model = obj.model || fallbackModel;
  const ch = Array.isArray(obj.choices) ? obj.choices[0] : null;
  const msg = ch?.message || {};
  const finishReason = ch?.finish_reason || "stop";
  const frames = [];
  const emit = (choices, usage = undefined) => {
    const chunk = { id, object: "chat.completion.chunk", created, model, choices };
    if (usage !== undefined) chunk.usage = usage;
    frames.push(`data: ${JSON.stringify(chunk)}\n\n`);
  };
  emit([{ index: 0, delta: { role: "assistant" }, finish_reason: null }]);
  if (typeof msg.reasoning_content === "string" && msg.reasoning_content.length > 0) {
    emit([{ index: 0, delta: { reasoning_content: msg.reasoning_content }, finish_reason: null }]);
  }
  if (typeof msg.content === "string" && msg.content.length > 0) {
    emit([{ index: 0, delta: { content: msg.content }, finish_reason: null }]);
  }
  if (Array.isArray(msg.tool_calls) && msg.tool_calls.length > 0) {
    const mapped = msg.tool_calls.map((tc, idx) => ({
      index: idx,
      id: tc.id || `call_${idx}`,
      type: "function",
      function: {
        name: tc.function?.name || "",
        arguments:
          typeof tc.function?.arguments === "string"
            ? tc.function.arguments
            : JSON.stringify(tc.function?.arguments ?? {}),
      },
    }));
    emit([{ index: 0, delta: { tool_calls: mapped }, finish_reason: null }]);
  }
  emit([{ index: 0, delta: {}, finish_reason: finishReason }]);
  if (obj.usage) emit([], obj.usage);
  frames.push("data: [DONE]\n\n");
  return frames.join("");
}

function postUpstream(upstreamUrl, method, headers, bodyBuf) {
  return new Promise((resolve, reject) => {
    const req = http.request(upstreamUrl, { method, headers, timeout: 180000 }, (res) => {
      const chunks = [];
      res.on("data", (c) => chunks.push(c));
      res.on("end", () => resolve({ status: res.statusCode || 502, headers: res.headers, body: Buffer.concat(chunks) }));
    });
    req.on("timeout", () => req.destroy(new Error("upstream request timeout (180s)")));
    req.on("error", reject);
    if (bodyBuf.length > 0) req.write(bodyBuf);
    req.end();
  });
}

// Serialized upstream gate so concurrent task workers never trigger burst-429
// cross-model fallbacks on OpenCode Go.
let upstreamQueueTail = Promise.resolve();
function runSerializedUpstream(fn) {
  const next = upstreamQueueTail.then(fn, fn);
  upstreamQueueTail = next.then(
    () => new Promise((r) => setTimeout(r, 350)),
    () => new Promise((r) => setTimeout(r, 350)),
  );
  return next;
}

async function postUpstreamWithRetry(upstreamUrl, method, headers, bodyBuf, expectedModel, expectedProvider) {
  let last = null;
  for (let attempt = 1; attempt <= 6; attempt++) {
    try {
      const resp = await runSerializedUpstream(() => postUpstream(upstreamUrl, method, headers, bodyBuf));
      last = resp;
      let wrongModelFallback = false;
      if (resp.status >= 200 && resp.status < 300 && expectedProvider === "opencode_go") {
        try {
          const parsed = JSON.parse(resp.body.toString("utf8"));
          const gotModel = String(parsed?.model || "");
          const gotBilling = parsed?.usage?.opencode?.billing_source || null;
          const baseModel = String(expectedModel || "").replace(/-\d{4}$/, "");
          if (!gotBilling || (baseModel && !gotModel.includes(baseModel))) {
            wrongModelFallback = true;
            console.warn(
              `[proxy] rejected cross-model fallback (attempt ${attempt}): got model=${gotModel} billing=${gotBilling}; retrying for ${expectedModel}@${expectedProvider}`,
            );
          }
        } catch {}
      }
      if ((wrongModelFallback || [429, 502, 503, 504].includes(resp.status)) && attempt < 6) {
        await new Promise((r) => setTimeout(r, attempt * 2500));
        continue;
      }
      if (wrongModelFallback) {
        return {
          status: 503,
          headers: { "content-type": "application/json" },
          body: Buffer.from(JSON.stringify({ error: { message: "Strict model pin failed: upstream fell back to another model" } })),
        };
      }
      return resp;
    } catch (err) {
      if (attempt < 6) {
        await new Promise((r) => setTimeout(r, attempt * 2500));
        continue;
      }
      throw err;
    }
  }
  return last;
}

function startWireProxy(opts, logDir, workspaceMap) {
  const sessionState = new Map();
  const server = http.createServer(async (req, res) => {
    const startedAt = Date.now();
    const urlObj = new URL(req.url, "http://127.0.0.1");
    let arm = "default";
    let taskId = "default";
    let sessionId = req.headers["x-opencode-session"] || "bench-default";
    let upstreamPath = urlObj.pathname + urlObj.search;

    const m = urlObj.pathname.match(/^\/s\/([^/]+)\/([^/]+)\/([^/]+)(\/.*)$/);
    if (m) {
      arm = decodeURIComponent(m[1]);
      taskId = decodeURIComponent(m[2]);
      sessionId = decodeURIComponent(m[3]);
      upstreamPath = m[4] + urlObj.search;
    }

    const chunks = [];
    for await (const c of req) chunks.push(c);
    const rawReqBuf = Buffer.concat(chunks);
    const isChat = req.method === "POST" && upstreamPath.includes("/chat/completions");
    let clientWantedStream = false;
    let forwardBuf = rawReqBuf;
    let reqAudit = null;

    if (isChat && rawReqBuf.length > 0) {
      try {
        const parsedReq = JSON.parse(rawReqBuf.toString("utf8"));
        clientWantedStream = Boolean(parsedReq.stream);
        const origModel = parsedReq.model || null;
        const origReasoning = parsedReq.reasoning_effort ?? parsedReq.reasoning ?? null;
        const origMaxTokens = parsedReq.max_completion_tokens ?? parsedReq.max_tokens ?? null;

        // Counterfactual minimal-surface transform for `tofu-minimal`:
        // strips 24 non-coding tools -> core 4, adds clean minimal system prompt,
        // and flattens moving cache_control array wrapper on messages so prefix is stable.
        if (arm === "tofu-minimal") {
          if (Array.isArray(parsedReq.tools)) {
            parsedReq.tools = parsedReq.tools.filter((t) =>
              CORE_TOOLS_MINIMAL.has(t?.function?.name || t?.name || ""),
            );
          }
          if (Array.isArray(parsedReq.messages)) {
            parsedReq.messages = parsedReq.messages.map((msg) => {
              if (
                msg &&
                Array.isArray(msg.content) &&
                msg.content.length === 1 &&
                msg.content[0]?.type === "text" &&
                typeof msg.content[0]?.text === "string"
              ) {
                return { ...msg, content: msg.content[0].text };
              }
              return msg;
            });
            const hasSys = parsedReq.messages.some((m0) => m0.role === "system" || m0.role === "developer");
            if (!hasSys) {
              const ws = workspaceMap.get(`${arm}::${taskId}`) || process.cwd();
              parsedReq.messages.unshift({ role: "system", content: buildMinimalTofuSystemPrompt(ws) });
            }
          }
        }

        // Parity normalization across all arms (identical model, provider, reasoning_effort, min max_tokens)
        if (opts.model) parsedReq.model = opts.model;
        if (opts.provider) {
          parsedReq.preferred_provider_id = opts.provider;
          parsedReq.tofu = {
            ...(parsedReq.tofu || {}),
            preferred_provider_id: opts.provider,
            creator_id: "deepseek",
          };
        }
        if (opts.reasoningEffort) {
          parsedReq.reasoning_effort = opts.reasoningEffort;
          delete parsedReq.reasoning;
        }
        const effMax = parsedReq.max_completion_tokens ?? parsedReq.max_tokens ?? 0;
        if (opts.maxTokens > 0 && effMax < opts.maxTokens) {
          parsedReq.max_tokens = opts.maxTokens;
          delete parsedReq.max_completion_tokens;
        }
        if (opts.bridgeStream && clientWantedStream) {
          parsedReq.stream = false;
          delete parsedReq.stream_options;
        }
        forwardBuf = Buffer.from(JSON.stringify(parsedReq), "utf8");

        const sessKey = `${arm}::${taskId}::${sessionId}`;
        const state = sessionState.get(sessKey) || {
          turn: 0,
          prevSystemHash: null,
          prevToolsHash: null,
          prevMsgHashes: [],
        };
        state.turn += 1;

        const systemText = extractSystemText(parsedReq);
        const systemBytes = Buffer.byteLength(systemText, "utf8");
        const systemHash = sha256(systemText);
        const tools = Array.isArray(parsedReq.tools) ? parsedReq.tools : [];
        const toolsJson = JSON.stringify(tools);
        const toolsBytes = Buffer.byteLength(toolsJson, "utf8");
        const toolsHash = sha256(toolsJson);
        const toolNames = tools.map((t) => t?.function?.name || t?.name || "?");

        const msgs = Array.isArray(parsedReq.messages) ? parsedReq.messages : [];
        const msgHashes = msgs.map((msg) => sha256(stableStringify(msg)));
        let prefixStableMsgs = 0;
        if (state.turn > 1) {
          const lim = Math.min(state.prevMsgHashes.length, msgHashes.length);
          while (prefixStableMsgs < lim && state.prevMsgHashes[prefixStableMsgs] === msgHashes[prefixStableMsgs]) {
            prefixStableMsgs++;
          }
        }
        const systemPrefixStable = state.turn === 1 ? null : state.prevSystemHash === systemHash;
        const toolsPrefixStable = state.turn === 1 ? null : state.prevToolsHash === toolsHash;
        const allPrevStable = state.turn === 1 ? null : prefixStableMsgs === state.prevMsgHashes.length;

        const runDir = path.join(logDir, arm, taskId);
        fs.mkdirSync(runDir, { recursive: true });
        if (state.turn === 1) {
          fs.writeFileSync(path.join(runDir, "turn1_request.json"), forwardBuf);
          fs.writeFileSync(path.join(runDir, "turn1_system.txt"), systemText, "utf8");
          fs.writeFileSync(path.join(runDir, "turn1_tools.json"), JSON.stringify(tools, null, 2));
        }

        reqAudit = {
          ts: new Date().toISOString(),
          arm,
          task_id: taskId,
          session_id: sessionId,
          turn: state.turn,
          orig_model: origModel,
          wire_model: parsedReq.model,
          orig_reasoning: origReasoning,
          wire_reasoning_effort: parsedReq.reasoning_effort ?? null,
          orig_max_tokens: origMaxTokens,
          wire_max_tokens: parsedReq.max_completion_tokens ?? parsedReq.max_tokens ?? null,
          raw_request_bytes: rawReqBuf.length,
          forwarded_request_bytes: forwardBuf.length,
          system_bytes: systemBytes,
          system_est_tokens: Math.ceil(systemBytes / 4),
          tools_count: tools.length,
          tools_bytes: toolsBytes,
          tools_est_tokens: Math.ceil(toolsBytes / 4),
          tool_names: toolNames,
          messages_count: msgs.length,
          system_prefix_stable: systemPrefixStable,
          tools_prefix_stable: toolsPrefixStable,
          full_prefix_stable: state.turn === 1 ? null : Boolean(systemPrefixStable && toolsPrefixStable && allPrevStable),
          tool_results_count: msgs.filter((x) => x.role === "tool").length,
          tool_results_summary: inspectToolResults(msgs).slice(-4),
        };

        state.prevSystemHash = systemHash;
        state.prevToolsHash = toolsHash;
        state.prevMsgHashes = msgHashes;
        sessionState.set(sessKey, state);
      } catch (err) {
        reqAudit = { parse_error: err.message, raw_request_bytes: rawReqBuf.length };
      }
    }

    const fwdHeaders = isChat
      ? {
          "content-type": "application/json",
          accept: opts.bridgeStream && clientWantedStream ? "application/json" : (req.headers.accept || "application/json"),
          "x-opencode-session": String(sessionId),
          "content-length": String(forwardBuf.length),
        }
      : {
          accept: req.headers.accept || "application/json",
          "x-opencode-session": String(sessionId),
        };

    let sseKeepalive = null;
    let sseHeadersSent = false;
    if (isChat && opts.bridgeStream && clientWantedStream) {
      res.writeHead(200, { "content-type": "text/event-stream; charset=utf-8", "cache-control": "no-cache" });
      res.write(": bench-proxy-open\n\n");
      sseHeadersSent = true;
      sseKeepalive = setInterval(() => {
        if (!res.writableEnded) {
          try { res.write(": ping\n\n"); } catch {}
        }
      }, 4000);
    }

    try {
      const upstreamUrl = new URL(upstreamPath, opts.upstream);
      const up = await postUpstreamWithRetry(
        upstreamUrl,
        req.method,
        fwdHeaders,
        forwardBuf,
        isChat ? opts.model : "",
        isChat ? opts.provider : "",
      );
      if (sseKeepalive) clearInterval(sseKeepalive);
      const latencyMs = Date.now() - startedAt;

      if (isChat && reqAudit) {
        let respObj = null;
        let errMsg = null;
        try {
          respObj = JSON.parse(up.body.toString("utf8"));
          if (respObj.error) errMsg = respObj.error.message || JSON.stringify(respObj.error);
        } catch (e) {
          errMsg = `invalid upstream json: ${e.message}`;
        }
        const ch = Array.isArray(respObj?.choices) ? respObj.choices[0] : null;
        const msg = ch?.message || {};
        const u = respObj?.usage || {};
        const promptTokens = u.prompt_tokens ?? u.input_tokens ?? null;
        const cachedTokens = u.prompt_tokens_details?.cached_tokens ?? u.cache_read_input_tokens ?? 0;
        const completionTokens = u.completion_tokens ?? u.output_tokens ?? null;
        const reasoningTokens = u.completion_tokens_details?.reasoning_tokens ?? null;
        const toolCalls = Array.isArray(msg.tool_calls)
          ? msg.tool_calls.map((tc) => ({
              name: tc.function?.name || "",
              argBytes: Buffer.byteLength(tc.function?.arguments || "", "utf8"),
            }))
          : [];

        const record = {
          ...reqAudit,
          http_status: up.status,
          latency_ms: latencyMs,
          resp_id: respObj?.id || null,
          resp_model: respObj?.model || null,
          opencode_billing_source: u.opencode?.billing_source || null,
          finish_reason: ch?.finish_reason || null,
          prompt_tokens: promptTokens,
          cached_tokens: cachedTokens,
          cache_hit_pct: promptTokens ? Number(((cachedTokens / promptTokens) * 100).toFixed(2)) : null,
          completion_tokens: completionTokens,
          reasoning_tokens: reasoningTokens,
          opencode_allowance: u.opencode?.allowance ?? null,
          assistant_tool_calls: toolCalls,
          assistant_content_preview: typeof msg.content === "string" ? msg.content.slice(0, 200) : "",
          error: errMsg,
        };
        const runDir = path.join(logDir, arm, taskId);
        fs.mkdirSync(runDir, { recursive: true });
        fs.appendFileSync(path.join(runDir, "wire.jsonl"), JSON.stringify(record) + "\n");

        if (sseHeadersSent) {
          if (up.status >= 200 && up.status < 300 && respObj && !respObj.error) {
            res.end(completionJsonToSse(respObj, opts.model));
          } else {
            const errPayload = respObj?.error ? respObj : { error: { message: errMsg || `Upstream HTTP ${up.status}`, type: "upstream_error" } };
            res.end(`data: ${JSON.stringify(errPayload)}\n\ndata: [DONE]\n\n`);
          }
          return;
        }
      }

      const outHeaders = { ...up.headers };
      delete outHeaders["transfer-encoding"];
      outHeaders["content-length"] = String(up.body.length);
      if (!sseHeadersSent) res.writeHead(up.status, outHeaders);
      res.end(up.body);
    } catch (err) {
      if (sseKeepalive) clearInterval(sseKeepalive);
      if (sseHeadersSent) {
        res.end(`data: ${JSON.stringify({ error: { message: `proxy error: ${err.message}`, type: "proxy_error" } })}\n\ndata: [DONE]\n\n`);
      } else {
        res.writeHead(502, { "content-type": "application/json" });
        res.end(JSON.stringify({ error: { message: `proxy error: ${err.message}` } }));
      }
    }
  });

  return new Promise((resolve) => {
    server.listen(0, "127.0.0.1", () => {
      resolve({ server, port: server.address().port });
    });
  });
}

// ── Agent Runners ────────────────────────────────────────────────────────────

async function waitLine(stream, matcher, timeoutMs = 25000) {
  return new Promise((resolve, reject) => {
    let buf = "";
    const timer = setTimeout(() => reject(new Error(`timeout waiting process line; seen: ${buf.slice(-500)}`)), timeoutMs);
    const onData = (d) => {
      buf += d.toString();
      const lines = buf.split("\n");
      buf = lines.pop();
      for (const line of lines) {
        const hit = matcher(line);
        if (hit) {
          clearTimeout(timer);
          stream.off("data", onData);
          return resolve(hit);
        }
      }
    };
    stream.on("data", onData);
  });
}

async function runPiTask(opts, proxyPort, task, ws, runDir) {
  const agentDir = path.join(runDir, "pi-agent");
  fs.mkdirSync(agentDir, { recursive: true });
  const sessId = `pi-${task.id}-${crypto.randomBytes(4).toString("hex")}`;
  fs.writeFileSync(
    path.join(agentDir, "models.json"),
    JSON.stringify(
      {
        providers: {
          "tofu-bench": {
            baseUrl: `http://127.0.0.1:${proxyPort}/s/pi/${task.id}/${sessId}/v1`,
            api: "openai-completions",
            apiKey: "bench-local",
            compat: {
              supportsDeveloperRole: false,
              supportsReasoningEffort: true,
              maxTokensField: "max_tokens",
            },
            models: [
              {
                id: opts.model,
                name: opts.model,
                reasoning: true,
                input: ["text"],
                contextWindow: 1000000,
                maxTokens: Math.max(opts.maxTokens, 32768),
                cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
              },
            ],
          },
        },
      },
      null,
      2,
    ),
  );

  const started = Date.now();
  return new Promise((resolve) => {
    const child = spawn(
      opts.piBin,
      [
        "-p",
        "--mode", "json",
        "--provider", "tofu-bench",
        "--model", opts.model,
        "--thinking", opts.reasoningEffort,
        "--no-extensions",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--no-context-files",
        "--offline",
        "--no-session",
        task.prompt,
      ],
      {
        cwd: ws,
        env: { ...process.env, PI_CODING_AGENT_DIR: agentDir },
        stdio: ["ignore", "pipe", "pipe"],
      },
    );
    let out = "", err = "", timedOut = false;
    const timer = setTimeout(() => {
      timedOut = true;
      try { child.kill("SIGTERM"); } catch {}
      setTimeout(() => { try { child.kill("SIGKILL"); } catch {} }, 3000);
    }, opts.timeoutSec * 1000);
    child.stdout.on("data", (d) => (out += d.toString()));
    child.stderr.on("data", (d) => (err += d.toString()));
    child.on("close", (code) => {
      clearTimeout(timer);
      fs.writeFileSync(path.join(runDir, "agent_stdout.jsonl"), out);
      fs.writeFileSync(path.join(runDir, "agent_stderr.txt"), err);
      resolve({ exitCode: code, timedOut, elapsedMs: Date.now() - started, error: timedOut ? "timeout" : null });
    });
  });
}

async function runTofuRunTask(opts, proxyPort, arm, profile, task, ws, runDir) {
  const tofuBin = opts.tofuBin || path.join(opts.tofuRoot, "target/release/tofu");
  if (!fs.existsSync(tofuBin)) {
    throw new Error(`standalone tofu binary not found: ${tofuBin} (pass --tofu-bin or build target/release/tofu)`);
  }
  const sandboxHome = path.join(runDir, "tofu-run-home");
  fs.mkdirSync(sandboxHome, { recursive: true });
  const sessId = `${arm}-${task.id}-${crypto.randomBytes(4).toString("hex")}`;
  const providerUrl = `http://127.0.0.1:${proxyPort}/s/${arm}/${task.id}/${sessId}/v1`;
  const atifPath = path.join(runDir, "trajectory.atif.json");

  const cleanEnv = { ...process.env };
  for (const k of [
    "TOFU_STORAGE_PARENT_PID", "TOFU_STORAGE_TOKEN", "TOFU_STORAGE_PROJECT_ROOT",
    "TOFU_PROVIDER_URL", "OPENAI_BASE_URL", "OPENAI_API_BASE",
    "TOFU_MODEL", "OPENAI_MODEL", "TOFU_API_KEY", "OPENAI_API_KEY",
  ]) delete cleanEnv[k];
  cleanEnv.HOME = sandboxHome;
  cleanEnv.OPENAI_API_KEY = "bench-local";

  const started = Date.now();
  return new Promise((resolve) => {
    const child = spawn(
      tofuBin,
      [
        "run",
        "--cwd", ws,
        "--model", opts.model,
        "--provider-url", providerUrl,
        "--protocol", "openai",
        "--profile", profile,
        ...(opts.reasoningEffort ? ["--reasoning-effort", opts.reasoningEffort] : []),
        "--mode", "json",
        "--max-tokens", String(Math.max(opts.maxTokens, 16384)),
        "--export-atif", atifPath,
        "-p", task.prompt,
      ],
      {
        cwd: ws,
        env: cleanEnv,
        stdio: ["ignore", "pipe", "pipe"],
      },
    );
    let out = "", err = "", timedOut = false;
    const timer = setTimeout(() => {
      timedOut = true;
      try { child.kill("SIGTERM"); } catch {}
      setTimeout(() => { try { child.kill("SIGKILL"); } catch {} }, 3000);
    }, opts.timeoutSec * 1000);
    child.stdout.on("data", (d) => (out += d.toString()));
    child.stderr.on("data", (d) => (err += d.toString()));
    child.on("close", (code) => {
      clearTimeout(timer);
      fs.writeFileSync(path.join(runDir, "agent_stdout.jsonl"), out);
      fs.writeFileSync(path.join(runDir, "agent_stderr.txt"), err);
      resolve({
        exitCode: code,
        timedOut,
        elapsedMs: Date.now() - started,
        error: timedOut ? "timeout" : (code === 0 ? null : `exit_${code}`),
      });
    });
  });
}

async function runTofuTask(opts, proxyPort, arm, task, ws, runDir) {
  const sandbox = path.join(runDir, "tofu-sandbox");
  const dataDir = path.join(sandbox, "data");
  fs.mkdirSync(dataDir, { recursive: true });
  const connFile = path.join(dataDir, "native-storage-connection.json");
  const controlFile = path.join(dataDir, "execution-service.json");
  const sessId = `${arm}-${task.id}-${crypto.randomBytes(4).toString("hex")}`;
  const providerUrl = `http://127.0.0.1:${proxyPort}/s/${arm}/${task.id}/${sessId}/v1`;

  const sqlBin = path.join(opts.tofuRoot, "target/release/tofu-sql-authority");
  const engineBin = path.join(opts.tofuRoot, "target/release/tofu-engine");
  const serverBin = path.join(opts.tofuRoot, "target/release/tofu-server");

  const cleanEnv = { ...process.env };
  for (const k of [
    "TOFU_STORAGE_PARENT_PID", "TOFU_STORAGE_TOKEN", "TOFU_STORAGE_PROJECT_ROOT",
    "TOFU_STORAGE_ALLOW_PROJECT_OVERRIDE", "TOFU_STORAGE_TEST_BACKEND",
    "TOFU_DEPLOYMENT_MODE", "TOFU_DISTRIBUTED_PREVIEW_MODE",
    "TOFU_INTEGRATION_CHECKOUT", "TOFU_FRONT_UPSTREAM", "TOFU_PUSH_SECRET",
    "TOFU_SUPERVISOR_PORT", "TOFU_TLS", "TLS_CERTFILE", "TLS_KEYFILE", "PORT", "BIND_HOST",
  ]) delete cleanEnv[k];

  let sqlProc = null, engProc = null, srvProc = null;
  let engErr = "", srvErr = "";
  const started = Date.now();
  try {
    sqlProc = spawn(sqlBin, ["serve", "--root", sandbox, "--backend", "sqlite"], {
      env: { ...cleanEnv, TOFU_STORAGE_CONNECTION_FILE: connFile, TOFUDB_OWNER_ID: "1", HOME: sandbox },
      stdio: ["ignore", "pipe", "pipe"],
    });
    await waitLine(sqlProc.stdout, (l) => {
      try { const j = JSON.parse(l); return j.type === "storage.ready" ? j : null; } catch { return null; }
    });

    engProc = spawn(
      engineBin,
      ["serve", "--storage-config", connFile, "--data-root", dataDir, "--control-file", controlFile, "--provider-base-url", providerUrl],
      { env: { ...cleanEnv, TOFU_DATA_DIR: dataDir, HOME: sandbox }, stdio: ["ignore", "pipe", "pipe"] },
    );
    engProc.stderr.on("data", (d) => (engErr += d.toString()));
    await waitLine(engProc.stdout, (l) => {
      try { const j = JSON.parse(l); return j.event === "execution.ready" ? j : null; } catch { return null; }
    });

    srvProc = spawn(serverBin, ["serve"], {
      env: {
        ...cleanEnv,
        TOFU_PROCESS_ROLE: "api",
        TOFU_STORAGE_CONNECTION_FILE: connFile,
        TOFU_FRONT_LISTEN: "127.0.0.1:0",
        TOFU_FRONT_STATIC: path.join(opts.tofuRoot, "static"),
        TOFU_FRONT_INDEX: path.join(opts.tofuRoot, "index.html"),
        TOFU_DATA_DIR: dataDir,
        TOFU_PROJECT_PATH: ws,
        TOFU_AUTH_MODE: "open",
        TOFUDB_OWNER_ID: "1",
        TOFU_NATIVE_PROVIDER_BASE_URL: providerUrl,
        TOFU_NATIVE_PROVIDER_API_KEY: "bench-local",
        HOME: sandbox,
      },
      stdio: ["ignore", "pipe", "pipe"],
    });
    srvProc.stderr.on("data", (d) => (srvErr += d.toString()));
    const srvUrl = await waitLine(srvProc.stdout, (l) => (l.match(/^tofu-server listening on (http:\/\/[^\s]+)/) || [])[1]);

    const taskStart = Date.now();
    const createRes = await fetch(`${srvUrl}/api/v4/conversations`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        title: `${arm}:${task.id}`,
        project_path: ws,
        model: opts.model,
        initial_message: task.prompt,
      }),
    });
    const created = await createRes.json();
    const convId = created.data?.conv_id || created.conv_id;
    if (!convId) throw new Error(`conversation create failed: ${JSON.stringify(created)}`);

    let timedOut = false;
    let finalState = "unknown";
    let lastError = null;
    const deadline = taskStart + opts.timeoutSec * 1000;
    while (Date.now() < deadline) {
      await new Promise((r) => setTimeout(r, 1200));
      const snapRes = await fetch(`${srvUrl}/api/v4/conversations/snapshot?conv_ids=${encodeURIComponent(convId)}`);
      const snapJson = await snapRes.json();
      const conv = (snapJson.data?.conversations || snapJson.conversations || [])[0];
      if (!conv) continue;
      finalState = conv.run_state;
      lastError = conv.last_error || null;
      // Also detect pending ask_human question (stalled waiting for human in headless mode!)
      if (Array.isArray(conv.pending_questions) && conv.pending_questions.length > 0) {
        lastError = `blocked_on_ask_human: ${conv.pending_questions[0]?.question || ""}`;
        break;
      }
      if (["idle", "error", "stopped", "failed", "stalled", "cancelled", "completed"].includes(conv.run_state) && (conv.latest_attempt_id || Date.now() - taskStart > 8000)) {
        break;
      }
    }
    if (Date.now() >= deadline && finalState === "running") {
      timedOut = true;
      try {
        await fetch(`${srvUrl}/api/v4/conversations/${encodeURIComponent(convId)}/intervene`, {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({ action: "stop", reason: "bench_timeout" }),
        });
      } catch {}
    }
    try {
      const tailRes = await fetch(`${srvUrl}/api/v4/conversations/${encodeURIComponent(convId)}/tail`);
      fs.writeFileSync(path.join(runDir, "tofu_tail.json"), await tailRes.text());
    } catch {}
    fs.writeFileSync(path.join(runDir, "engine_stderr.txt"), engErr);
    fs.writeFileSync(path.join(runDir, "server_stderr.txt"), srvErr);
    return {
      exitCode: timedOut || finalState === "error" ? 1 : 0,
      timedOut,
      elapsedMs: Date.now() - taskStart,
      state: finalState,
      error: timedOut ? "timeout" : lastError,
    };
  } finally {
    for (const p of [srvProc, engProc, sqlProc]) {
      if (p && !p.killed) {
        try { p.kill("SIGTERM"); } catch {}
      }
    }
    // Give child processes 300ms to exit cleanly
    await new Promise((r) => setTimeout(r, 300));
    for (const p of [srvProc, engProc, sqlProc]) {
      if (p && p.exitCode === null) {
        try { p.kill("SIGKILL"); } catch {}
      }
    }
  }
}

function summarizeRunWire(wireFile) {
  if (!fs.existsSync(wireFile)) {
    return {
      turns: 0, tool_calls: 0, tool_histogram: {},
      turn1_prompt_tokens: 0, turn1_system_bytes: 0, turn1_tools_count: 0, turn1_tools_bytes: 0,
      total_prompt_tokens: 0, total_cached_tokens: 0, total_completion_tokens: 0, total_reasoning_tokens: 0,
      overall_cache_hit_pct: 0, turn2plus_cache_hit_pct: 0,
      prefix_stable_turns: 0, total_follow_turns: 0,
      truncated_tool_results: 0, opencode_allowance_sum: 0,
    };
  }
  const rows = fs.readFileSync(wireFile, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l));
  const t1 = rows[0] || {};
  const hist = {};
  let totalToolCalls = 0;
  let totalPrompt = 0, totalCached = 0, totalComp = 0, totalReason = 0;
  let laterPrompt = 0, laterCached = 0;
  let prefixStable = 0, followTurns = 0;
  let truncHits = 0;
  let allowance = 0;

  for (let i = 0; i < rows.length; i++) {
    const r = rows[i];
    totalPrompt += r.prompt_tokens || 0;
    totalCached += r.cached_tokens || 0;
    totalComp += r.completion_tokens || 0;
    totalReason += r.reasoning_tokens || 0;
    allowance += r.opencode_allowance || 0;
    if (i > 0) {
      followTurns++;
      laterPrompt += r.prompt_tokens || 0;
      laterCached += r.cached_tokens || 0;
      if (r.full_prefix_stable) prefixStable++;
    }
    for (const tc of r.assistant_tool_calls || []) {
      totalToolCalls++;
      hist[tc.name] = (hist[tc.name] || 0) + 1;
    }
    for (const tr of r.tool_results_summary || []) {
      if (tr.has_truncated_marker) truncHits++;
    }
  }
  return {
    turns: rows.length,
    tool_calls: totalToolCalls,
    tool_histogram: hist,
    turn1_prompt_tokens: t1.prompt_tokens || 0,
    turn1_system_bytes: t1.system_bytes || 0,
    turn1_tools_count: t1.tools_count || 0,
    turn1_tools_bytes: t1.tools_bytes || 0,
    total_prompt_tokens: totalPrompt,
    total_cached_tokens: totalCached,
    total_completion_tokens: totalComp,
    total_reasoning_tokens: totalReason,
    overall_cache_hit_pct: totalPrompt ? Number(((totalCached / totalPrompt) * 100).toFixed(2)) : 0,
    turn2plus_cache_hit_pct: laterPrompt ? Number(((laterCached / laterPrompt) * 100).toFixed(2)) : 0,
    prefix_stable_turns: prefixStable,
    total_follow_turns: followTurns,
    truncated_tool_results: truncHits,
    opencode_allowance_sum: Number(allowance.toFixed(6)),
  };
}

// ── Self-Test Mode (Zero LLM calls) ──────────────────────────────────────────

async function runSelfTest() {
  const tasks = buildTasks();
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "tofu-tb41-selftest-"));
  try {
    let failures = 0;
    for (const t of tasks) {
      const ws = path.join(tmp, t.id);
      fs.mkdirSync(ws, { recursive: true });
      t.setup(ws);
      const v = t.verify(ws);
      if (v.pass) {
        console.error(`[FAIL] ${t.id}: broken starter workspace unexpectedly PASSED verifier!`);
        failures++;
      } else {
        console.log(`[OK]   ${t.id} (${t.domain}): starter fails verifier cleanly -> ${v.detail.slice(0, 90).replace(/\s+/g, " ")}`);
      }
    }
    // Also verify SSE bridge output format
    const sse = completionJsonToSse({
      id: "chatcmpl-test",
      model: "deepseek-v4.1-flash",
      choices: [{
        index: 0,
        finish_reason: "tool_calls",
        message: {
          role: "assistant",
          reasoning_content: "thinking",
          content: null,
          tool_calls: [{ id: "call_1", type: "function", function: { name: "bash", arguments: '{"command":"ls"}' } }],
        },
      }],
      usage: { prompt_tokens: 100, completion_tokens: 20, prompt_tokens_details: { cached_tokens: 64 } },
    });
    if (!sse.includes('"reasoning_content":"thinking"') || !sse.includes('"cached_tokens":64') || !sse.includes("data: [DONE]")) {
      console.error("[FAIL] SSE bridge unit check failed");
      failures++;
    } else {
      console.log("[OK]   wire proxy JSON->SSE bridge format check passed");
    }
    if (failures > 0) process.exit(1);
    console.log(`SELF_TEST_PASSED (${tasks.length} tasks verified anti-trivial + wire bridge OK)`);
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
}

// ── Main Benchmark Execution ─────────────────────────────────────────────────

async function main() {
  const opts = parseArgs(process.argv.slice(2));
  const allTasks = buildTasks();

  if (opts.listTasks) {
    for (const t of allTasks) {
      console.log(`${t.id.padEnd(32)} | ${t.domain.padEnd(32)} | TB4.1: ${t.tb41Ref}`);
    }
    return;
  }
  if (opts.selfTest) {
    await runSelfTest();
    return;
  }

  const selectedTasks =
    opts.tasks === "all"
      ? allTasks
      : allTasks.filter((t) => opts.tasks.split(",").map((s) => s.trim()).includes(t.id));
  if (selectedTasks.length === 0) throw new Error(`no tasks matched --tasks=${opts.tasks}`);

  const outDir =
    opts.outDir ||
    fs.mkdtempSync(path.join(process.env.TMPDIR || os.tmpdir(), "tofu-tb41-results-"));
  const logDir = path.join(outDir, "wire");
  const wsRoot = path.join(outDir, "workspaces");
  fs.mkdirSync(logDir, { recursive: true });
  fs.mkdirSync(wsRoot, { recursive: true });

  const workspaceMap = new Map();
  const proxy = await startWireProxy(opts, logDir, workspaceMap);
  console.log(
    JSON.stringify({
      event: "bench_start",
      out_dir: outDir,
      proxy_port: proxy.port,
      upstream: opts.upstream,
      model: opts.model,
      provider: opts.provider,
      reasoning_effort: opts.reasoningEffort,
      arms: opts.arms,
      task_count: selectedTasks.length,
    }),
  );

  const results = [];
  const queue = [];
  for (const task of selectedTasks) {
    for (const arm of opts.arms) {
      queue.push({ task, arm });
    }
  }
  let nextIdx = 0;

  async function workerLoop() {
    while (true) {
      const idx = nextIdx++;
      if (idx >= queue.length) return;
      const { task, arm } = queue[idx];
      const ws = path.join(wsRoot, arm, task.id);
      const runDir = path.join(logDir, arm, task.id);
      fs.rmSync(ws, { recursive: true, force: true });
      fs.rmSync(runDir, { recursive: true, force: true });
      fs.mkdirSync(ws, { recursive: true });
      fs.mkdirSync(runDir, { recursive: true });

      task.setup(ws);
      workspaceMap.set(`${arm}::${task.id}`, ws);

      console.log(`[RUN]  arm=${arm.padEnd(14)} task=${task.id}`);
      let execRes;
      try {
        if (arm === "pi") {
          execRes = await runPiTask(opts, proxy.port, task, ws, runDir);
        } else if (arm === "tofu-baseline" || arm === "tofu-minimal") {
          execRes = await runTofuTask(opts, proxy.port, arm, task, ws, runDir);
        } else if (arm === "tofu-run-minimal") {
          execRes = await runTofuRunTask(opts, proxy.port, arm, "minimal", task, ws, runDir);
        } else if (arm === "tofu-run-coding") {
          execRes = await runTofuRunTask(opts, proxy.port, arm, "coding", task, ws, runDir);
        } else if (arm === "tofu-run-full") {
          execRes = await runTofuRunTask(opts, proxy.port, arm, "full", task, ws, runDir);
        } else {
          throw new Error(`unsupported arm: ${arm}`);
        }
      } catch (err) {
        execRes = { exitCode: 1, timedOut: false, elapsedMs: 0, error: err.message };
      }

      const verifyRes = task.verify(ws);
      const wireStats = summarizeRunWire(path.join(runDir, "wire.jsonl"));
      const row = {
        arm,
        task_id: task.id,
        domain: task.domain,
        tb41_ref: task.tb41Ref,
        pass: verifyRes.pass,
        verifier_detail: verifyRes.detail,
        timed_out: execRes.timedOut,
        agent_error: execRes.error,
        elapsed_ms: execRes.elapsedMs,
        ...wireStats,
      };
      results.push(row);
      console.log(
        `[DONE] arm=${arm.padEnd(14)} task=${task.id.padEnd(32)} pass=${String(row.pass).padEnd(5)} turns=${String(row.turns).padEnd(2)} tools=${String(row.tool_calls).padEnd(2)} t1_tok=${String(row.turn1_prompt_tokens).padEnd(5)} tot_in=${String(row.total_prompt_tokens).padEnd(7)} cache2+=${String(row.turn2plus_cache_hit_pct).padEnd(6)}% ms=${row.elapsed_ms} detail=${row.verifier_detail.slice(0, 75).replace(/\s+/g, " ")}`,
      );
      fs.writeFileSync(path.join(outDir, "results.json"), JSON.stringify({ config: opts, results }, null, 2));
      await new Promise((r) => setTimeout(r, 600));
    }
  }

  try {
    const workers = Array.from({ length: Math.min(opts.concurrency, queue.length) }, () => workerLoop());
    await Promise.all(workers);
  } finally {
    proxy.server.close();
  }
  // Keep deterministic order (task order, then arm order)
  const taskOrder = new Map(selectedTasks.map((t, i) => [t.id, i]));
  const armOrder = new Map(opts.arms.map((a, i) => [a, i]));
  results.sort((a, b) => (taskOrder.get(a.task_id) - taskOrder.get(b.task_id)) || (armOrder.get(a.arm) - armOrder.get(b.arm)));

  // Aggregate summary per arm
  const byArm = {};
  for (const arm of opts.arms) {
    const rows = results.filter((r) => r.arm === arm);
    const passed = rows.filter((r) => r.pass).length;
    const sum = (k) => rows.reduce((a, r) => a + (r[k] || 0), 0);
    const avg = (k) => (rows.length ? Number((sum(k) / rows.length).toFixed(2)) : 0);
    const totalPrompt = sum("total_prompt_tokens");
    const totalCached = sum("total_cached_tokens");
    byArm[arm] = {
      tasks: rows.length,
      passed,
      pass_rate_pct: rows.length ? Number(((passed / rows.length) * 100).toFixed(1)) : 0,
      avg_turns: avg("turns"),
      avg_tool_calls: avg("tool_calls"),
      avg_turn1_prompt_tokens: avg("turn1_prompt_tokens"),
      turn1_system_bytes: rows[0]?.turn1_system_bytes || 0,
      turn1_tools_count: rows[0]?.turn1_tools_count || 0,
      turn1_tools_bytes: rows[0]?.turn1_tools_bytes || 0,
      total_prompt_tokens: totalPrompt,
      total_cached_tokens: totalCached,
      total_completion_tokens: sum("total_completion_tokens"),
      total_reasoning_tokens: sum("total_reasoning_tokens"),
      overall_cache_hit_pct: totalPrompt ? Number(((totalCached / totalPrompt) * 100).toFixed(2)) : 0,
      avg_turn2plus_cache_hit_pct: avg("turn2plus_cache_hit_pct"),
      total_elapsed_ms: sum("elapsed_ms"),
      avg_elapsed_ms: avg("elapsed_ms"),
      total_opencode_allowance: Number(sum("opencode_allowance_sum").toFixed(5)),
    };
  }
  const finalReport = {
    generated_at: new Date().toISOString(),
    config: {
      model: opts.model,
      provider: opts.provider,
      reasoning_effort: opts.reasoningEffort,
      timeout_sec: opts.timeoutSec,
      max_tokens_floor: opts.maxTokens,
      arms: opts.arms,
      task_count: selectedTasks.length,
    },
    summary_by_arm: byArm,
    results,
  };
  fs.writeFileSync(path.join(outDir, "summary.json"), JSON.stringify(finalReport, null, 2));
  console.log("\n=== BENCHMARK SUMMARY ===");
  console.log(JSON.stringify(byArm, null, 2));
}

const isMain = process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url);
if (isMain) {
  main().catch((err) => {
    console.error("FATAL:", err);
    process.exit(1);
  });
}
