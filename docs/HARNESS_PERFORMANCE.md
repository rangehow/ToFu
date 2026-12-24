# Harness performance

What the agent harness itself costs per model round, measured with the model
removed, and how that compares with the reference harnesses (codex,
claude-code, opencode, pi). Owner of the method: benchmarks/ (retired to git history).
This document is the current baseline, the hotspot list and the targets that
optimization work is judged against.

## Method

*python3 benchmarks/ [--smoke] [--references all]* (retired to git history)

- **Model removed.** `stub_provider` answers every request at once (with
  `TCP_NODELAY`, as provider front ends send) from a
  script on all three wire faces Tofu and the references speak (Chat
  Completions, Responses, Anthropic Messages). A marker in the user message
  (`[harness-perf scenario=S rounds=N session=ID]`) selects the script; round
  k is the number of tool calls already in the history. The stub records each
  request's monotonic arrival and finish, body bytes, rendered prompt and its
  common prefix with the same session's previous request.
- **Tofu as deployed.** The driver boots, in a private 0700 root on local
  disk, the native TofuDB engine (pinned copy of `$TOFUDB_BIN`), the execution
  host through the production `ExecutionService`, and `tofu-server` as the API
  host (`TOFU_PROCESS_ROLE=api`, `TOFU_RUN_SERVER=1`, free ports). The owner's
  only model route is an Anthropic connection to the stub. Turns enter through
  `POST /api/v4/conversations/<id>/turns`, as the browser sends them. The live
  store, the running Tofu and its manager are never touched; the run stops
  every process it started.
- **Scenarios** (each harness gets the same script; tool arguments vary per
  round so no loop breaker sees a repeated call):

  | scenario | rounds | tool per round |
  |---|---|---|
  | `chat` | 0 | none: one request, answer `done` |
  | `true` | 1 | shell tool running `true` (Tofu `run_command`, codex `exec_command`, claude `Bash`, opencode/pi `bash`) |
  | `noop` | N | plan tool where offered (codex `update_plan`, claude `TaskCreate`, opencode `todowrite`); otherwise a one-line file read (Tofu `read_files`: its `todo_write` is Tool-Search deferred; pi `read`) |
  | `shell` | N | shell tool running `echo r<k>` |

  `true` is one round because Tofu's loop breaker stops a repeated no-op
  command by design.
- **Metrics.** TTFR: user message to first provider request (Tofu: from the
  HTTP POST; references: from process launch, so their figure includes CLI
  start-up). Round overhead: provider response finished to next provider
  request; it contains the whole tool round trip. Split into the first tool
  round of a Turn and steady state. Settle: last response finished to the
  attempt's durable `settledAt` (references: process exit). Request bytes,
  approximate tokens (chars/4), growth per round, prefix ratio (common prefix
  over the previous request; 1.0 is append-only, a full prompt-cache hit) and
  prefix breaks. RSS and CPU of the API host, execution host and engine at idle
  and under N concurrent sessions; CPU per model request. Cold start of
  storage, execution host and API host (full mode restarts the API host four
  more times). Tofu's own `[TurnTraceSummary]` split and harness intervention
  log markers per phase.
- **Profiles.** py-spy (100 Hz, non-idle threads) of both hosts over the
  sequential phases and the concurrent phase: raw folded stacks and flamegraph
  SVGs beside the report, plus stage attribution (`STAGES` in `run`).
- **Shapes.** Smoke: 3 chat, 3 `true`, 1×8-round `noop`/`shell`, 4 concurrent
  sessions, 1 run per reference scenario. Full: 10 chat, 10 `true`, 3×20-round
  `noop`/`shell`, 20 concurrent sessions × 2 Turns × 20 rounds, 3 runs per
  reference scenario. These are measurement design, not product settings.
- **Outputs.** `<out>/<run-id>/report.{json,md}`, `*.folded`, `*.svg`
  (default `output/harness_perf/`).
- **CI smoke.** `--smoke` takes about 35 s for Tofu alone and about 60 s with
  `--references all` on this host (requires `$TOFUDB_BIN`; references require
  the evaluation artifacts listed in `references`). The pure parts are
  specified by the owning crate's test suite.

Reference harness set-up (`references`): versions from the
takeover-smoke-20261117 artifacts (codex 0.148.0, claude-code 2.1.207,
opencode 1.19.0, pi 1.4.0), private HOME, all approvals bypassed, every
non-loopback connection refused through a dead proxy (`127.0.0.1:9`).
Codex background calls to github.com/chatgpt.com and opencode's npm registry
call fail at once; no run waits on a network timeout. All four could be
pointed at the stub; none needed its own fake-provider mode.

## Baseline (2026-11-17)

Run `baseline-20261117` (full; suite at `d960d30487`, product at
`68e87e704b`), host `codelab-prod-617731514-89728106-9h7mn`: 180 CPUs (`os.cpu_count()` 58
visible to the run), load average 25.7 at start and 18.8 at end, the live Tofu
running beside it. Artifacts:
`output/harness_perf/baseline-20261117/` in the canonical checkout. Values are
median / p95 (n). Shared-host clocks vary by up to 2x between runs; compare
fresh alternating runs, not single numbers.

### Per round, one session

| metric | Tofu | codex | claude-code | opencode | pi | best |
|---|---|---|---|---|---|---|
| round overhead `noop`, ms | 77.6 / 84.4 (60) | **37.7** / 40.7 (60) | 50.1 / 62.7 | 74.6 / 79.3 | 43.9 / 45.7 | codex |
| round overhead `shell` (`echo`), ms | 89.3 / 535 (60) | 68.0 / 76.7 | 61.8 / 89.5 | 48.9 / 64.7 | **47.9** / 50.0 | pi |
| tool round trip `run_command true`, ms | 285 / 315 (10) | 189 / 189 (3) | 167 / 168 | 112 / 125 | **21.4** / 21.6 | pi |
| first tool round of a Turn (`shell`), ms | 83.1 / 84.6 (3) | | | | | |
| TTFR, ms | 102 / 120 (10) from POST | **170** / 260 from launch | 444 / 514 | 1965 / 2042 | 384 / 386 | (not comparable: Tofu is a warm server) |
| settle after last response, ms | **14.3** / 17.3 (10) | 44 (exit) | 70 | 111 | 31 | Tofu |
| CPU per model request, ms | 113 exec host + 51 engine + 2 API (20 sessions) | 84 | 61 | 264 | **34** | pi (reference figures include process start-up) |

### Request size and prompt-cache prefix

| metric | Tofu | codex | claude-code | opencode | pi |
|---|---|---|---|---|---|
| round-0 body, bytes | 71,023 (chat) – 76,613 | 42,482 | 80,655 | 31,122 | **6,481** |
| round-0 prompt, ≈tokens | 17,400 – 18,800 | | | | |
| growth per tool round, bytes | 313 (`shell`/`noop`), 887 (`true`) | 466 – 528 | 341 – 407 | 282 – 428 | **282 – 285** |
| prefix ratio (median) | 1.0 | 1.0 | 1.0 (0.905 `true`) | 1.0 | 1.0 |
| prefix breaks | **0 of 930** compared requests | 0 | 3 – 12 per 60 | 0 | 0 |

Tofu's request is append-only in every recorded round: no prompt-cache
breaks.

### Concurrency (20 sessions, `shell`, 2 Turns × 20 rounds each)

| metric | 1 session | 20 sessions |
|---|---|---|
| round overhead, ms | 89.3 / 535 | **2,029 / 2,866** (800) |
| TTFR, ms | 125 | 2,479 / 3,714 (40) |
| settle, ms | 25 | 173 / 562 |
| execution host CPU | | **1.03 cores** (one interpreter, saturated) |

References run one process per session, so their per-round overhead does not
depend on the number of sessions.

### Resources and start-up

| | API host | execution host | engine |
|---|---|---|---|
| idle RSS, MB | 132 | 213 | 31 |
| idle CPU, cores | 0.039 | 0.002 | 0.005 |
| 20 sessions RSS mean / max, MB | 134 / 134 | 623 / 886 | **1,106 / 1,856** |
| 20 sessions CPU, cores | 0.021 | 1.029 | 0.467 |
| cold start to ready, s | 2.2 – 4.2 (5 starts; median 2.5) | 14.4 | 0.7 |

Reference peak RSS per session: pi 123–139 MB, codex 137–166 MB, claude-code
293 MB, opencode 609–673 MB. Reference time to first request from launch is
in the TTFR row.

Tofu's own clock (`[TurnTraceSummary]` medians per Turn, 21-round `shell`):
total 3,137 ms = llm 519 + tool 1,830 + orchestration 843 (round prep 393,
round settle 325, start-up 75). The `llm` share is harness time too: the stub
answers in under 1 ms.

## Hotspots (ranked)

Evidence: `concurrent20-execution_host.folded` (8,300 samples) and
`sequential-execution_host.folded` (1,220 samples) in the baseline directory;
shares are of non-idle samples, self time unless marked inclusive.

1. **Throughput ceiling of one execution interpreter.** All sessions run in
   the execution host, which spends 113 ms of CPU per model request (plus 51 ms
   in the engine). At 1.03 cores that caps the host at about 9 model rounds per
   second, so 20 sessions see 2.0 s per round instead of 0.09 s. Every item
   below is per-round CPU that this ceiling multiplies.
   Addressed by execution shards: see "Execution shards and `run_command`".
2. **Synchronous storage round trips on the round path.**
   `StorageV2Client._request_once` (`packages/tofu-storage-client/`) 21.3 % self
   under load (11.2 % sequential); `wait_for_persistence`
   (`packages/tofu-tasks/`) 20.6 % inclusive: a round waits for
   its task events to commit before continuing.
3. **Event delivery coordinator lock.** `EventDeliveryCoordinator.submit`
   (`packages/tofu-tasks/`, entering the shared `condition`)
   12.1 %, plus `_run`, `_await_target`, `_await_ready` 6.2 %, only under
   concurrency: one condition serializes every lane's submissions.
4. **Whole-history hashing and re-encoding every round.** `span_hash`
   (`packages/tofu-core-rs/`) 3.9 %, `block_content_hash`
   (`packages/tofu-core-rs/`) 2.2 %, `wire_fingerprint._md5`
   and `_strip_cache_control` (`packages/tofu-tasks/,729`)
   2.8 %, `packages/tofu-core-rs/` `_encode`/`_detached_json` 4.2 % and tokenizer
   `_dump_tool_schemas`/`count_text` 3.1 % sequential. Stage attribution:
   request assembly 27.5 %, context build 5.6–11 %. Work grows with history
   length, while each round appends about 313 bytes.
5. **Settled-row copies.** `_SharingCopy.copy` and `_keep_alive_during_copy`
   (`packages/tofu-conversation-sync/`) 1.9 % under load, 7.3 %
   sequential.
6. **`run_command true` tool time.** 226 ms of `toolMs` for one `true` call,
   against 21 ms in pi, and every `true` Turn logs a `Tool-progress correction`
   (explicit no-op). `echo` rounds cost 83–90 ms.
   The 200 ms idle poll tick is gone (281-286 -> 81-83 ms round trip); see
   "Execution shards and `run_command`".
7. **Engine memory under load.** Engine RSS grows from 31 MB to 1.1 GB mean
   (1.86 GB max) over 40 Turns × 21 rounds.
8. **Execution host cold start.** 14.4 s to ready, against 0.17 s (codex) to
   2 s (opencode) to a reference's first request.

`SUSPICIOUS COMPLETION` warnings in the intervention counts come from the
stub's two-character final answer and do not change the request sequence.
Every scenario reached its scripted final round with no extra requests.

## Targets

"Top-tier" is the best reference per metric, measured by this suite on the
same host in the same run. A target is met when Tofu's median in a fresh
full run is at or below the figure (p95 within 2x of it), with the comparison
re-run in the same session to cancel host load.

| metric | baseline | target (source) |
|---|---|---|
| steady round overhead, `noop` | 77.6 ms | ≤ 3 ms (pi, since the stub fix; codex 38 ms) |
| steady round overhead, `shell` | 89.3 ms, p95 535 ms | ≤ 7 ms (pi, since the stub fix) |
| tool round trip, `run_command true` | 285 ms | ≤ 21 ms (pi) |
| round overhead at 20 sessions | 2,029 ms | ≤ 1.5x the one-session figure (references: flat) |
| CPU per model request (all Tofu processes) | 166 ms | ≤ 34 ms (pi) |
| settle after last response | 14.3 ms | keep ≤ 31 ms (Tofu already best) |
| round-0 request | 71–77 KB | ≤ 31 KB (opencode, the smallest full coding toolset); pi's 6.5 KB has 4 tools |
| growth per tool round | 313 B | ≤ 285 B (pi) |
| prefix breaks | 0 | stay 0 |
| idle RSS, all processes | 376 MB | ≤ 300 MB (claude-code single process) |
| execution host cold start | 14.4 s | ≤ 2 s (opencode, the slowest reference to first request) |

## Agent-loop round overhead (in-process)

### Method

*python3 benchmarks/ --rounds N [--json F]* (retired to git history)

- One real storage-free `tofu_agent` session (`AgentRuntime.local`): tool
  assembly, context composition, request building and sealing, wire
  projection, stream parsing, argument normalization, gateway dispatch,
  result settlement, segment mirror, event fan-out. Storage, push, the API host
  and the execution-host boundary are not in it.
- A loopback OpenAI-compatible provider answers at once and stamps request
  arrival and response flush. Round k calls `read_files` on its own one-line
  file (distinct arguments, so no loop breaker fires); round N answers text.
- **Round gap**: response flushed to next request arrival. It is the whole
  no-op tool round trip plus the next request's assembly: pure harness time.
- **Prefix**: whether every request's `tools` and system prompt are
  byte-identical to the first.
- Arms run in fresh alternating processes (ABAB) with `PYTHONPATH` set to an
  exported tree; the report prints `lib.__file__`.
- Profiles: py-spy (`record -f raw|speedscope`), because cProfile sees only
  the calling thread and the loop runs on a task worker thread.

Component checks: benchmarks/ (retired to git history) (gateway catalog
projection with 150 MCP + 60 native tools) and the existing
benchmarks/ (retired to git history) (pipeline only, one call at a time).

### Results (2026-11-17)

Arm A: shared branch `7ac8d17f9a`. Arm B: `ee5c3be46f` (A plus the changes
below). Same host, alternating fresh processes, every session prefix-stable.
Values are pooled over all sessions. Artifacts and py-spy profiles:
`output/harness_perf/abab3/` and `output/harness_perf/*.folded|*.speedscope.json`
in the canonical checkout.

| workload | arm A median / p95 (n) | arm B median / p95 (n) | change |
|---|---|---|---|
| round gap, 30-round session (10 pairs) | 18.92 / 21.97 ms (300) | **16.42 / 18.29 ms** (300) | −13 % / −17 % |
| round gap, 200-round session (4 pairs) | 29.69 / 42.88 ms (800) | **26.10 / 36.06 ms** (800) | −12 % / −16 % |
| `_executable_catalog`, 150 MCP tools (6 pairs × 2,000 calls) | 253 / 260 µs | **4.2 / 4.4 µs** | −98 % |
| pipeline only, `read_files` p50 (6 pairs × 40) | 4.57 ms | 4.48 ms | within noise |

Per-session medians did not overlap (A 18.6–20.0 ms, B 16.1–17.2 ms at 30
rounds). Steady-state loop samples for the same 200-round session fell from
10,820 to 8,911 before the last two changes. The pipeline-only component is
unchanged: the gains are in round assembly and settlement around dispatch.

Deployment suite (benchmarks/ --smoke (retired to git history), both hosts and
native storage), three ABAB pairs, arm A `76fa978731`, arm B `a6b200bfb3`,
medians of each run (n = 7 steady rounds per run):

| metric | arm A runs | arm B runs |
|---|---|---|
| steady round overhead `noop`, ms | 68.0, 71.7, 75.0 | 67.2, 66.6, 72.6 |
| steady round overhead `shell`, ms | 85.3, 93.0, 93.8 | 85.7, 84.9, 100.6 |
| tool round trip `run_command true`, ms | 283.8, 281.6, 283.1 | 283.4, 284.5, 295.4 |
| chat TTFR, ms | 93.9, 96.5, 99.2 | 187.0 (one 1.5 s outlier), 107.6, 106.7 |
| round-0 body, bytes / growth per round | 70,084 / 312 | 70,084 / 312 |
| prefix breaks | 0 | 0 |

At the deployment level the in-process saving (about 2.5 ms per round) is
small beside storage round trips and event delivery, so the smoke shape does
not resolve it; request bytes are identical, as intended. The assembly-time
settling added by changes 2 and 3 costs about 2–3 ms once per Turn (measured
directly); the higher arm-B chat TTFR in two smoke runs is not explained by it
and is not resolved at n = 3. Artifacts: `output/harness_perf/suite_abab/`.

### Changes

Each is an exact cache with explicit invalidation or a removed redundant
copy; none adds a setting, threshold or bound.

1. **Live MCP schema projection.** `tool_gateway._executable_catalog` stamps
   `(bridge, tool-catalog generation, catalog object)` on the task and skips
   the per-call re-projection while all three are unchanged. The bridge's
   generation (`MCPBridge.tool_catalog_generation`) advances on every tool-index
   or grant change; a replaced catalog list is a new key.
2. **Prefetch occurrence identity.** It hashed the whole task config (about
   151 KB, mostly assembled contract documents and search text) on every tool
   call. Assembly now settles those two maps (deep-immutable, byte-identical
   JSON; every writer already replaced them copy-on-write) and the identity
   stands in each settled value by its canonical digest, memoized on the row and
   tagged so it can never equal a plain value.
3. **Settled wire tool surface.** The final `project_tool_wire` surface is
   settled, reusing the task's previous rows wherever interchangeable
   (`settle_items(previous=...)`), and initial assembly settles the schemas it
   hands every round. Unchanged schemas keep their identity across rounds, so
   `detach_input` shares them and the consumers (`seal_request` field encode,
   `semantic_request_id`, schema token text and count, schema fingerprints,
   wire byte region, preflight verdicts) memoize on the exact run of rows
   through `settled_rows.rows_memo`. Wire bytes are unchanged.
4. **Segment mirror.** Rebuilt from every tool round twice per round and then
   deep-compared with the previous mirror. A settled round's segments are a
   pure function of the row, its position and its batch identity; they are
   built and settled once in the row's memo slot behind those guards.
5. **`spawn_agents` wire schema.** The local multi-agent projection copied the
   whole schema every round to drop one key; it now copies only that path.

### Prompt-cache prefix

the owning crate's test suite drives the same scripted
session on the OpenAI and the Anthropic wire and diffs consecutive requests:
tools and system bytes identical, every earlier message byte-identical at the
same index (Anthropic messages compared without `cache_control`, since the
conversation-tail breakpoint moves to the newest message by design; system and
tool breakpoints never move). The output budget (`max_tokens`) follows the
context left and is outside every provider's cache key. No instability was
found.

### Remaining per-round cost (steady state, arm B)

Shares of loop-thread samples: token counting for admission and compaction
about 10 %, context composer refresh (`refresh_programmatic_inputs`) about 4 %,
messages snapshot event 4 %, `_seal_context_lineage` (a sorted digest of the
whole wire body) 3 %, tool settlement and freshness checks around reuse 5 %.
The deployment suite's storage round trips and event-delivery lock are outside
this in-process measurement.

### Alternatives considered

- **Process-global content cache of tool schemas.** Rejected: it would need
  the very serialization it saves to build a key. Settled rows give identity
  that is exact by construction (any change is a copy-on-write replacement).
- **Caching the MCP projection by time or call count.** Rejected: a knob, and
  inexact across a server restart; the bridge generation is exact.
- **Dropping config from the prefetch identity.** Rejected: it would change
  which changes invalidate a prefetched read. Digesting frozen values keeps
  identity equality exactly as before.

## Execution shards and `run_command` (2026-11-17)

Hotspots 1 and 6. Owners: `packages/tofu-manager/` (decision record
in its header) and `packages/tofu-project/`.

### Changes

- **Concurrency ceiling (hotspot 1).** The resident execution host starts
  `execution_shard` processes on demand: one per job it had to claim beside
  another. A shard runs the host's own frozen source generation (exported
  once, served by a stdlib bootstrap), claims the same durable jobs with
  process-bound claims, runs one job at a time, imports the modules the host
  had imported before it admits work, and retires itself after
  `TOFU_EXECUTOR_IDLE_SECONDS` idle. The host defers a claim to an idle shard
  while it is busy and otherwise claims itself, so no job waits for capacity;
  command controls fan out from the host, and shards relay MCP calls to the
  host's one server set (docs/modules/tools_execution.md, "MCP servers run
  once per execution plane"). No count,
  CPU probe or new setting exists. The per-interpreter serialization points
  of hotspots 2-3 (one storage client, one delivery coordinator, one GIL for
  every session) are per process now; their per-round cost is unchanged.
- **`run_command true` (hotspot 6).** 200 of its 226 ms were one idle
  `safe_select_pipes([])`: once both pipes reached EOF the interactive runner
  slept out the whole 0.2 s poll tick before observing the exit. It now waits
  on the process exit itself (returns at exit); abort, interrupt and stdin
  sensing keep the same tick. Direct `tool_run_command('true')` with a stdin
  callback: 277 ms -> 7 ms.

### ABAB (full mode, `--api-restarts 0`)

Arm A: product at `76fa978731` (before); arm B: `d382d8f255` (this change,
merged with the shared branch); both measured by the same harness (B's
`run`, which also counts shard CPU/RSS and splits the concurrent phase by
Turn). Runs alternated A, B, A, B, A, B on this host with load average 36-231
(other tenants); artifacts in `output/harness_perf/shards-abab-20261117/`.
Values are median / p95 per run; `true` has n=10 per run (30 per arm), every
other row n≥60 per run.

| metric | A r1 | A r2 | A r3 | B r1 | B r2 | B r3 |
|---|---|---|---|---|---|---|
| round overhead `run_command true`, ms | 285 / 313 | 283 / 337 | 286 / 314 | 171 / 665 | **83** / 176 | **81** / 104 |
| round overhead `shell`, 1 session, ms | 95 / 304 | 89 / 339 | 117 / 771 | 100 / 697 | 97 / 192 | 86 / 131 |
| round overhead `noop`, 1 session, ms | 75 / 84 | 76 / 84 | 75 / 90 | 100 / 663 | 81 / 123 | 78 / 128 |
| round overhead, 20 sessions, all (n=800), ms | 3,211 / 8,637 | 2,063 / 2,841 | 6,451 / 8,849 | **221** / 4,643 | **125** / 1,397 | **171** / 2,911 |
| ... first Turn of each session, ms | 2,100 / 2,651 | 2,052 / 2,657 | 6,402 / 8,735 | 1,348 / 5,003 | 1,123 / 1,437 | 1,080 / 3,713 |
| ... second Turn of each session, ms | 6,967 / 9,239 | 2,065 / 2,937 | 6,515 / 8,917 | **108** / 733 | **99** / 253 | **127** / 893 |
| TTFR second Turn, 20 sessions, ms | 2,746 | 2,285 | 3,753 | 471 | 284 | 299 |
| CPU cores, 20 sessions: host + shards | 0.54 + 0 | 1.03 + 0 | 0.38 + 0 | 0.44 + 1.17 | 0.95 + 2.64 | 0.63 + 1.83 |
| CPU ms per model request: host + shards + engine | 123 + 4 + 71 | 114 + 3 + 53 | 122 + 4 + 70 | 36 + 96 + 40 | 34 + 94 + 38 | 33 + 97 + 40 |
| RSS max, 20 sessions: host / all shards, MB | 880 / - | 890 / - | 898 / - | 400 / 4,202 | 383 / 4,495 | 392 / 4,271 |

Reading:

- At 20 sessions per-round overhead falls from 2.1-6.5 s to 125-221 ms
  (whole phase) and to 99-127 ms in the second Turn, 1.0-1.3x the one-session
  `shell` figure of the same run: the "≤ 1.5x the one-session figure" target
  is met once shards exist. Arm A's second Turn is as slow as its first: one
  interpreter serves all 20 sessions.
- Jobs never migrate. The first Turn of a 20-session burst starts before any
  shard exists, so those Turns run on the host as before (about 2 s per
  round); the shards started for them (ready about 5 s later) serve every
  later Turn. (Since superseded: claims beyond the primary's own job are now
  placed on shards before entry; see "Burst placement, forked shards and
  settled tool translation".) Under heavy host load the burst's 20 shard boots compete for CPU
  (r1-B first-Turn p95 5.0 s).
- One session is unchanged within noise (`shell`, `noop`); `run_command true`
  drops from 285 ms to 81-83 ms, the plain round overhead: the tool itself now
  costs about 25 ms of `toolMs` (was 226-228).
- CPU per request is unchanged in total (about 130-135 ms in Python, now spread
  over processes; hotspots 2-5 remain per-round work). Each shard holds about
  210-230 MB while serving; idle shards retire, so idle RSS is the host's.

Alternatives considered: worker processes sized from the CPU count
(forbidden: hardware never limits work); forking the multi-threaded host
(inherits held locks); shards importing the checkout (a later merge would
split one generation across processes); deferring the burst's first jobs to
starting shards (adds about 5 s TTFR to every burst arrival, and the number of
waiting jobs is unknown without a sizing heuristic); moving only event
persistence to another process (at most the 21 % of host CPU it uses).

## Burst placement, forked shards and settled tool translation (2026-11-17)

Follow-up to "Execution shards and `run_command`". Owners:
`packages/tofu-manager/` (decision record in its header),
`packages/tofu-manager/`, packages/tofu-core-utils/src,
`packages/tofu-core-rs/`, `packages/tofu-core-rs/`.

### Root cause of the slow first Turn

py-spy of the 20-session phase on the merged tree (`eda37e9714e8`): every
first-Turn job ran on the primary, because jobs never migrate and the shards
started for them took 9-15 s to boot under host load (a fresh interpreter,
`import server`, re-importing the primary's modules, full startup phases).
The primary's interpreter was again the one serialization point (event
delivery `submit` lock wait 33 % of loop wall time, `_await_target` 13 %).
Second Turns were fast only because the shards existed by then.

### Changes

1. **Placement at the claim boundary.** A claim the busy primary owns is
   decided before any handler effect (`DurableWorkerService` claim gate
   `place`, under the claim's lease monitor). If the primary's own job ended
   meanwhile it enters the claim; otherwise the claim is parked, one shard is
   started for it, and the first shard to report idle is reserved for it while
   the unentered claim is handed back to the queue (deferral, available now)
   for that shard to claim. A refused or stopping pool enters parked claims
   itself. No count, window or prewarm number exists.
2. **Shards fork from a preloaded image.** One single-threaded fork server
   (`execution_shard_boot --fork-server`) loads the primary's frozen
   generation, imports the application and the primary's modules, refuses to
   fork once any thread exists, and forks each shard with its lease, manager
   and report descriptors (SCM_RIGHTS). The primary's first job starts it; it
   retires after `TOFU_EXECUTOR_IDLE_SECONDS` without work. Shard boot fell
   from 9-15 s to 2-6 s on this host (fork server itself 1.2-4 s).
   Process identities captured at import (`boot_identity.BOOT_ID/PID`,
   `turn_lifecycle`'s attempt dispatch owner) are re-derived after fork, so no
   shard can replay another process's attempt claim.
3. **Settled tool rows survive Anthropic translation.** The cache-marked last
   tool and each translated Anthropic tool row are settled once per settled
   source row, so the sealed encode, byte fingerprint and schema-token memos
   answer later rounds instead of re-serializing the tool surface every
   request (`prepare_request`: `wire_byte_region` 4.5 -> 1.9 ms per request).
   The Claude OAuth cloak renames tools copy-on-write.

### ABAB (full mode, `--api-restarts 0`)

Arm A: `90544031fc` (shared branch with the first shard change merged); arm B:
`bc55214919` (changes 1-3). Fresh private root per run, TofuDB engine built
from this source; runs alternated A, B on this host. r2-B coincided with a
foreign load spike to 250 (it lost sessions to turn timeouts) and is replaced
by r4. `true` n=10 per run (40 per arm across r1-r4), one-session rows n=60,
20-session rows n=400 per Turn. Median / p95, ms. Artifacts:
`output/harness_perf/burst-abab-20261117/`.

| metric | A r1 | A r2 | A r3 | A r4 | B r1 | B r3 | B r4 |
|---|---|---|---|---|---|---|---|
| 20 sessions, first Turn rounds | 1,241 / 1,624 | 1,318 / 1,663 | 1,731 / 2,086 | 1,586 / 2,110 | **116** / 270 | **113** / 168 | **122** / 252 |
| 20 sessions, second Turn rounds | 135 / 282 | 121 / 203 | 102 / 967 | 104 / 165 | 115 / 167 | 108 / 149 | 115 / 181 |
| 20 sessions, all rounds (n=800) | 175 / 1,554 | 147 / 1,609 | 146 / 2,025 | 136 / 1,928 | **115** / 223 | **110** / 157 | **117** / 241 |
| 20 sessions, first Turn TTFR | 2,750 | 2,001 | 1,698 | 1,615 | 9,168 | 1,981 | 2,619 |
| 1 session, `noop` steady rounds | 79 / 133 | 79 / 139 | 72 / 122 | 71 / 142 | 73 / 83 | 70 / 81 | 74 / 129 |
| 1 session, `shell` steady rounds | 127 / 191 | 108 / 224 | 89 / 137 | 93 / 144 | 103 / 156 | 89 / 130 | 89 / 202 |
| `run_command true` round trip | 100 / 237 | 98 / 419 | 83 / 160 | 80 / 141 | 112 / 1,184 | 80 / 143 | 82 / 151 |

Reading:

- The first Turn of a 20-session burst no longer runs at 1.2-1.7 s per round:
  113-122 ms, the second-Turn figure, 1.1-1.3x the one-session `shell`
  figure of the same run. p95 over the whole phase fell from 1.5-2.0 s to
  0.16-0.24 s.
- The cost moved to the burst's first request: parked claims wait for their
  shard (2-6 s here), so first-Turn TTFR is 2.0-2.6 s against 1.6-2.7 s
  (r1-B, 9.2 s, was the first fork server of a cold, loaded run). Every
  later round of those Turns gains 1.1-1.6 s, so a 20-round Turn finishes
  about 25 s sooner.
- One session is unchanged within noise; `true` stays at 80-82 ms (r1-B's
  p95 is one 1.2 s outlier). In-process, change 3 removes about 2.6 ms of
  request assembly per round (`prepare_request` 21 -> 20 ms per request
  with the larger `seal_request`/`project_tool_wire` share unchanged); the
  deployment suite cannot resolve it beside storage and event delivery.
- Arm B's export predates the harness fix that finds forked shards
  (`live_shard_pids` by ancestry), so its shard CPU/RSS columns read zero;
  per-request CPU of the execution host fell from 43-48 to 4-9 ms because
  the work runs in shards.

### Remaining per-round cost (1 session, `true`, 40 Turns, py-spy 400 Hz)

77-89 ms per round of loop wall time: provider request preparation and send
32 ms (`prepare_request` 20 ms: `seal_request` 4.6 incl. a deep copy and
sorted digest of the context lineage, Anthropic translation 3.1,
`project_tool_wire` 2.2, `wire_byte_region` 1.9, token recount 2.2), tool
dispatch 16-19 ms (the `true` child itself about 7 ms), event-durability
barriers 8 ms (`checkpoint_invocation` flushes after tools and at round
close), the coordinator-binding read `coordinator_scope` 4 ms per request for
a conversation without a binding (one storage query each round, uncached
because only a positive answer is pinned), working-facts/requirements reads
3 ms. These are the next structural targets toward codex's 38 ms; none was
changed here beyond change 3.

### Alternatives considered

- **Run the burst's extra claims on the primary** (before): 1.2-1.7 s per
  round for the whole first Turn.
- **Migrate a running job to a ready shard at a round boundary.** Its entered
  effects, open provider streams and process-local carriers belong to one
  process; moving them needs a second recovery path. Placement before entry
  hands over only unentered claims.
- **A prewarmed pool of idle shards.** A count knob (forbidden).
- **Fork the multi-threaded primary.** Inherits held locks; the fork server
  is a separate single-threaded image of the same generation.
- **Cache negative coordinator bindings.** A binding can appear mid-Turn;
  needs a revision-checked invalidation first.

## Per-round cost follow-up (2026-11-18)

Owners: `packages/tofu-tasks/` (deferred ready boundary),
`packages/tofu-tasks/` (`through` barriers), `packages/tofu-tasks/`,
`packages/tofu-tasks/`, `packages/tofu-manager/`.

### Changes

1. **Ready receipts persist while the next round prepares.** The root's
   `ready` round end recorded and awaited every accepted event (about 4 ms a
   round). It now records the lane position; the pre-request boundary awaits
   exactly the events accepted up to it (`flush_task_events(through=...)`)
   before the paid request, after the next round's context preparation,
   admission and body build ran beside their persistence. The durability
   contract is unchanged: ready receipts still precede every paid request of
   the task (`stream_llm_response`, compaction summaries call
   `settle_deferred_ready_events` first) and every awaited checkpoint covers
   them. A domain sink (Swarm write-ahead) keeps the boundary awaited.
   Measured `close_round` 4.3 -> 0.3 ms per Turn.
2. **A Turn reads its coordinator role once.** `coordinator_scope` pinned a
   positive answer but re-read storage for every ordinary Turn on every request
   (4 ms). The negative answer is now kept for the Turn, keyed by the exact
   (owner, conversation, project). Decision: the role is a property of the
   Turn, in both directions, as the tool surface assembled from the same
   lookup already is. A binding made while a Turn runs applies from the next
   Turn. Alternative not taken: a process-wide cache invalidated by binding
   writes needs a cross-process binding watch (the API host writes, execution
   processes read); the Turn scope needs no invalidation because it ends.
3. **The static-prefix hash is kept per settled floor** (3.8 ms per Turn): the
   hash of the system rows plus first user row is memoized on that settled
   row together with the exact rows it covers.

### ABAB (full mode, 4 pairs, pooled samples)

Arm A `507ebe6785` (shared branch merged, before these changes), arm B
`75390e9742`. Same engine build, fresh roots, alternated A, B (host load
90-115). Median / p95, ms. Artifacts: `output/harness_perf/rounds-abab-20261118/`.

| metric | n per arm | A | B |
|---|---|---|---|
| `run_command true` Turn (two model requests) | 40 | 91.5 / 167.0 | **75.7** / 153.7 |
| `noop` steady round | 228 | 74.1 / 88.1 | **70.8** / 80.5 |
| `shell` steady round | 228 | 92.5 / 144.2 | 90.7 / 139.4 |
| 20 sessions, first Turn rounds | 1,600 | 114.1 / 197.2 | 110.4 / 202.7 |
| 20 sessions, second Turn rounds | 1,600 | 114.4 / 159.3 | 110.3 / 169.6 |

`true` improved 17 % and `noop` 4 %. Check 2 of the assignment (codex 38 ms
per round, pi 21 ms per `true`) is **not met**.

### Where the remaining time goes (`true`, 40 Turns, py-spy 400 Hz, arm B)

About 89 ms of loop wall time per Turn (two requests):

| part | ms per Turn |
|---|---|
| provider request preparation (`prepare_request`: Anthropic translation 3.7 with lineage deep copy, sealing 3.1, wire byte region 1.9, request id digest 1.1, raw archive 1.1, token recount 0.9) | 23.5 |
| provider exchange with the stub, SSE parse, request diagnostics | 14 |
| round context (programmatic inputs, working facts, steer/notice reads, micro compaction) | 10 |
| request body build incl. Request Inspector snapshot event | 6.8 |
| tool execution: command 4.8 (of it `which` over PATH for the Hope shim 2.1, the spawn+select 1.8), tool-effect intent persisted before the effect 2.6, `tools_in_flight` barrier 4.0, post-tool snapshot 5.2 | 17 |
| terminal `done` event persisted before settlement | 10.7 |
| admission token count | 4.2 |

A bare `subprocess.run(['true'])` costs 2.9 ms here, so the command is not
the floor. What separates Tofu from pi/codex is per-request durable
evidence they do not keep: a sealed request with context lineage, a Request
Inspector snapshot, raw archive capture, and Turn events persisted to a
separate storage process with intent-before-effect and terminal-before-
settlement barriers (about 17 ms of awaited persistence per Turn). Those
barriers are durability contracts and stay. The preparation work (about
40 ms per Turn) is the remaining structural target: the lineage deep copy
and digest, translation and request-id digests re-walk the whole history
each request instead of extending the previous request's settled prefix.
"Incremental request building" below removes that re-walk.

### Fork safety of the shard image

`tests/::test_fork_audit_of_the_real_shard_image`
inventories the preloaded image (the owning crate's test suite): one
thread, 159 module locks of which none is held at the fork point, no socket
or storage connection (each shard opens its own; the fork server is spawned
fresh, never forked from the primary), and import-time identities limited to
those re-derived after fork (`boot_identity.BOOT_ID/PID`,
`turn_lifecycle._ATTEMPT_DISPATCH_OWNER_ID`). The audit found a third:
`conversation_sync.service` copied `BOOT_ID` at import, which the post-fork
reset never reached; it now reads the live value. Inherited descriptors are
the instance's append-mode log files, which every process opens the same way,
plus the interpreter build's stateless `/dev/urandom` (no offset or lock).
The fork server also refuses to fork whenever more than one thread exists.

A stopped shard ends the process, not just its application. The headless host
publishes `state=stopped` and then exits through the API host's
`exit_after_completed_lifespan` owner; it never returns through interpreter
finalization, which joins non-daemon demand-executor carriers and can keep a
stopped host's pid and lease alive. Recorded 2026-11-26: one shard wrote
`stopped` and stayed alive for nine hours, so its entered Attempt could never
prove physical exit and retried `settlement_unconfirmed` forever. The next
primary also reaps a previous primary's shard: a `stopped` record is killed
directly (finalization ignores the SIGTERM handler), while a still-draining
record is asked to stop on a daemon thread. Recovery then proves
`process_dead` and settles the Attempt as unknown, exactly as after a crash.

`tests/::test_execution_shard_killed_mid_tool` kills
the shard running a tool while the primary is busy with another Turn. It
found that the dead shard's foreground command group outlived it (boot
recovery retires a dead owner's groups only when an execution host restarts);
the primary now runs the same owner-death sweep when it observes a shard exit.

## Incremental request building (2026-11-18)

Owners: `packages/tofu-core-rs/` (`detach_input`, `_content_digest`),
`packages/tofu-tasks/`, `packages/tofu-core-rs/`,
`packages/tofu-core-rs/`, `packages/tofu-core-rs/`,
`packages/tofu-tasks/`, `packages/tofu-tasks/`.
Contract: `docs/CONTEXT_INJECTIONS.md`, "Incremental request sealing".

### Problem

Every provider request rebuilt its evidence from the whole history: Anthropic
translation, the lineage deep copy and span verification, the request-id and
content digests, the recount, the sealed per-item encodes, transport
fingerprints, the raw-archive capture and the context-telemetry token counts.
The settled-row memos built for that (per-row encodings, the semantic chain)
never fired, because nothing gave request messages a stable identity: the
body builder copies every message every round.

### Changes

1. **Unchanged history is the same immutable rows from round to round.**
   `build_round_request` settles the canonical messages against the task's
   previous round (`settle_items`: a message interchangeable with the row at
   its position is that row). Cache-marker rewrites are memoized per settled
   row with the marker values in the key, so ingress detachment reuses the
   post-marker rows by identity (`_wire_message_rows`, task-owned, released
   with the task's heavy state).
2. **Every stage memoizes on the row, keyed by everything else it reads.**
   Anthropic messages (replay policy and respelled tool-call IDs in the key;
   consecutive tool results become one memoized batch), conversion
   validation, rejected tool-call IDs, the recount projection and its token
   slot, sealed transport evidence, lineage range hashes (per settled carrier)
   and the Request Inspector snapshot row (a row with nothing to strip is its
   own snapshot row). `requestContentHash` resumes a SHA-256 chain per
   settled wire item. Lineage traces are copied as JSON instead of
   `deepcopy`; the raw-archive capture shares exact settled JSON; the OAuth
   cloak renames copy-on-write.
3. **Exactness.** Invalidation is by construction: any change to a message
   (compaction, injection, in-place edit of a loop message, moved cache
   marker, changed system prompt) yields a row that is not interchangeable
   with the previous one, and everything derived from it is recomputed.
   the owning crate's test suite drives 56 rounds per wire
   (Anthropic, Chat with and without cache markers, Responses) through those
   changes and asserts that the sealed payload, both identities, local tokens,
   sealed lineage, usage evidence, transport fingerprints, headers, the raw
   archive request bytes and the Inspector snapshot equal a fresh full
   rebuild at every round; a deliberately loosened reuse check fails it.

### Request build cost against history length

benchmarks/ (retired to git history), calling-thread CPU ms, median of 10
rounds per checkpoint; `build` is `build_round_request`, `prepare` the slot
adaptation plus Anthropic `prepare_request`; `cold` is the same history's
first request on a fresh task (the first request of a Turn). Arm A is
`247fc45044` (the checkpoint this work starts from), arm B this change.

| messages | A build | A prepare | A total | B build | B prepare | B total | A cold | B cold |
|---|---|---|---|---|---|---|---|---|
| 113 | 2.9 | 5.5 | 8.5 | 1.7 | 2.4 | 4.0 | 10.5 | 14.2 |
| 228 | 5.4 | 9.4 | 14.8 | 3.0 | 3.4 | 6.5 | 18.8 | 24.0 |
| 458 | 10.6 | 17.4 | 28.0 | 5.8 | 6.0 | 11.8 | 35.7 | 46.6 |
| 918 | 21.2 | 34.4 | 55.7 | 11.4 | 11.0 | 22.7 | 70.5 | 92.8 |

A warm round now grows by about 20 µs per message instead of 58 (`prepare`
by 10 instead of 37). It is near-flat rather than flat: one
interchangeable comparison per message (about 1.5 µs) stays, and so does
`build_body`'s own pipeline (about 8 µs per message: field projection,
protocol repair, same-role merge, canonical ordering, lineage seeding over
the loop's mutable message dicts). The cold request pays the memo
construction (settled twins of the translated, rewritten and recount rows,
per-row digest links): about 30 % more than before. Over a Turn the warm
rounds repay it from the second request on (228 messages: A 18.8 + 14.8 per
further request, B 24.0 + 6.5); only a single-request Turn is slower, by
about 2 ms at 100 messages.

### ABAB (full mode, `--api-restarts 0`, 6 pairs)

Arm A `247fc45044`, arm B `7fa61c098c`, same engine build, fresh roots,
alternating. Pairs 2–5 ran at host load 80–100; pairs 1 and 6 at 180–190.
Median / p95, ms. Artifacts: `output/harness_perf/request-build-abab-20261118/`.

| metric | n per arm | A (pairs 2–5) | B (pairs 2–5) | A (all 6) | B (all 6) |
|---|---|---|---|---|---|
| `run_command true` round | 40 / 60 | 74.1 / 175.8 | **68.3** / 116.0 | 80.2 / 679.2 | **69.4** / 323.9 |
| `true` TTFR (cold request) | 40 / 60 | 93.6 / 317.1 | 93.9 / 179.5 | 100.0 / 586.5 | 96.4 / 481.7 |
| `noop` steady round | 228 / 342 | 68.5 / 111.1 | **64.0** / 106.6 | 70.9 / 558.0 | **64.2** / 106.6 |
| `shell` steady round | 228 / 342 | 104.9 / 157.3 | 114.4 / 135.0 | 114.9 / 527.4 | 114.2 / 132.5 |
| `chat` TTFR | 40 / 60 | 83.5 / 91.2 | 82.7 / 87.1 | 85.3 / 225.0 | 83.1 / 103.6 |
| 20 sessions, all rounds | 3200 / 4800 | 103.0 / 176.9 | 101.7 / 164.6 | 111.4 / 627.2 | 100.7 / 161.3 |

`shell` rounds are bimodal in both arms (about 75 and 115 ms; a fixed delay
in the command path, not request building): each mode is faster in B, and
the median follows the share of rounds in the fast mode, which varies from
run to run (A 14–32 of 57, B 19–21).

Request build time per round, from the Turn trace (`[TurnTraceSummary]`,
median of run medians, pairs 2–5, `noop`, 21 rounds per Turn): model-call
time per round 23.1 → 21.6 ms (it includes provider ingress and the stub
exchange) and round preparation per round 19.1 → 16.0 ms.

### What remains (floor)

The harness histories are short (75–160 messages), so the per-round build
saving there is about 4–5 ms and the rounds stay near 64–69 ms against
codex 38 / pi 21. What remains per `noop` round is not history-length work:
round context preparation (inbox, working facts, programmatic inputs,
hygiene), the provider exchange and stream parse, tool dispatch, and the
awaited persistence that the durability contracts keep (intent before
effect, terminal before settlement, ready receipts before the next paid
request). The first request of each Turn builds from scratch because the
row holder dies with the task; carrying it across Turns needs a retention
owner for conversation-sized state between Turns, which the terminal
heavy-state release deliberately refuses.

### Alternatives considered

- **A delta request over the previous sealed request.** Sealed evidence
  would depend on request history, need its own invalidation protocol, and
  the provider still needs the full body; identity reuse gives the same
  saving with every request still a pure function of its body.
- **Content-hash keyed caches.** Computing the key costs the encode being
  saved.
- **Identity memos on the loop's message dicts.** They are mutable and
  edited in place, so identity proves nothing without a comparison.
- **Dropping the recount-projection memo** to make the first request
  cheaper: measured 2 ms less cold and 1.2 ms more per warm round at 458
  messages; kept, because Turns with a tool round outnumber single-request
  Turns.

## Round hops (2026-11-18)

Owners: benchmarks/ (retired to git history) (stub, `round_profile`),
`packages/tofu-tasks/` (provider abort check),
`packages/tofu-tasks/` (prefetch pool),
`packages/tofu-core-rs/src/engine/tools/` (round partitions, effect-free
batches), `packages/tofu-tasks/`,
`packages/tofu-tasks/`,
`packages/tofu-core-rs/src/tools_catalog/`. Contracts:
`docs/TASK_EVENT_DELIVERY.md` (effect-free batches), `docs/ROUTER.md` R16
(PATH search reuse).

### Method

benchmarks/ (retired to git history) boots the deployment of `run`,
runs `noop` Turns (20 read rounds) and `true` Turns, and samples the execution
host and its shards with `py-spy --idle --subprocesses`, so waits count as
wall time. Every sample of the thread running the Turn is charged to the
first matching component (`COMPONENTS`); a share times the Turn's wall time
per request is that component's wall clock. Profiling slows rounds, so shares
come from profiled runs and milliseconds from the unprofiled ABAB arms'
`[TurnTraceSummary]` (`noop` 66.0 / 63.1 ms per request, `true` 173.5 /
158.0 ms per Turn of two requests, arms A / B). `--no-spy` is the timing
sample of one ABAB arm.

### The stub charged every client a delayed ACK

The stub wrote headers and body in two sends with Nagle on: on a reused
connection the body waited for the client's delayed ACK (40 ms) after the stub
had recorded `finished_ns`, so that wait counted as harness time. A pooled
`urllib3` client measured 41.0 ms per request against the old stub and 0.22 ms
with `TCP_NODELAY` (`test_stub_bodies_never_wait_for_a_delayed_ack`). The
references re-measured with the fixed stub (codex 0.148.0, pi 1.4.0, 3 runs
each): pi `noop` 44.4 → **3.0 ms**, pi `shell` 47.9 → **6.6 ms**, pi
`true` 21.4 → 21.5 ms, codex `noop` 37.6 → 38.3 ms, codex `shell` 68.2 →
68.0 ms, codex `true` 187.8 → 187.9 ms. pi had paid the stall on every
round; codex and Tofu mostly had not (Tofu's body read was 9.6 % of a profiled
`noop` round before the fix, 0.1 % after). The baseline tables above predate
the fix. A `--references-only` run also crashed closing storage it never
started; it now skips that.

### Where a round goes

`noop` steady round, profiled shares and ms at the unprofiled medians. A =
`90be3c5a3b` (merged tree with the stub fix), B = this change. Rows under 1 %
in both arms are omitted (round close, tool loop breaker, prefetch submit,
other synchronous storage reads, the pre-request barrier: together under 3 %).

| component | A share | A ms | B share | B ms |
|---|---|---|---|---|
| provider request preparation (`prepare_request`: seal, Anthropic translation, recount, wire fingerprints, raw-archive capture) | 13.1 % | 8.6 | 18.7 % | 11.8 |
| post-tool state snapshot (wire sanitize, lineage, frame detach) | 8.3 % | 5.5 | 8.4 % | 5.3 |
| round context (composer refresh, compaction pipeline, inbox) | 7.6 % | 5.0 | 9.1 % | 5.7 |
| `tools_in_flight` event barrier | 7.3 % | 4.8 | 0 | 0 |
| thread creation (abort probe, prefetch carrier, post and watchdog threads, key-stats flusher) | 6.4 % | 4.2 | 1.3 % | 0.8 |
| tool execution (`read_files` on the prefetch worker, awaited) | 6.1 % | 4.0 | 8.0 % | 5.0 |
| tool pipeline CPU (parse, settle, budget) | 5.6 % | 3.7 | 6.9 % | 4.4 |
| per-Turn finalize, spread over 21 requests | 5.6 % | 3.7 | 5.0 % | 3.2 |
| provider exchange: send and response headers (post thread; stub service 1.6 ms median for a 95 KB body) | 5.2 % | 3.4 | 5.9 % | 3.7 |
| `build_round_request` and request snapshot | 4.7 % | 3.1 | 5.9 % | 3.7 |
| slot adaptation, admission count, dispatcher pick | 3.8 % | 2.5 | 4.9 % | 3.1 |
| prompt admission count | 3.3 % | 2.2 | 3.3 % | 2.1 |
| MCP relay RPCs from a shard to the execution host | 3.2 % | 2.1 | 1.3 % | 0.8 |
| SSE parse and stream state | 2.8 % | 1.8 | 2.1 % | 1.3 |
| event append (projection, detach) | 2.3 % | 1.5 | 2.9 % | 1.8 |
| storage read: steers (Turn head) | 2.3 % | 1.5 | 3.3 % | 2.1 |
| cache-break accounting (system-prompt hash) | 2.0 % | 1.3 | 1.1 % | 0.7 |
| storage reads: Turn requirements, working facts | 2.7 % | 1.8 | 2.7 % | 1.7 |
| other loop work | 4.6 % | 3.0 | 5.4 % | 3.4 |

The `true` Turn (two requests, 158 ms in B) spends most of its time outside
the measured round: Turn start-up (context composition, tool assembly) 26 %,
finalize 17 %. The round itself is the tool batch (`tools_in_flight` barrier
2.2 %; the awaited command 6.1 %, of which before this change 73 % was the
`hope`/`mlp` PATH search, about 50 lookups each releasing the GIL; the
tool-effect intent ACK; the post-tool snapshot 3.2 %) followed by the second
request's preparation (the `noop` components).

A steady round has no process hop between the API host and the execution
plane: the Turn runs in one shard (or the primary), and its only
cross-process calls are storage RPCs to the engine and, from a shard, MCP
catalog reads relayed to the execution host. No SSE subscriber is attached
in the benchmark, so fan-out costs only the append-side projection.

Against the references, component by component (their traces are the
stub's arrival/finish records and bodies): pi's 3.0 ms `noop` round is its
entire harness (a 6.5 KB request, the read, SSE parse), while Tofu's request
preparation alone is 12 ms for a 95 KB body with sealed evidence. codex's
38 ms `noop` and 188 ms `true` are its own loop and its sandboxed (`bwrap`)
spawn; pi's 21.5 ms `true` is a bash spawn. Neither reference persists
per-round evidence to another process, takes event barriers, reads storage,
fans events out or hops processes: those rows are zero for both. In Tofu
they add up to about 9 ms per `noop` round in B (pre-request barrier 0.8,
storage reads 3.8, event append 1.8, relay 0.8, post thread 2.1 beyond the
stub's service time).

### Changes

1. **The stub sends with `TCP_NODELAY`** (above).
2. **One provider abort check per task.** The check was rebuilt for every
   request, so its 5 s tombstone throttle never spanned requests: every
   request started a probe thread and paid one storage read beside its
   stream. It is now task-owned (`make_provider_abort_check`).
3. **One prefetch executor per process.** Each round's accumulator created a
   pool and started (then retired) a carrier thread. Accumulators share one
   pool and own exactly their futures (`close` cancels or waits for those).
4. **Tool partitions resolve once per round.** Dispatch and the loop breaker
   resolved the write/reuse partitions four times per round; in a shard each
   resolution asked the execution host's MCP bridge twice over the relay.
   The resolution is memoized per `_activeRoundNum`; a catalog change applies
   from the next round, as it already did for calls dispatched before it.
5. **An effect-free batch defers its event barrier**
   (`docs/TASK_EVENT_DELIVERY.md`): a response of only result-reusable reads
   leaves the accepted events to the next pre-request (or terminal) barrier,
   which persists them while the reads and the next round's preparation run.
6. **State snapshots settle against the previous state snapshot.** Request
   and post-tool snapshots shared one settled-row baseline; the request
   wire's injected rows shifted every position, so a state snapshot reused
   nothing and its frame detach copied the whole history (0.55 → 0.06 ms in
   the isolated case).
7. **The system-prompt hash is kept with its text.** The cache-break detector
   hashed the full system text every round; equal text returns the last
   digest after a comparison.
8. **The `hope`/`mlp` PATH search is reused** while the PATH, the working
   directory and every searched directory's identity and mtime are unchanged
   (`docs/ROUTER.md` R16). Statting the directories is answered from
   attribute caches (0.05 ms for 29 entries here against 1.3 ms of lookups,
   more in the busy execution host).

### ABAB (`round_profile --no-spy`, 5 pairs, fresh roots, same engine)

Arm A `90be3c5a3b`, arm B `2542abbf19` (changes 2–8). Each run: 3 `noop`
Turns of 20 rounds and 12 `true` Turns after warm-up. Pairs 1–2 ran at host
load 95–127, pairs 3–5 at 17–65. Median / p95 (n), ms; codex and pi from
the fixed-stub reference run. Artifacts:
`output/harness_perf/round-hops-abab-20261118/`.

| metric | A | B | codex | pi |
|---|---|---|---|---|
| `noop` steady round | 66.6 / 351 (285) | **60.5** / 257 (285) | 38.3 | 3.0 |
| `run_command true` round | 73.0 / 414 (60) | **66.7** / 293 (60) | 187.9 | 21.5 |
| `true` TTFR | 96.1 / 623 (60) | 91.2 / 288 (60) | | |

B is faster in every pair (low-load pairs: `noop` 60.9/64.7/65.0 →
60.2/58.8/59.2, `true` 72.9/70.9/72.1 → 64.1/66.6/65.2). An earlier ABAB of
changes 2–7 (4 pairs, load 11–33) gave `noop` 65.9 → 60.1 ms and `true`
72.3 → 71.0 ms (n = 228 / 48 per arm): the `true` gain is change 8.

### What remains (floor)

Tofu's `noop` round is 60 ms against pi's 3 ms and codex's 38 ms; its `true`
round is 67 ms against pi's 21.5 ms (codex 188 ms). What remains is not one
component:

- About 35 ms of per-request Python work on the Turn thread: request
  preparation (12 ms: sealing, translation, recount, wire fingerprints and
  raw-archive capture of the evidence the Request Inspector and cache
  accounting rely on), the post-tool state snapshot (5 ms), round context
  (6 ms), tool pipeline and settlement (4 ms), admission counts (5 ms), the
  request snapshot (4 ms). It runs under the GIL beside the process's own
  event-delivery, audit-log and raw-archive threads; every wait on another
  thread (the provider post thread, the prefetch worker, storage replies)
  costs a GIL hand-off, which is why lookups and hashes that release the GIL
  were worth removing.
- About 9 ms of durable evidence work the references do not do (above). The
  durability contracts stay: tool intent before effect, ready and tool-round
  receipts before the next paid request, terminal before settlement.
- Next structural targets at the time: one pipelined storage exchange for
  the round's three reads, the post-tool state snapshot, carrier reuse for
  the provider post and the stream watchdog, and the per-request sealing work
  in `prepare_request`. "Round floor" below took all but the post-tool
  re-sanitize.

### Alternatives considered

- **A shorter interpreter switch interval** to shorten GIL hand-offs: a
  tuning knob that taxes every thread.
- **Dropping the post-tool state snapshot** as superseded by the next request
  snapshot: the Request Inspector shows the state snapshot first and labels a
  request snapshot as the fallback, and a round that halts after its tools
  has no next request.
- **A process-wide MCP catalog push to shards** instead of the round memo: a
  new invalidation protocol for a cost the memo removes.
- **Caching the PATH search by PATH alone**: misses a CLI installed later and
  silently disables the guard.

## Round floor (2026-11-18)

Owners: `packages/tofu-core-rs/src/tools_catalog/` (wire preflight), `packages/tofu-conversation-sync/`
(`rows_memo`), `packages/tofu-tasks/`, `packages/tofu-storage-client/`
(`PrefetchedReads`), `packages/tofu-tasks/`, `packages/tofu-core-rs/`
(carrier pools); the chaos instance (the owning crate's test suite). Contracts:
`docs/STORAGE.md` ("Commands, queries, and idempotency"),
`docs/DEFENSIVE_PATTERNS.md` ("Fault contracts of the chaos suite").

### Problem

After "Round hops" a `noop` round was 60 ms, about 35 ms of it Python on the
Turn thread. The profile's biggest named piece, request preparation, was
mostly memo misses rather than work: incremental request building
("Incremental request building") keys translation, fingerprints and schema
counts on settled rows, but a diagnostic run that logged every `rows_memo`
call in the deployment showed every whole-surface memo (`tool-bytes`,
`tool-specs`, `tool-schema` fingerprint/sorted JSON, the token counter's
`tool-schema-text`) missing on every round.

### Changes

1. **The wire preflight keeps a settled tool's identity.** Three tools carry a
   private `decoded_result_schema` that the preflight projects into the
   description; the projection was a fresh dict every round, settled against
   the pre-preflight row and so never interchangeable with the previous
   round's. It is now memoized on the settled source row, so the whole tool
   surface is the previous round's rows and every memo over it answers
   (`test_unchanged_tool_surface_keeps_its_wire_rows_across_rounds`).
2. **`rows_memo` keeps one run per length.** The catalog (47 tools) counted
   at slot adaptation and the projected wire subset (26) counted at ingress
   share their leading rows; one run per first row made them evict each
   other every round. Runs are now keyed by length too (exact identity still
   decides a hit).
3. **Inspector snapshots settle their tool schemas** against the previous
   snapshot of the same kind, so a frame's detach shares the catalog instead
   of copying 47 schemas per snapshot (the request wire's settled rows and
   the dispatch pipeline's live list differ, hence one baseline per kind).
4. **The round's boundary reads share one exchange.** The steer check's Turn
   head, the execution requirements (attempt, the same Turn head, the
   requirements record) and the working-fact aggregate were five RPCs from
   three owners. `round_reads` names them when the round's preparation
   starts; the first reader (the steer check, on the Turn thread) sends one
   `query_many`; the owners' read paths accept the round's `PrefetchedReads`
   and read anything else live (a continued Turn's source record, a
   transient retry). Each answer serves the reads it was listed for, so a
   second requirements read after compaction is live again.
5. **The header wait and the stream watchdog run on reused daemon
   carriers** (`_carrier_pool`, one `DemandExecutor` per role): every
   submission starts at once, one idle carrier per role is kept, a refused
   carrier still fails before anything is sent (`LocalRequestPreparationError`
   at `thread_start`).

### Where a round goes now

`noop`, py-spy shares of the Turn thread before (`prof0`, the base tip with
"Round hops") and after (all changes), ms at each run's TurnTrace time per
request (63.6 / 58.0 ms; both runs at host load about 50-100, so the ms are
larger than the quiet ABAB below). Artifacts:
`output/harness_perf/round-floor-abab-20261118/profiles/`.

| component | before | after |
|---|---|---|
| `prepare_request` (seal, translate, recount, fingerprints, raw-archive capture) | 15.1 % · 9.6 ms | 9.3 % · 5.4 ms |
| round context (composer, compaction pipeline, inbox) | 8.8 % · 5.6 | 9.5 % · 5.5 |
| tool execution (`read_files`, awaited) | 8.5 % · 5.4 | 11.0 % · 6.4 |
| tool pipeline CPU | 6.5 % · 4.1 | 7.8 % · 4.5 |
| post-tool state snapshot | 10.0 % · 6.4 | 5.9 % · 3.4 |
| send and response headers (incl. stub service) | 5.1 % · 3.2 | 6.5 % · 3.8 |
| storage reads (steers, requirements, working facts) | 6.6 % · 4.2 | 6.8 % · 3.9 |
| `build_round_request` and request snapshot | 4.5 % · 2.9 | 4.7 % · 2.7 |
| slot adaptation, admission count, dispatcher pick | 4.6 % · 2.9 | 4.0 % · 2.3 |
| prompt admission count | 3.5 % · 2.2 | 4.2 % · 2.4 |
| pre-request event barrier | 3.0 % · 1.9 | 2.8 % · 1.6 |
| event append | 2.9 % · 1.8 | 2.9 % · 1.7 |
| SSE parse | 1.8 % · 1.1 | 2.9 % · 1.7 |
| MCP relay from a shard | 1.4 % · 0.9 | 2.4 % · 1.4 |
| thread creation | 1.8 % · 1.1 | 0.2 % · 0.1 |

### ABAB (`round_profile --no-spy`, 6 pairs, fresh roots, same engine)

Arm A `8c45505061` (shared tip with "Round hops"), arm B this change. Pairs
1-4 ran at host load 6-20, pairs 5-6 at 119-165. Median / p95 (n), ms; codex
and pi from the fixed-stub reference run ("Round hops").

| metric | A | B | codex | pi |
|---|---|---|---|---|
| `noop` steady round, all pairs | 60.2 / 287 (342) | **54.7** / 387 (342) | 38.3 | 3.0 |
| `noop` steady round, quiet pairs 1-4 | 59.4 / 123 (228) | **53.0** / 78 (228) | | |
| `run_command true` round, all pairs | 67.2 / 305 (72) | **64.7** / 419 (72) | 187.9 | 21.5 |
| `run_command true` round, quiet pairs 1-4 | 66.8 / 99 (48) | **63.3** / 100 (48) | | |

B was faster in every quiet pair (`noop` 59.5/58.3/61.3/59.4 →
55.3/52.9/52.3/52.0, `true` 67.3/66.6/65.8/67.0 → 62.8/62.7/64.1/63.5); the
two loaded pairs split. An earlier 5-pair run before change 5's watchdog half
gave `noop` 60.7 → 55.6 and `true` 66.6 → 63.8 (n = 285 / 60). A separate
5-pair AB of change 4 alone (B against B with round reads reverted) was
neutral at one session: `noop` 52.3 → 52.1, `true` 62.3 → 62.2 (n = 285 / 60):
it removes four storage round trips per round, but the steer check still
waits for one round trip, now carrying all five reads. Artifacts:
`output/harness_perf/round-floor-abab-20261118/`.

### What remains (floor)

Tofu's `noop` round is 53 ms against codex's 38 ms and pi's 3 ms; its `true`
round is 63 ms against pi's 21.5 ms (codex 188 ms). In the after profile:

- About 28 ms of Python on the Turn thread: request preparation 5.4 (sealing,
  the Anthropic translation of the new rows, the recount, the raw-archive
  capture; per row it is now memoized, what is left is per request), round
  context 5.5 (composer refresh of the working-fact and programmatic-input
  blocks, the compaction pipeline's measurement), tool pipeline 4.5, the
  post-tool snapshot 3.4 (it still re-sanitizes the whole history through
  `apply_wire_sanitize`, whose orphan repair and same-role merge are
  whole-list passes, so a row-level memo would not be exact), request build
  and snapshot 2.7, the two admission counts 4.7, SSE parse 1.7.
- About 6 ms awaiting the `read_files` tool on its worker thread: each
  hand-off between threads waits for the interpreter lock behind the Turn
  thread's own work.
- About 10 ms of durable evidence and cross-process work the references do
  not have: storage reads 3.9, the pre-request barrier 1.6, event append
  1.7, the shard's MCP relay 1.4, the provider send beyond the stub's
  service 2.2. The durability contracts stay as they are.
- pi's whole round is its loop over a 6.5 KB request; Tofu sends 95 KB with
  sealed lineage, the Request Inspector's evidence and cache accounting per
  request. Reaching codex's 38 ms needs the per-request Python above to
  roughly halve again; reaching pi's 3 ms needs a different process model,
  not a faster Python path.

### Chaos suite (`make test-chaos`)

The three failures named load-sensitive were not load: chaos instances ran
from the checkout itself. The execution host re-verifies its source
generation at every recovery, so any edit or landing during the 7-minute run
(the shared checkout always has writers, and a worktree has its author)
refused the recovery with `ExecutionSourceChanged`, and every later test on
the module's shared instance met a dead host; concurrent instances also
shared `<checkout>/data/mcp-bridge-relay.json`. Every instance now runs from
its own export taken at start (`shared_project=True` keeps the production
project topology for the node suite). The shard-loss spec assumed that a
held provider stream occupies the primary; when earlier specs had left idle
shards, a shard claimed it and the tool ran on the primary. It now runs two
tool Turns at once (the primary enters at most one job), kills the shard of
one and requires the other to complete. The full suite passed 45/45 while
the worktree was being edited, and 47/47 on the merged tree.

### Alternatives considered

- **Memoizing the run by its full identity tuple per first row** (several
  runs per row): unbounded growth when a list changes every round; one run
  per length is bounded by the surface's sizes.
- **Issuing the round reads at the end of the previous round's tools**, to
  hide the round trip behind the post-tool snapshot: a steer or requirement
  committed during a long tool would wait a whole round more.
- **Sending the round's exchange from the provider executor** (the first
  version of change 4): the send then waits for the interpreter lock behind
  the Turn thread's hygiene work; profiled, the steer check waited longer
  than for its own lone read.
- **A row-level memo of the post-tool sanitize**: the sanitizer's whole-list
  repairs (orphaned calls, same-role merges) make a per-row result inexact.
- **Retrying or skipping the chaos failures**: they were real defects of the
  instance and of one spec's premise.

## Round floor II: settled-state reuse (2026-11-18)

Owners: `packages/tofu-core-rs/` (`TextMemo`,
`text_memo_scope`, `memoized_text`), `packages/tofu-tasks/` (scope),
`packages/tofu-tasks/` (round boundary),
`packages/tofu-core-rs/src/engine/`, `packages/tofu-core-rs/`,
`packages/tofu-tasks/`, `packages/tofu-tasks/`.
Artifacts: `output/harness_perf/round-floor-ii-abab-20261118/`.

### Problem

After "Round floor" a `noop` round was 52 ms. A fresh py-spy profile showed
that the largest piece of the remaining Turn-thread Python was the same
whole-history text work redone several times per round, all of it a pure
function of strings that had not changed:

- the composer's `render_context` runs three times per round (working facts,
  programmatic inputs, requirements); each migrated the policy prefix by
  running the section regex and a SHA-256 for three block ids over every
  composer message (`_verified_spans`), then re-parsed every section again
  (`_managed_block_hashes`): 7.5 % of the Turn thread;
- request and post-tool lineage (`MessageLineage`) parsed and hashed the same
  sections and spans again for each request build and each snapshot;
- `_md5` fingerprints hashed the same system and tool bytes each request;
- the prefetch occurrence identity re-encoded the 100 KB
  `_executableToolCatalog` (sorted JSON + SHA-256) twice per tool call, once
  on the tool worker before the read and once on the Turn thread at
  publication; it was the only large config value assembly left unsettled.

### Changes

1. **A Turn-scoped text memo.** `text_sections(text)` returns every marker
   span of a string (`raw id, id, content hash, start, end`), memoized in a
   `TextMemo` that `execute_invocation` opens for the invocation (it already
   runs in its own copied context, so a child invocation gets its own memo).
   A key holds the immutable `str` it was computed from, so a hit is the exact
   result; `next_text_memo_round()` at each round's preparation keeps only
   what the previous round used, so the memo is bounded by two rounds' texts
   and dies with the invocation. Outside a scope every call computes as
   before. `context_sections`, the policy-prefix migration, lineage span
   hashes and `_md5` read through it; the migration now uses the shared
   section scan instead of its own copy of the regex.
2. **The executable catalog is settled at assembly**, like the contract and
   search-text maps beside it, so the prefetch identity digests it once per
   assembly (`_content` memoizes a settled value's digest on the row).

the owning crate's test suite runs a multi-round composition
(policy migration, changing blocks, request builds with lineage) with and
without the memo and requires every message, manifest and request body to be
byte-identical, each distinct text scanned once, and the memo emptied after
two unused rounds. the owning crate's test suite
requires the three assembled maps to be settled.

### ABAB (`round_profile --no-spy`, 6 pairs, fresh roots, host load 10-48)

Arm A `d1f9865808` ("Round floor" merged), arm B `34b97a725f`. Median / p95
(n), ms; codex and pi from the fixed-stub reference run ("Round hops").

| metric | A | B | codex | pi |
|---|---|---|---|---|
| `noop` steady round | 51.9 / 60.0 (342) | **47.2** / 63.9 (342) | 38.3 | 3.0 |
| `run_command true` round | 62.0 / 93.4 (72) | **57.4** / 86.3 (72) | 187.9 | 21.5 |

B was faster in every pair: `noop` 49.4/52.5/51.7/52.5/51.2/52.0 →
48.1/47.2/46.7/46.5/48.3/46.6, `true` 63.4/62.4/60.9/61.9/62.2/61.6 →
57.9/57.0/56.8/57.4/57.7/58.7. In the profile `render_context` fell from
7.5 % to 1.0 % of the Turn thread and the prefetch identity left the tool
worker's critical path.

The remainder it named (barrier behind the state snapshot, the `read_files`
worker, the steer read, the MCP relay, the experiment-plugin scan) is taken
up in "Round floor III" below, which also holds the current floor.

### Alternatives considered

- **A process-wide text memo**: needs an eviction bound, a size knob; the
  invocation scope with a round rotation is bounded by the live history.
- **Storing section results on the composer message dicts**: messages are
  mutable and their private fields reach snapshots; a `str`-keyed memo cannot
  go stale.
- **Emitting the post-tool snapshot after the `ready` position**: measured at
  about 1 ms, and it changes the event order the Inspector reads ("Round
  floor III" keeps the order and splits the storage run instead).

## Round floor III: the itemized remainder (2026-11-18)

Owners: `packages/tofu-tasks/` (`mark_state_evidence_tail`),
`packages/tofu-tasks/` (`starts_run`), `packages/tofu-tasks/`,
`packages/tofu-storage-client/` (`PrefetchedReads.send_now`), `packages/tofu-storage-client/`
(`send_query_many`), `packages/tofu-db/` (`send_many`),
`packages/tofu-tasks/`, `packages/tofu-server/`
(`relay_session`, session verbs), `packages/tofu-project/`
(`resolved_scoped_guidance`), packages/tofu-core-utils/src/experiments.
Artifacts: `output/harness_perf/round-floor-iii-20261118/` (`abab/` the
final comparison, `abab-pre-drain/` the run before change 3's drain,
`profiles/` py-spy after each step).

### Problem

"Round floor II" left `noop` at 47 ms against codex's 38 and named five
items: the pre-request barrier waiting behind the previous round's state
snapshot, the `read_files` worker, the steer check's storage read, one MCP
relay connection per round, and a one-off ~50 ms experiment-plugin scan on
each shard's first Turn.

### Changes

1. **The barrier no longer waits for the state snapshot.** The post-tool
   state snapshot is Request Inspector evidence, which by the 2026-10-28
   owner decision never blocks a paid request. Its delivery now heads its own
   storage run (`_Delivery.starts_run`), so the receipts before it commit
   without its bytes, and a `ready` round end whose accepted events end with
   it defers its barrier only through the position before it. The order of
   the event log is unchanged; the next `tools_in_flight` or terminal barrier
   drains it. A receipt appended after the snapshot keeps the whole set
   awaited.
2. **The steer read is sent at the previous round's `ready` end, by the Turn
   thread itself.** The round's boundary exchange (Turn head, requirements,
   working facts) is split into a send half and a receive half on one pooled
   storage session (`StorageV2Session.send_many`,
   `StorageV2Client.send_query_many`, `PrefetchedReads.send_now`; contract in
   [Storage](STORAGE.md)). The authority answers while the Turn thread closes
   the round, assembles the next round's tools and runs hygiene; the steer
   check then only reads the answers. A Turn head that predates the round's
   deferred event write (now the usual case) reuses the executor's last
   revision-fenced write instead of reading the whole Turn: that write holds
   every steer committed up to its revision.
3. **An untaken exchange is drained.** The last round end of a Turn sends
   reads no round takes; dropping them retired a pooled session per Turn,
   which cost a reconnect later and showed as a worse `noop` p95 in
   `abab-pre-drain/`. `end_round_reads` now reads and drops them.
4. **One relay connection per Turn for catalog reads.** Each Turn invocation
   opens a `relay_session`; a bridge's declared session verbs (MCP `catalog`,
   `list_servers`; the browser registry reads), which answer at once from
   the owner's memory and change nothing, share one kept connection instead
   of an endpoint-record read and a TCP connect per round. A failed kept
   connection is closed and the read is sent once on a fresh one (a pure
   read, never an effect); every other verb keeps one connection per call.
5. **The guidance check stops re-resolving.** `check_project_guidance`
   resolved each target and root once and `read_scoped_guidance` resolved
   them again; the tool worker now calls `resolved_scoped_guidance`. The rest
   of the worker's time is the read itself and the prefetch identity.
6. **No entry-point scan for built-in experiment specs.** A version-pinned
   reference whose key is mounted is exact whatever discovery would add
   (registration refuses a second owner of a key), so the registry scans
   `importlib.metadata` only for a miss or an unpinned reference. The Turn
   prelude's context-cost spec is pinned to built-ins: the scan left the
   profile entirely (65 samples before, 0 after).

Specs: the owning crate's test suite (trailing snapshot,
receipt after it), the owning crate's test suite
(`starts_run`), the owning crate's test suite, the `send_many` /
`send_query_many` cases of the owning crate's test suite and
the owning crate's test suite, and the discovery cases of
the owning crate's test suite. Each new behavioral spec
fails on the previous code.

### ABAB (`round_profile --no-spy`, 10 pairs, fresh roots, host load 7-48)

Arm A `0c4a093e5d` ("Round floor II" delivered), arm B `192a5ac8a9`.
Median / p95 (n), ms; codex and pi from the fixed-stub reference run
("Round hops").

| metric | A | B | codex | pi |
|---|---|---|---|---|
| `noop` steady round | 47.7 / 60.2 (570) | **45.7** / 56.1 (570) | 38.3 | 3.0 |
| `run_command true` round | 57.4 / 89.0 (120) | **56.8** / 86.4 (120) | 187.9 | 21.5 |

`noop` per pair 47.2/47.0/48.5/50.2/47.2/46.6/47.7/48.4/47.3/47.2 →
45.3/46.1/44.4/45.7/45.9/45.7/45.7/45.8/47.0/44.6 (B faster in 10/10);
`true` 56.9/58.2/57.7/56.7/57.2/56.8/57.8/58.8/56.9/57.5 →
54.8/56.7/56.3/58.5/57.3/56.5/57.2/57.0/57.1/56.1 (7/10).

### What remains (floor)

`noop` is 45.7 ms, 7.4 ms above codex. The five items are closed as waits:
in the final profile (`profiles/final`) the pre-request barrier is 5.5 % of
the Turn thread (10 % before change 1), the steer read 2.2 % (6-7 %), the MCP
relay about 1 % (3 %), the plugin scan gone. Wall time fell less than those
shares because the round is bound by Python CPU under one interpreter lock
and by the event pump's storage commits: a removed wait mostly becomes CPU
that another thread was waiting to run. What is left per round:

- request preparation 13 % (translation, recount, sealing, raw-archive
  capture, request diagnostics) and request build/snapshot 6 %;
- the provider send and response headers 8 %; SSE parsing 3 %;
- awaiting the `read_files` worker 8 %: its read (`read_project_snapshot`'s
  per-component `openat` walk) and the prefetch identity's canonical JSON of
  the small config values, plus the GIL hand-off back;
- tool pipeline CPU 8 % (freshness `stat`, settlement, aggregate budget),
  the post-tool snapshot build 4 %, event appends 4.5 %;
- the barrier 5.5 %: the round's tool receipts' own commit, a durability
  contract (receipts ACK before the next paid request); the event pump's
  commits are the storage engine's round trips (`_read_exact` dominates the
  pump's busy samples), so shortening it means fewer or cheaper engine
  commits, not more overlap.

The structural next step is fewer Python passes per round (request
preparation is now the largest single owner), not more overlap: under the
GIL, overlap only helps where both sides wait on I/O. "Round floor IV" took
that step.

### Alternatives considered

- **Sending the round reads from the context-provider executor** (measured
  first): the steer share did not move, because the worker waited up to the
  5 ms switch interval for the busy Turn thread before it could send. The
  Turn thread sending the request bytes itself has no hand-off.
- **Caching the MCP catalog answer per Turn**: changes freshness (a catalog
  change mid-Turn would apply only to the next Turn); the kept connection
  keeps per-round freshness.
- **Warming experiment discovery at shard boot**: still pays the scan in
  every shard (startup cost, Design principle 3's lazy loading); pinned
  built-in references need no scan at all.
- **Retiring an untaken exchange's session**: simplest, but measured as a
  reconnect per Turn in the `noop` tail.

The Python passes this floor named are taken up in "Round floor IV" below,
which holds the current floor.

## Round floor IV: fewer Python passes per round (2026-11-18)

Owners: `packages/tofu-core-rs/` (`range_hash`), `packages/tofu-core-rs/`
(`AdmittedRequest.tool_names`, `wire_tool_names`), `packages/tofu-core-rs/`
(`_sent_tool_names`), `packages/tofu-tasks/`,
`packages/tofu-tasks/`, packages/tofu-core-utils/src
(`md5_holding_gil`), `packages/tofu-tasks/`,
`packages/tofu-turn-lifecycle/` (`conversation_read_request`),
`packages/tofu-turn-lifecycle/` (`scope(reads=)`),
`packages/tofu-project/` (`take_notices`).
Artifacts: `output/harness_perf/round-floor-iv-20261118/` (`abab/` the
comparison, `profiles/p0` before and `p1` after, `byte-identity/`,
`chaos-drain/`).

### Problem

After "Round floor III" a `noop` round was 45.7 ms against codex's 38.3, bound
by Python CPU under one interpreter lock: overlap no longer helps, only doing
less per round does. A py-spy profile (`profiles/p0`, Turn thread) itemized
work repeated every round over inputs that had not changed.

### Changes (each removes a repeated pass; no knob)

1. **Lineage range hashes are hashed once per Turn.** The canonical builder
   (`MessageLineage`), every protocol emitter's mapping check
   (`ProjectionLineage.emit`) and sealing's verification each re-hashed the
   same source ranges of the same immutable prompt strings; the emitters'
   SHA-256 alone was 1.5 % of the Turn thread. `range_hash` memoizes
   `span_hash(text[start:end])` in the Turn's existing `str`-keyed text memo
   (two-round lifetime), so the later stages look it up. The hashes stay
   in-GIL (`sha256_holding_gil`): whole prompt sections exceed hashlib's GIL
   release size.
2. **The sealed body's digest and the round fingerprints keep the GIL.** The
   lineage `wireBodyHash` (0.9 %) and the static-prefix / cache-tracking MD5s
   (0.4 %) hashed whole bodies with plain hashlib, handing the GIL away per
   call (packages/tofu-core-utils/src); they now use the GIL-held helpers (identical
   digests, the owning crate's test suite).
3. **Offered tool names are bound at sealing.** The stream's
   hallucinated-tool check read `body['tools']` from the `AdmittedRequest`,
   which decodes the tool schemas back out of the sealed payload every round
   (0.8 %). Sealing now records `tool_names` from the wire it just encoded.
4. **The inbox's conversation scope joins the round exchange.**
   `project_messages.identity` read `conversation.get` synchronously on the
   Turn thread every round (1.8 %). `round_reads` lists that request, and the
   scope read takes the batched answer through `scope(reads=)` (0.1 % after).
5. **The radar looks up its checkout once per Turn.** `take_notices` walked
   the project's parents for `.git` every round when the project is not a
   checkout (1.9 % of `stat`). The lookup result, a miss included, is kept
   on the task; a checkout the Turn writes in still joins via `note_writes`.

`prepare_request` fell from 12.2 % to 9.6 % of the Turn thread.

Specs: the owning crate's test suite (emission and sealing never
re-hash a known range, all three faces; fails on the previous code),
the owning crate's test suite (tool names without decoding),
the owning crate's test suite (inbox scope from the
exchange), the owning crate's test suite (one lookup per
Turn).

### Byte identity

benchmarks/ (retired to git history) replays every recorded request of
the LLM replay corpus (25 requests) through `build_body` and
`prepare_request` on the Chat, Anthropic and Responses faces as one Turn
would (text-memo scope, settled-row holder, managed section and event
injection so lineage is sealed) and writes per request the sealed payload's
SHA-256, headers, lineage evidence, identities and tool names. The 75 lines
are byte-identical between `2a2c17e24f` and this tree, and between the
shared branch at merge time and the merged tree (`byte-identity/`).
the owning crate's test suite covers the supported wire faces
with generated synthetic requests, without reading the replay corpus.
The benchmark verifies complete field digests with the replay owner's
`json_digest` and uses its `stored_request_path`; field names and full lowercase
SHA-256 identities are validated before field access, and duplicate JSON members
refuse. The owner's general loader is not used here because its errors include
store paths and JSON decoder details. Expected field/scenario read failures
and CLI output open/write/close failures (`OSError` or `UnicodeError`) produce
fixed content-free refusals with suppressed exception chaining.
Rust comparison rows retain only cell/protocol metadata, digests, lengths,
boolean checks and the first differing byte index, never payload fragments or
free-form comparator errors. This defensive boundary is not evidence of the
provenance or parity of any unexamined request store.

### ABAB (`round_profile --no-spy`, 14 pairs, fresh roots)

Arm A `2a2c17e24f` ("Round floor III" delivered), arm B `300c9c53b2`, the
same pinned engine for both. Host load 49-89 except pair 8 (152 at its
start). Median / p95 (n), ms:

| metric | A | B | codex |
|---|---|---|---|
| `noop` steady round | 46.8 / 56.1 (798) | **45.8** / 57.4 (798) | 38.3 |
| `run_command true` round | 57.5 / 91.1 (168) | **56.7** / 86.8 (168) | 187.9 |

B was faster in 12/14 pairs on `noop` and 11/14 on `true`. Arm A measured
46.8 here against 45.7 in "Round floor III": the same tree differs by about
1 ms between days on this host, which is why only the paired difference
(-1.0 ms `noop`, -0.8 ms `true`) is the result.

### What remains (floor)

`noop` is 45.8 ms on this run's host state, about 7.5 ms above codex; the
reduction is 1.0 ms. In `profiles/p1` the Turn thread's largest owners are
request preparation 9.6 % (Anthropic translation 1.9 %, the final recount
1.3 %, settling new rows), provider send/headers 9 %, the pre-request
barrier (the tool receipts' own commit, a durability contract), tool
pipeline 7.6 %, the post-tool snapshot 6 %, and the dispatcher's
`key_stats` freshness `stat` of two files per pick (2.3 %; the cross-process
freshness contract of lib/key_stats, not a repeated pass). None of the
remaining items is a repeated pass over unchanged input of the kind removed
here; the next step is a cheaper per-round representation (translation and
recount over settled rows only), not another memo. "Round floor V" below
takes up translation and recount and records the current floor.

### Alternatives considered

- **A per-request lineage hash cache** (the builder's `_hashes`): did not
  reach the emitters or sealing, which run on other objects; the Turn's text
  memo already spans them with a bounded lifetime.
- **Caching the conversation scope per Turn**: a project rebind or archive
  mid-Turn would apply late; the batched read keeps per-round freshness at no
  extra round trip.
- **Re-checking the checkout every N rounds**: a tuned interval (Design
  principle 5); writes already register new checkouts.

## Round floor V: translation and recount resume after unchanged rows (2026-11-18)

Owners: `packages/tofu-conversation-sync/` (`settled_prefix`,
`store_settled_prefix`, `settled_run_length`),
`packages/tofu-core-rs/` (`_PrefixState`,
`_resumed_report`), `packages/tofu-core-rs/` (`validate_request(
validated_messages=)`, `reasoning_omitted`, `message_losses`),
`packages/tofu-core-rs/` (`wire_tool_call_ids(accepted_prefix=)`,
`rejects_an_id`), `packages/tofu-core-rs/` (`recount_anthropic_input`),
`packages/tofu-compaction/src/` (`_count_request_with_view`,
`_hold_count_prefix`). Contract: `docs/CONTEXT_INJECTIONS.md`, "Prefix
resumption". Artifacts: `output/harness_perf/round-floor-v-20261118/`.

### Problem

Per-row memos ("Incremental request building") made each history row's
translation and count O(1), but every request still visited every row to look
those memos up: Anthropic translation, its validation and conversion report,
the recount projection, and both local counts (canonical admission, Anthropic
recount). `prepare_request` on the Anthropic face cost 2.7 / 5.0 / 23.7 ms at
10 / 100 / 1,000 history rows (median of steady rounds, task-owned memos as in
`build_round_request`), about 21 us per row per request.

### Change (exact caching, explicit invalidation, no knob)

Each of those folds keeps its state after every row of the list's leading
settled run in the first row's memo, with the fold's other inputs as its
settings; the next request resumes at the first row that is not the held row
(one C-level identity scan). Translation holds the emitted system blocks and
messages (and an open tool-result batch), each row's lineage location, the
running conversion report and whether any row so far holds a tool-call ID the
contract rejects; it resumes only under the same unsigned-reasoning replay
policy and ID contract and never past a rejecting row. The recount holds its
projected rows, and the counter running sums of text tokens and images.
Settled rows are immutable, so identity is content: an edit, compaction,
injection or moved cache marker is a new row and ends the match.

Per-round work now depends only on new or replaced rows
(the owning crate's test suite, which fails on the
previous tree): with two rows appended per round, a round visits 3 rows in
translation, 3 in the recount projection and 12 row-steps in the two counts
at 1, 10 and 100 history rows alike (previously 5 / 14 / 112 translated at
1 / 10 / 100). `prepare_request` now costs 2.4 / 3.5 / 13.4 ms at 10 / 100 /
1,000 rows. The rest of that 13.4 ms is other whole-history passes outside
this change: cache-marker placement, `marker_signature` and wire evidence,
the sealed item encode, ingress settling and the semantic digest chain. The
first request of a Turn (fresh rows) records the states: about 3.5 us per row
more (72.4 vs 75.9 ms at 1,000 rows), repaid from the second round on.

### Byte identity

benchmarks/ (retired to git history) now also takes the task-owned memo
path (settled canonical rows, the text-count view, the tool-input memo), so the
resumed counts are on its lines. All 75 lines are identical between the
f8b942a2 tree (`335cfcd534`) and this tree, with both the previous and the
extended script (`byte-identity/`).

### ABAB (`round_profile --no-spy`, fresh roots, pinned engine)

Arm A `335cfcd534` (f8b942a2 delivered), arm B `0ebe5af68e`; both used one
copy of the certified engine (`tofu-db`, sha256 `f9cddf197fbda95a...`). 19
pairs; a host burst (load 45-128) hit pairs 5-9, the other 14 pairs ran at
load 4-25. Median / p95 (n), ms:

| metric | A | B | codex |
|---|---|---|---|
| `noop`, 14 quiet pairs | 45.5 / 55.0 (798) | 45.4 / 56.1 (798) | 38.3 |
| `true`, 14 quiet pairs | 55.8 / 85.4 (168) | 56.7 / 88.2 (168) | 187.9 |
| `noop`, all 19 pairs | 45.7 / 64.3 (1083) | 45.7 / 120.8 (1083) | |
| `true`, all 19 pairs | 56.0 / 85.7 (228) | 56.7 / 109.4 (228) | |

Median paired difference on the quiet pairs: `noop` -0.46 ms (B faster in
9/14), `true` +0.85 ms (6/14). At the benchmark's history length (a Turn of
20 `noop` rounds, or one `run_command true` round whose first request builds
from fresh rows) the removed walk is a few hundred microseconds, inside this
host's ~1 ms day-to-day spread: no change is resolved. A 120-round `noop`
variant (6 pairs, history up to ~240 rows) gave 66.7 -> 66.2 ms (B faster in
4/6), also within noise. The gain is per history row; it shows in
`prepare_request` above, not yet in the benchmark round.

### Post-tool snapshot and key-stats freshness

- **Post-tool state snapshot** (6 %): its cost is `apply_wire_sanitize` over
  the live loop messages (tool-call repair, adjacent-run repair, field
  stripping, same-role merge), whole-list passes over mutable dicts that are
  legally edited in place, so identity proves nothing there. Settling the
  sanitized rows against the previous state wire (so unchanged rows skip the
  snapshot projection) was measured and removed: 6.62 vs 6.63 ms at 1,000
  rows, because the comparison costs what the projection did. An exact
  incremental snapshot needs the loop's own history to be settled rows with
  copy-on-write writers, an owner change beyond this step.
- **Dispatcher `key_stats` freshness** (2.3 %): already one fingerprint per
  admission batch (`_observe_store`, two `stat` calls: the decision and
  telemetry documents) taken before the lock. A single directory `stat`
  would miss two atomic replacements within one directory-mtime tick, so it
  is not exact; the remaining cost is the cross-process freshness contract.

### What remains (floor)

`noop` is 45.4-45.7 ms on this host state, 7.1-7.4 ms above codex. The
remaining whole-history passes per request are cache-marker placement,
`marker_signature`/wire evidence, the sealed item encode, ingress settling
(`interchangeable` per row) and the semantic digest chain; the prefix fold
above is the structure to remove each of them next.

### Alternatives considered

- **Fold memos keyed by row digests**: hashing every row each round is the
  walk being removed; settled rows are immutable, so identity already is the
  content key (`docs/CONTEXT_INJECTIONS.md`, "Incremental request sealing").
- **Keeping the previous translated list on the task**: still needs the same
  identity proof that it applies, and the first row's memo lives exactly as
  long as that proof.
- **Resuming translation past rows with rejected tool-call IDs**: a respelling
  avoids every other ID in the request, so a later row can change an earlier
  row's spelling; such prefixes recompute.

## Alternatives considered

- **Stub `lib.llm.stream_chat` in process.** Rejected: it removes request
  encoding, transport and stream parsing, which are harness work.
- **Reuse `scripts/`.** Its fake model is paced like
  production and speaks only Anthropic; this suite needs zero latency and all
  three wire faces, and it reuses that script's storage, route and
  execution-host bring-up by import instead.
- **A single connection document for both hosts.** Not possible: attachment
  requires `projectPath == TOFU_PROJECT_PATH`, and the execution host must name
  the code checkout while the API host must name the private project (where
  the `ExecutionService` record lives), so the driver writes one document per
  host for the same engine.
- **Polling the attempt for settle.** Replaced by the durable `settledAt`
  mapped onto the monotonic clock; polling over-states settle by up to one
  poll interval.

## Startup, idle and dispatch

Owner: process start-up, idle cost and the submit-to-provider handoff of the
API host (`tofu-server`), the execution host (`packages/tofu-manager/`)
and the manager's preparation for them (`tofu ctl start`).

### Method

- **Manager-composed instance.** benchmarks/ (retired to git history) runs
  the real `tofu ctl start` composition of the checkout it lives in
  (manager, API host, execution host, SQL Sidecar) with a scrubbed
  environment, private manager/API ports, a private `TOFU_HEARTBEAT_DIR` and
  `TMPDIR`, and in-tree `data/`. `cold-start` stops and restarts the instance
  (median of 5, after one warm-up start), `idle` samples both hosts over 600 s
  after a 60 s settle (CPU from `/proc/<pid>/stat`, RSS, voluntary plus
  involuntary context switches of every thread as wakeups, threads named via
  py-spy), `dispatch` measures `POST /turns` to the first request byte at a
  loopback provider (20 Turns, plus the first Turn after ready).
- **Suite.** benchmarks/ --smoke (retired to git history) (TofuDB engine, fresh
  private root per run, so the storage-boundary cache starts cold) for the
  execution-host cold start and idle RSS, 3 alternating pairs.
- **Arms.** Before is `08e08feec55f` exported to a private directory, after is
  this change; each arm runs from its own tree, alternating, on local disk of
  the shared host (`codelab-prod-…-9h7mn`, load 15–25). The SQL Sidecar is the
  manager-composed backend because a worktree has no TofuDB certification
  fixture; nothing measured here depends on the engine.
- **Import profile.** `python -X importtime -c "import server"` and cProfile of
  the same import; stage clocks of `execution_host.create_application`
  reproduced step by step in one process.

### Results (2026-11-17)

| metric | before | after |
|---|---|---|
| `serverctl start` to both hosts ready, median of 5 | 12.0 s (10.6–14.1) | **7.4 s** (6.5–8.8) |
| host spawn to ready, median of 5 (API ready waits for execution) | 7.8 s | **3.55 s** |
| suite execution host cold start (prepare + launch + ready), 3 runs | 11.5 / 15.0 / 13.7 s | **8.1 / 7.9 / 7.3 s** |
| execution host after the manager's plan: plan check, import, pin, construct, recheck | 6.5 s | **2.9 s** |
| storage boundary scan, cold / warm (this checkout) | 4.4 / 0.12 s | 2.45 / 0.12 s |
| storage boundary scan on the live DolphinFS checkout, warm | 0.42 s | 0.23–0.35 s |
| API host idle wakeups (600 s) | 42.0 /s | **21.8 /s** |
| API host idle CPU / RSS | 0.40 % / 137 MiB | 0.29 % / 138 MiB |
| execution host idle wakeups | 12.5 /s | 12.1 /s |
| execution host idle CPU / RSS (manager-composed) | 0.18 % / 165 MiB | 0.17 % / **141 MiB** |
| execution host idle RSS (suite, TofuDB) | 213 MB | **191 MB** |
| submit to first provider byte, steady (20 Turns) | 73 ms | 73 ms |
| `POST /turns` admission | 8 ms | 8 ms |

Execution host stages (one process, local disk; before → after): plan check
1.1–1.7 s → 0.3 s; `import server` 1.0–1.2 s (unchanged); freeze 2.4–3.1 s →
1.4 s; second application assembly 0.14 s → 0; post-construction recheck
0.9–1.2 s → 0.2 s; the manager's plan child 1.3 s → 0.85 s (warm boundary
cache). On DolphinFS each of the removed source passes costs 5–6 s (one read
of 8,098 files, 89 MiB, warm page cache); live logs show the execution host
spending 33 s between "starting up" and phase 1.

Where the remaining time goes. API host: `import server` about 1.2 s
cumulative, of which route assembly and werkzeug rule compilation are 0.45 s,
lib/__init__ 85 ms (plugin flag entry points), `lib.pricing._provider` 75 ms
(bundle entry points), the Chromium fontconfig probe 0.27 s. Execution host:
the same import, pinning the frozen generation 1.4 s, the cold boundary scan
2.45 s once per data root. Idle: the storage liveness probe (6.4 wakeups/s in
each host: a 1 s probe on a new thread, the declared liveness contract in
`docs/STORAGE.md`), the manager's TCP readiness probe of the API port and the
1 s loop heartbeat. Dispatch (`[TaskStartupTiming]`): API admission to
execution-host claim wake 1 ms; the claim 4 ms; per-Turn preparation reaches
context-ready at +44 ms (`registration_route` 9, `startup_tools` 8, context
compose 10 ms); round assembly to the first byte about 25 ms. The first Turn
after ready takes 0.46–0.78 s: 44 % first-use imports and 0.11 s loading the
token encoder.

### Decisions

1. **The test suite is not execution source.** Problem: the resident
   execution generation listed, read and zlib-pinned the whole the owning crate's test suite tree
   (4,988 of 8,098 files, 51 of 89 MiB) in every plan pass and in freeze, and a
   test-only edit replaced the execution host. Decision:
   `pinned_import_source.NON_APPLICATION_PACKAGES` names it once;
   `application_sources()` applies it to plan preparation, pin sweeps, freeze
   and frozen lookup; the owning crate's test suite asserts that no
   generation member imports it. Alternatives: reuse `pyproject.toml`'s wheel
   package list (it also excludes `routes` and storage authorities the server
   runs); a per-package allow list (a second inventory to keep in step).
2. **Recheck a constructed host by pin stat.** Problem: after construction
   the host re-read and re-hashed every source to learn whether the checkout
   moved. Decision: the retained pins already equal the plan, so
   `unchanged_since_freeze()` compares one listing and one stat per pin and
   byte-compares only files whose size or mtime moved; only a changed checkout
   pays the exact `prepare_plan`. Alternative: drop the recheck (loses the
   source-refresh authorization `packages/tofu-manager/` grants to a
   construction-time change).
3. **One application per execution host.** `import server` already assembles
   the application `tofu-server` serves; the host adopts it instead of a second
   `create_app()`.
4. **The storage boundary caches every file.** Problem: each of the three to
   four boundary checks per boot ran `rg` over all of `lib/` and `packages/tofu-front-rs/host/src/routes/`
   before consulting a cache that held only marker-bearing files; the scanner
   walked each AST three times. Decision: every listed file is cached by stat
   signature (markerless files with no violations), only changed files are
   searched (`rg`, or the same regex in Python) and parsed, in one traversal;
   identical verdicts on all 9,165 tracked Python files. Alternative: key the
   verdict on the plan's source digest (the boundary also covers non-package
   directories outside the plan, so it would not be exact).
5. **Shutdown is awaited, not polled.** Problem: `wait_for_shutdown_trigger`
   slept 50 ms in a loop for the life of the API host: 20 wakeups/s idle and
   up to 50 ms before a drain began. Decision: `ShutdownRequest` (a
   `threading.Event`) resolves the futures of awaiting loops from `set()` on
   any thread. Alternative: `run_in_executor(event.wait)` parks a pool thread
   that `asyncio.run` then joins forever if shutdown never comes.

### Considered and not taken

- **Preload the token encoder and first-Turn modules after ready.** Saves
  most of the first Turn's 0.46–0.78 s, but the encoder alone retains
  +53 MiB (0.5 s to load), moving the execution host's idle RSS from 141 to
  about 194 MiB against the ≤ 300 MB all-process idle target.
- **One process-wide entry-point index.** Each `entry_points(group=…)` rescans
  every distribution: 69 ms per group here (270 distributions), 29 ms with the
  live interpreter (116). Six owners each scan their group, and their tests
  replace `importlib.metadata.entry_points` with fakes of several signatures;
  about 0.15 s per process does not justify a shared seam across them.
- **Defer the Chromium environment probe.** `ensure_chromium_env` mutates
  `os.environ` so every later child (including agents' shell commands)
  inherits library and font paths; per-launch-site setup would cost more
  machinery than its 0.27 s.
- **A headless execution composition without routes** (≈0.45 s import and
  rule compilation, and their RSS). The Router's `owner_settings` in the
  execution host reaches the Settings backend that assembly registers
  (`docs/ROUTER.md` R11); it needs a composition split, not a skip.
- **Reuse one storage liveness probe thread.** Saves a thread start per
  second per host; the per-probe thread is the watchdog's isolation from a
  stuck probe, and the cadence is a liveness contract, not a tuning value.

### Second pass (2026-11-17): safety, boot recovery, first Turn

Method additions. **Boot recovery:** benchmarks/ (retired to git history)
runs `recover_active_work_items` against a disposable **TofuDB on DolphinFS**
(`.eval-runs/`), 32 restart-paused work items over 4 Git checkouts on the
same volume (the live shape of 2026-11-17 00:15), 5 passes per process, arms
alternating in fresh processes (`TOFU_BENCH_CHECKOUT`). **First Turn:** the
manager-composed instance of `startup_idle_dispatch` per arm (exported
pre-change tree vs. this tree, alternating, 3 rounds), first Turn submit to
first provider byte after ready, then 5 more Turns, execution-host RSS 30 s
after ready and after the Turns. The shared host was loaded (both hosts ready
in 10–28 s), so only medians and ranges are meaningful. py-spy (250 Hz) of
the execution host located first-Turn and steady-Turn costs.

| metric | before | after |
|---|---|---|
| active work-item recovery, 32 paused items / 4 projects, TofuDB on DolphinFS, median of 5 (2 alternating pairs) | 0.462 / 0.443 s | **0.102 / 0.106 s** |
| Git identity children per recovery pass (same shape; before from cProfile, after by the per-path memo, 2 per checkout) | 64 | **8** |
| storage exchanges for the page's task results | 32 | **1** |
| first Turn after ready, submit to first provider byte (3 alternating runs) | 1.20 / 2.13 / 1.50 s | **0.87 / 1.20 / 0.50 s** |
| execution host RSS 30 s after ready, before any Turn | 145 / 131 / 127 MiB | 145 / 142 / 145 MiB |
| execution host RSS after six Turns | 205 / 196 / 192 MiB | 198 / 192 / 196 MiB |
| steady submit to first provider byte (median of later Turns) | 78 ms | 79 ms |

Live recovery mapped onto the bench: the 10 s work-item part of the 22.4 s
phase is the per-item Git identity (two children plus an ancestor walk on
DolphinFS) and per-item reads; the remaining 13 s is dispatch recovery
(`recover_persisted_dispatch`, below). The live gain is observed only after
the next execution-host restart.

6. **A start never acts on another live instance.** Problem: a Tofu shell
   exports the serving instance's `TOFU_PROJECT_PATH`; `tofu ctl` took
   its project from it, so `tofu ctl start` in a worktree deployed the
   storage engine into the live checkout and launched a second manager. The
   manager read its worker's lock at `<project>/data` while a worker on
   `TOFU_DATA_DIR` writes it under that data root (its own worker reported as
   a foreign port owner), and every instance stamped one host-global
   heartbeat that the live manager reads for wedge evidence. Decision:
   `tofu ctl` controls the checkout it belongs to; instance actions
   (start, stop, restart, ensure, install-recovery, prepare-frontend) refuse
   with exit 2 under another checkout's `TOFU_PROJECT_PATH`, and `ensure`
   refuses a manager port answered by a manager of other projects instead of
   launching a watchdog that can never bind. `server_manager.read_lock_status`
   resolves the worker's data root from the composition the worker receives
   (ambient, project `.env`, `serverEnv`). The heartbeat defaults to
   `/tmp/tofu/heartbeat/<sha256 of the data directory>/server.heartbeat`
   (`runtime_path_policy.instance_heartbeat_path`), read the same way by the
   instance lock, the manager and `deploy/tofu_guard.sh`. Alternatives:
   scrubbing a deny list of inherited names in serverctl (the scratch-server
   rule already rejected deny lists: the exported identity grows over time);
   keeping the shared heartbeat and requiring `TOFU_HEARTBEAT_DIR` (an
   unenforced ritual that every new launcher forgets). Specification:
   the owning crate's test suite.
7. **A recovery page reads its tasks in one exchange and each checkout
   once.** Problem: boot recovery read each active work item's task result
   and resolved each item's checkout identity one item at a time.
   Decision: the page's unique active items are collected first, their
   `task_results.replay_get` reads go through one `query_many`, and the
   pass memoizes `_checkout` per path (`record_task_workspace_intents(...,
   checkouts=)`; failures are not remembered). Alternatives: batching
   `find_workspace` too (0.1 s of 0.76 s here, and it needs a new batch read
   in integration state); not re-recording intents of items that stay paused
   (the acknowledgement lives only on the in-memory task, so persisting it
   is a contract change of workspace delivery).
8. **The execution host imports its turn executor with the application.**
   Problem: py-spy of the first Turn after ready showed 0.2 s of first-use
   imports (`lib.tasks_pkg.orchestrator.api` from `spawn._prepare_task_worker`,
   `lib.llm.stream` through the `lib.llm` facade) inside the claimed attempt.
   Decision: `execution_host.create_application` imports both after pinning;
   the API host still never does. The cost is about 13 MiB before the first
   Turn only: RSS after any Turn is unchanged (the same modules), and the
   host's ready time moved within the noise of this host. Alternatives:
   importing in a background thread after ready (same memory, and a Turn
   arriving meanwhile waits on the import locks anyway); preloading the token
   encoder (rejected above: +53 MiB).

Considered and not taken in this pass:

- **A byte bound instead of the encoder for small requests.** Byte-level BPE
  never yields more tokens than bytes, but admission counts feed serving-unit
  conversion, telemetry and the memoized-count parity contract of
  `packages/tofu-compaction/src/`; the encoder load is about 80 ms of the first Turn.

### Third pass (2026-11-17): dispatch recovery, per-Turn preparation

Method. **Dispatch recovery:** a private authority restored with `tofu-db
restore` from the live store's closed backup (`data/backups/tofudb/closed`,
durable sequence 1,005,251, 02:04 that day) into `.eval-runs/` on DolphinFS,
opened by an engine built from this source; benchmarks/ (retired to git history)
runs one `recover_persisted_dispatch` pass per fresh process (the boot shape:
4 project scopes, 188 assignments, 5.4 MB of rows), arms alternating on the
same converged copy after one warm-up pass, storage exchanges counted by
operation (a pipelined batch is one). cProfile of the before arm located the
cost. **Per-Turn preparation:** `[TaskStartupTiming]` stages of harness Turns,
`ModelRoutingRepository.get` against TofuDB with the 91-model aggregate (60
reads per process, 3 alternating pairs), and the harness suite
(`harness_perf/run --smoke`, 5 alternating pairs, chat and `true` TTFR
pooled, n = 30 per arm). `scripts/` now installs the
live catalog size (91 Models): every Turn reads and validates the whole owner
aggregate, so the former one-model document hid that cost. The shared host
ran at load average 170–310 (58 CPUs) throughout; clocks are observations,
counts are the result.

| metric | before | after |
|---|---|---|
| dispatch recovery pass, fresh process, median of 5 (alternating) | 29.6 s (6.7–38.8) | **21.5 s** (13.2–23.3) |
| same, an earlier single pair on a less loaded host | 2.27 s | **1.80 s** |
| storage exchanges per pass | 574 | **200** |
| `project.dispatch.get` point reads per pass | 415 | 65 (+ 12 page batches) |
| `turn.attempt.get` per pass | 57 | 17 (+ 4 batches, one per scope) |
| schema walk of the 188 stored rows, cold process | 0.92 s | **0.50 s** |
| `ModelRoutingRepository.get`, 91 models, median of 60 (3 pairs) | 8.4 / 10.2 / 8.1 ms | **3.6 / 3.0 / 3.3 ms** |
| `worker_entry_signal` per Turn (git child), loaded host | 15–35 ms | 0 (no child) |
| harness TTFR chat + `true`, pooled n = 30, median (p25–p75) | 2,364 ms (270–3,404) | 1,551 ms (116–2,596) |

The pooled suite medians are bimodal with host load (per-run medians 99 ms to
4.7 s in both arms) and do not isolate this change; the component rows do.
Live recovery took 13 s at the 00:15 boot; the copy is post-boot, so its
Coordinator resumed in place at that boot is no longer interrupted and its
births (the two 6 s gaps of the live log) are not in the reproduced pass.

9. **A whole-project dispatch read takes one exchange per index page.**
   Problem: `SegmentedDispatch.discover` and full or cohort walks read every
   assignment document with its own `project.dispatch.get` (415 round trips
   for 188 rows). Decision: `index_pages` yields each stored index page, and
   its documents are read together through `get_many` (`query_many`, one
   pipelined exchange); every document is still checked alone against its
   index row. Specification:
   `test_whole_project_reads_take_one_exchange_per_index_page_not_per_row`
   on SQLite, PostgreSQL and native authorities.
10. **Recovery reads the attempts of the lanes it decides together.**
    Problem: `_recovery_skip_reason` read each executed lane's attempt in its
    own round trip. Decision: the pass applies the row-only filters
    (`_filter_reason`) first and reads the attempts of the remaining executed,
    unreviewed lanes with one `turn_lifecycle.get_attempts`
    (`repository.read_attempts`); `restart_resume(..., attempt=)` decides from
    that row, and a read error fails only its own lane. Every write still
    rereads under its CAS or live admission, as before. Alternatives: a
    pass-scoped attempt cache (a second reader of the same fact with its own
    staleness rule); prefetching Turns as well (only interrupted attempts read
    one, 18 per pass).
11. **A stored row repeats no schema walk of a value already proven.**
    Problem: a fresh process (every boot) walked each stored assignment whole
    with jsonschema, although the grants of one Coordinator request carry the
    same delegation policy and profile verbatim (12 and 8 distinct values in
    188 rows; 2.7 of 5.4 MB). Decision: a cold row is decided member by member
    (the `_members` rule already used for changed rows), and a member whose
    schema only references a definition is skipped when that exact canonical
    content was already proven valid under it in this process
    (`_VALID_SHARED_VALUE_DIGESTS`, digests only, failures never recorded).
    3,000 random corruptions of the real rows got the same verdict as a whole
    walk with the memo warm. Alternatives: persisting proofs beside the
    documents (a storage-contract change, and a forged proof would skip
    validation); skipping validation in passive discovery (decisions read the
    discovered rows before their own reread); a faster validator library (a
    new dependency for one owner). The two ledger arrays (`modelAttempts`,
    `toolAttempts`, 0.35 s) are distinct per row and are still walked.
12. **A model-routing read skips the walk only for content proven canonical.**
    Problem: `ModelRoutingRepository.get` ran `normalize_document` over the
    whole owner aggregate on every read, twice per Turn (5–7 ms each at 91
    Models). `packages/tofu-model-routing/` forbids a global authority cache
    because every request must read and validate its own owner revision.
    Decision: every read still fetches and decodes its own revision; per owner
    boundary the repository keeps only the canonical digest of the last stored
    document that normalization returned unchanged (equal value and equal
    canonical JSON, so `1` vs `1.0` or a tuple never pass), and a read whose
    decoded content has that digest is already its validated form. No
    document, revision or secret is retained, so the invariant holds: the
    verdict is a pure function of the exact bytes the request read under this
    process's pinned schema and defaults. Alternatives: a document cache keyed
    by revision (an authority cache, and revision is not content after a
    restore); validating only at write time (rows written by other versions or
    restored from backup would never be checked); reading once per Turn
    (two owners read independently by design). Specification:
    the owning crate's test suite.
13. **Worker entry asks Git for a checkout's identity once.** Problem: the
    isolated-work signal at worker entry spawned `git rev-parse
    --show-toplevel` on every Turn with a project, right after binding had
    identified the same checkout from its metadata (`worker_entry_signal`,
    15–35 ms on the loaded host; a folder that is not a checkout paid a failing
    child). Decision: binding records each writable root's top level, or that
    it has none (`admitted_checkout_root`); the signal passes it to
    `has_active_workspace_for_work(checkout_root=)` or returns at once.
    Specification: the owning crate's test suite
    (the recorded top level equals Git's for a checkout, a subdirectory, a
    symlink alias and a linked worktree).

### Remaining

- Dispatch recovery: per-item reads left are `conversation.get` and Stop
  watermark `record.get` (21 each, the Stop checks of eligible lanes), and
  the Coordinator continuation's Turn reads; the ledger-array schema walk
  (0.35 s per boot) is the largest compute left.
- Steady submit to first byte: tool assembly (`startup_tools`, about 10 ms)
  and context composition (`startup_context_compose`, about 15 ms) are the
  largest stages left; the API to execution-host handoff is about 10 ms.
- Execution host to ready is 2.9 s of host work plus the manager's plan child
  against the ≤ 2 s target: `import server` and pinning remain.


## Native catalog declaration processing

**Problem (located evidence):** `_serialize_native_tool_catalog` validates each
`decoded_result_schema` by serializing it, then the common wire projector
serializes it again for description text. **Decision:** reuse that call-local,
validated string and the common `decoded_result_description` framing function;
continue running `sanitize_wire_tools` on the documented definition. Native
metadata rejection still precedes function checks and permission filtering;
ordinary wire preflight still withdraws invalid metadata without dropping the
tool. No cache, invalidation lifetime, policy control or result evidence changes.
**Alternative rejected:** caching the whole catalog adds state without evidence
of repeated calls in the application entry (currently one call per execution).

benchmarks/ --parent 15b9ff6ee5 --samples 200 (retired to git history)
loads the exact parent's two catalog functions from Git; without `--parent` it
loads the candidate functions. Both borrow the same current dependencies and
12 synthetic declaration fixtures, never execute tools or call storage/providers.
Fresh processes alternate parent/candidate; complete catalog hashes and unchanged
borrowed-input hashes gate observations. This is a catalog-kernel comparison,
not application latency or a claim about the dominant harness cost.

Three alternating local pairs (200 catalogs per process):

| pair | parent serializations/catalog | candidate | parent median thread CPU, µs | candidate | parent median wall, µs | candidate |
|---|---:|---:|---:|---:|---:|---:|
| 1 | 24 | 12 | 303.885 | 222.880 | 305.796 | 223.471 |
| 2 | 24 | 12 | 306.845 | 221.330 | 308.051 | 222.100 |
| 3 | 24 | 12 | 302.475 | 224.475 | 304.076 | 225.396 |

All six fixture hashes:
`96d60c61dbf41d39f0fce3e656ac3405bb1c2fe84ffd2b0b1eb9ec7f91d9dc12`;
complete output hashes:
`870e6f34312fceb62144fe0ac2c2024f1c20e30973bdad3626f4e206fdb9d4b3`.

Per-fixture deterministic evaluation in
the owning crate's test suite (parent/candidate output
parity, no human intervention, no executed tool calls/retries/tokens in either
arm; processing counts are the measured difference):

| fixture | exact output | parent serializations | candidate |
|---|---|---:|---:|
| empty declaration | match | 2 | 1 |
| object type | match | 2 | 1 |
| Unicode title | match | 2 | 1 |
| nested union | match | 2 | 1 |
| mixed scalar enum | match | 2 | 1 |
| tuple normalization | match | 2 | 1 |
| numeric root keys | match | 2 | 1 |
| numeric nested keys | match | 2 | 1 |
| definition/reference | match | 2 | 1 |
| escaped text | match | 2 | 1 |
| object intersection | match | 2 | 1 |
| wide properties | match | 2 | 1 |

The count specification failed with 2 instead of 1 on all 12 parent cases
before implementation. Focused contracts also pin strict invalid/oversized
metadata refusal even outside the permission subset, multi-defect error order,
source/result isolation and continued wire-schema refusal. The benchmark
self-check is the owning crate's test suite.

## Settled Responses function preparation

**Problem (located evidence):** the shared Responses outbound adapter rebuilt
flattened function-tool dictionaries on every request even when final tool-wire
projection had already retained the same immutable rows. The normal task path
supplies that per-task row carrier in
`orchestrator/_tool_request_metadata`; Anthropic already memoizes its own
translation. This is separate from native declaration serialization (24→12),
directory assembly, cold initialization and token/fee ledgers.

**Decision:** `_convert_tools` retains one flattened immutable twin in each
settled source row's existing memo. Alias allocation and collision validation
still run against the current request's reverse map before reuse; the retained
entry also checks the resolved alias. Mutable inputs still produce fresh mutable
outputs. The memo is owned by its row, not a task lookup, process cache or pool;
a replaced row recomputes and a withdrawn tool cannot be selected from it.
No route, policy, permission, visibility or retention control is cached.

The executable measurement is
the owning crate's test suite. It feeds seven ordinary
request preparations through `prepare_request`, appending a distinct synthetic
assistant function call and tool return between requests. The matched fresh arm
uses the same synthetic catalog, rules, messages and config without retained
rows. Complete serialized provider bodies must match at each request, including
history, schema fields, output controls and private-field removal. Keeping all
returned function rows alive makes distinct identities an exact count of
new returned flattened rows, not total Python allocations or a timing proxy. The unmodified adapter failed
with **84 constructions for 12 tools × 7 requests**; the changed adapter performs
**12**, leaving 72 duplicate constructions unperformed.

Controlled two-request cases retain exact fresh-arm wire parity:

| change after first request | constructions of original function rows across both requests |
|---|---:|
| system rules, output budget, Responses feature profile, named tool choice | 12 each |
| schema, description, strictness, in-place mutable source edit | 13 each |
| visibility subset, permission catalog withdrawal | 12 each; only two tools sent afterwards |
| Tool Search mode | 12; discovery additions excluded from this original-row count |
| reordered catalog | 24; positional settlement deliberately replaces these rows |

The feature-profile case uses the same synthetic GPT-5.6 request history through
`prepare_request`, transitioning `compatible` → `openai` without OAuth or provider
I/O. It independently asserts that `include` is absent before the transition and
is exactly `['reasoning.encrypted_content']` afterwards, in addition to complete
warm-versus-fresh wire equality and 12 retained original-function rows across the
two requests. This tests an effective feature-profile change, separately from
the direct converter's default↔Codex dialect coverage.

Rule/config changes do not invalidate a pure flattened twin when its input row
and resolved alias have not changed; the complete request is still prepared anew.
Long-name reverse maps and collisions are checked with warm memo entries;
ordinary mutable callers never share their returned function dictionaries.
**Alternative rejected:** caching the entire tool projection would cache live
visibility/config decisions and need a separate invalidation authority. Extending
identity reuse across reorder would expand the settled-row owner's scope without
being needed for stable normal reuse.

These are local synthetic operation counts only: no provider dispatch, real
prompt/account reads, storage, rollout, latency measurement or invoice-savings
claim. They establish this one removed repeated preparation, not a dominant
whole-harness cost or full-loop performance improvement.

## Wave P5: Agent execution hot paths, streaming, projection, turn startup, and snapshot replay (2026-12-14)

- **Problem**: Profiling and structural audit of the Rust execution stack (`tofu-core-rs`, `tofu-front-host`, `tofu-server`, `tofu-tasks`) identified multiple O(N²) hot loops and redundant copies/round-trips on long turns and turn startup:
  1. Streaming tool-call accumulation (`packages/tofu-core-rs/src/stream.rs`, `packages/tofu-core-rs/src/stream/anthropic.rs`) re-formatted `arguments` via `format!("{prev}{delta}")` and ran full `serde_json::from_str` on every partial argument chunk; `packages/tofu-core-rs/src/stream/framer.rs` scanned UTF-8 via `char_indices()`, took/reallocated `self.line`, and joined `Vec<String>` per SSE frame; `packages/tofu-core-rs/src/stream/reasoning.rs` re-sorted and validated full order on every token delta.
  2. `LiveProjection` (`packages/tofu-core-rs/src/engine/serve/adapters.rs`) cloned the entire `committed_segments` prefix and linearly scanned `tool_segments` for duplicate `blockId`s on every tool round, and cloned each `tool_rounds[idx]` row on every `index_row` update even when only updating in-place.
  3. Resident wake-to-claim (`packages/tofu-core-rs/src/engine/serve.rs`) ran `sweep_idle_queues_and_dispatchables` synchronously before re-probing `claim_horizon` and cloned the full claimed job JSON payload up front solely for panic settlement; `packages/tofu-core-rs/src/canonical.rs` cloned whole messages and `tool_calls` arrays across each normalization stage.
  4. `CommandControlClient`/`CommandControlServer` (`packages/tofu-core-rs/src/engine/resident/control_client.rs`, `packages/tofu-core-rs/src/engine/resident/control_server.rs`) built intermediate `serde_json::Value` maps, double-allocated every framed buffer, spawned a fresh OS thread per connection, and joined `conn_handles` under a shared mutex.
  5. HTTP turn submission (`packages/tofu-front-rs/host/src/routes/conversations_ext/turn_submit.rs`) serialized independent storage reads, fetched `model_routing.get` twice on Antigravity routes, recompiled `CompiledAuthority` and called `fs::canonicalize(data_dir)` on every turn.
  6. Server dispatch and embedded execution host (`packages/tofu-server/src/dispatch_effects.rs`, `packages/tofu-server/src/execution_host/host.rs`) issued two `conversation.get` calls in `wake_coordinator`, ran a redundant `lanes_head_commit` after `lanes_create_with_admin_lock`, forced a guaranteed-stale `sync_sequence: 0` double-fetch in `durable_worker_probe`, cloned full `StartRequest` messages for error handling, and polled terminal status with a 20 ms sleep loop.
  7. Snapshot replay (`packages/tofu-tasks/src/snapshot_replay.rs`) re-canonicalized and SHA-256 hashed the entire `0..prefix_length` prefix on every delta round (O(R²)) and cloned full message histories three times per round.
- **Decision**:
  1. Added an O(delta) incremental `JsonObjectScanner` per streaming tool slot in `stream.rs` (short-circuiting `closed_by_next_or_finish` before JSON parsing and mutating `arguments` in-place via `push_str`), switched Anthropic `input_json` to `HashMap<i64, String>` with in-place `push_str` and `validated_input_blocks`, switched `framer.rs` to byte scanning + single reusable `line`/`data_buf`, and added dirty-tracked O(1) steady-state validation in `reasoning.rs`.
  2. Rewrote `LiveProjection::emit_segments_tail_diff` to diff/mutate only `[base..]` in-place, maintained `seen_block_ids: HashSet<String>` for O(1) duplicate checks, and split `index_row_into` borrows so rows clone only when inserted.
  3. Deferred `sweep_idle_queues_and_dispatchables` via `sweep_pending` until `claim_horizon` reports no immediately claimable job (re-probing `claim_horizon` after sweeping so no reaped/dispatched work waits for `HORIZON_REANCHOR_MS`), replaced `job.clone()` with scalar `PanicJobIdentity`, and converted `canonical.rs` passes to in-place owned `Map<String, Value>` mutation.
  4. Preserved the strict `command_control_v1` one-connection-per-request wire contract and 4-field response envelope (`contracts/command_control_v1.json`), while eliminating intermediate `Value` maps and double-allocated frame buffers (`encode_frame_serializable` with `serde_json::to_writer`), fast-pathing `"127.0.0.1"` `SocketAddr` construction, and using an uncapped demand-driven idle-worker executor (`Condvar`, zero concurrency cap, zero TTL).
  5. Overlapped `load_conversation_meta` + `model_routing.get` and `coordinator_turn_scope` + `owned_references` via `tokio::join!`, reused `prefetched_routing` in the Antigravity branch, memoized `canonical_data_dir` by path, and cached `Arc<CompiledAuthority>` keyed by exact `(owner, revision, model_inference_defaults.json stamp, doc equality)`.
  6. Combined `coordinator_models` into one `conversation.get`, returned `"head"` from `lanes_create_with_admin_lock` (`workspace_with_head`), replaced `durable_worker_probe`'s `turn.sync.page(0)` with `turn.sync.snapshot(turn_limit: 1)`, avoided cloning `StartRequest` in `host.rs`, and replaced the 20 ms sleep poll in `wait_for_terminal` with `TaskControl::wait_for_terminal`'s `Condvar`.
  7. Added lazy rolling SHA-256 prefix state memoization (`HashedBaseline`) and in-place delta application in `snapshot_replay.rs` (eliminating O(R²) prefix hashing and redundant history/payload clones).
- **Alternatives considered**:
  - Pooling persistent keep-alive TCP sockets on `command_control_v1` (rejected: violates `contracts/command_control_v1.json` one-connection-per-request contract enforced by commit `6c07df4cb`).
  - Adding TTL/size-capped LRU caches or fixed worker-pool bounds (rejected: violates AGENTS.md Principles 3 and 5; every cache uses exact revision/file-stamp invalidation and worker reuse is uncapped).
- **Reproducible `--release` benchmark results** (`--test-threads=1`, base `af0800031` vs Wave P5, `packages/tofu-core-rs/tests/bench_suite.rs` and `packages/tofu-tasks/src/snapshot_replay.rs`):

| Benchmark | Metric | Baseline (`--release`) | Wave P5 (`--release`) | Speedup |
|---|---|---:|---:|---:|
| `bench_stream_large_tool_call` (103,641 B, 3,000 chunks) | OpenAI Chat | 77.96 ms | 9.72–11.33 ms | **6.9–8.0×** |
| `bench_stream_large_tool_call` (103,641 B, 3,000 chunks) | Anthropic | 89.63 ms | 13.36–18.19 ms | **4.9–6.7×** |
| `bench_live_projection_long_turn` (100×10 KB tool rounds + 1,000 deltas) | Tools / Total | 28.63 / 29.97 ms | 9.25 / 10.37 ms | **3.1× / 2.9×** |
| `bench_canonical_build_body_long_history` (200 msgs w/ 10 KB results, 20 runs) | p50 / Total | 1,499.16 µs / 32.07 ms | 556.51 µs / 14.00 ms | **2.7× / 2.3×** |
| `bench_control_rpc_roundtrip` (500 sequential RPCs) | p50 / p99 / Total | 259.63 / 483.69 µs / 137.00 ms | 123.57 / 183.05 µs / 60.95 ms | **2.1× / 2.6× / 2.2×** |
| `bench_snapshot_replay` (100 delta rounds, 201 final msgs) | Total | 52.26 ms | 10.69 ms | **4.9×** |

## Wave P6: Turn bind-to-first-token latency, startup deduplication, complete monotonic `timingTrace`, and frontend SSE sync hygiene (2026-12-14)

- **Problem**: End-to-end forensic tracing of slow interactive chat turns (`mxmp0b8bf3nk2n`, `gemini-3.8-flash`) revealed four compounding bottlenecks across backend dispatch, engine startup, observability, and frontend SSE sync:
  1. **Bind / claim latency (1.5–2.6 s)**: `turn_submit.rs` neither called `notify_conv_changed` nor sent an async `"wake"` hint to the resident engine on `turn.create_pair` success; `tofu-engine serve`'s claim loop still ran `sweep_idle_queues_and_dispatchables` synchronously on the claim thread and issued an extra `claim_horizon` roundtrip even after `worker_watch` reported a `queue` generation bump or explicit `"wake"` cancellation; `WatchWake::begin_watch` could miss a wake arriving between `claim_horizon` and `begin_watch`.
  2. **Engine startup overhead (2.6–5.7 s)**: `execute_job.rs` issued 4–5 duplicate `read_turn_record` RPCs per turn, fetched `model_routing.get` 3–4 times (primary route, eager `build_compaction_summarizer`, unconditional `scheduled_provider` even when `working_view` is `None`, and `resource_context::build_system_context`), committed an unconditional WAL-fsync `record.put(tool_wire_baseline_v1)` even when the baseline was unchanged, executed ~15 independent read-only storage queries serially, re-read `AGENTS.md`/`My Context`/`SKILL.md`/`server_config.json` from FUSE on every turn, and `session.rs::prepare_ledger` issued a duplicate `compile_round_context` RPC on Turn 1 and cold resumes.
  3. **Incomplete `timingTrace` and zero TTFT**: `LiveProjection` started its clock after engine startup had already completed, hardcoded `ttftMs: 0`, and omitted `spans` (`startup`, `round`, `llm_ttft`, `llm`, `tool`, `finalize`) and `statusHistory`; `provider_wire.rs` did not measure wire-level TTFT on first streamed token.
  4. **Frontend sync thrash and opaque status copy**: `turn-runtime.ts::onTurnDelta` rejected `turn.upsert` at revision `N` arriving right after `turn.create_pair`'s HTTP ACK at revision `N+1`, triggering a false `projection-revision-gap` SSE teardown and full `/sync` reload (~735 ms) on every turn submit; `conversation-event-multiplexer.ts` closed native SSE while a tab was hidden without pausing `ConversationSyncCoordinator`'s silence timer, generating fake `heartbeat-timeout` degradations on tab return; internal jargon (`绑定本服务器的任务调度器` / `执行名额` / `等待执行状态更新`) confused end users.
- **Decision**:
  1. **Dispatch & claim**: Trigger `routes.notify_conv_changed` and a detached non-blocking `wake_resident` after `turn.create_pair` in `packages/tofu-front-rs/host/src/routes/conversations_ext/turn_submit.rs`; move `sweep_idle_queues_and_dispatchables` onto a dedicated coalescing `BackgroundSweeper` thread in `packages/tofu-core-rs/src/engine/serve.rs`; add lost-wake-free lock ordering in `WatchWake::begin_watch`/`wake`; skip redundant `claim_horizon` and claim directly on `queue`-generation bumps or explicit `"wake"` cancellations.
  2. **Startup deduplication & parallelism (zero tuning knobs)**: Reuse one `read_turn_record` per turn (`resolve_scope_with_turn`, `antigravity::run`, `timer_creation_allowed`, `device_wait_allowed`, main execution); add turn-scoped `CachedModelRoutingStore` shared into `resource_context::build_system_context_with_authority`; make `CompactionSummarizer` lazy via `LazyCompactionSummarizer` (`OnceLock`); guard `scheduled_provider` behind `working_view.is_some()`; skip `record.put(tool_wire_baseline_v1)` when unchanged; parallelize independent Group A (binding/charter/publication/routing/MCP/baseline/disclosure) and Group B (history/stable context/resource atlas/owner memories/watchdog/mailbox) startup waves via `std::thread::scope`; add exact `(dev, ino, len, mtime, mtime_nsec)` file-stamp caching in `memory_index.rs`; eliminate redundant `compile_round_context` in `session.rs::prepare_ledger`.
  3. **Complete server-monotonic `timingTrace` & real TTFT**: Measure first-token `ttft_ms` in `provider_wire.rs`, propagate `first_ttft_ms` in `cost.rs`, bind `LiveProjection::with_timing_origin` at `start_attempt`, record `TurnTimingRecorder` spans (`turn`, `startup`, `round`, `llm_ttft`, `llm`, `tool`, `finalize`) and `statusHistory` across both native and external runtimes, and attach `model` to `round_start`'s `waiting_model` live phase.
  4. **Frontend SSE hygiene & plain-language copy**: Check full effect reflection in `turn-runtime.ts::onTurnDelta` before declaring `projection-revision-gap`; emit `'suspend'`/`'resume'` and expose `suspended` from `conversation-event-multiplexer.ts` so `ConversationSyncCoordinator` pauses its silence timer while hidden; replace scheduler/slot jargon across all 7 locales (`frontend/src/i18n/locales/*.json`) and `live-phase.ts` fallbacks.
- **Alternatives considered**:
  - Cross-turn TTL caches for model routing or disk files (rejected: violates AGENTS.md Principle 5; `CachedModelRoutingStore` is strictly turn-scoped and `memory_index.rs` uses exact stat-stamp invalidation).
  - Skipping `turn.upsert` emission in TofuDB on `turn.create_pair` (rejected: would break clients subscribed solely via SSE without the submitting HTTP response; checking effect reflection in `onTurnDelta` preserves SSE completeness while eliminating the false gap).

## Round 2 Wave R2-A: Streaming SIMD/zero-buffer decode, event-driven `run_command`, HTTP/2 ALPN multiplexing & turn-start coalescing (2026-12-14)

- **Problem**: Four remaining per-round CPU, I/O, and connection overheads in `packages/tofu-core-rs/`:
  1. `stream/framer.rs` and `stream.rs` scanned UTF-8 lines without SIMD byte search, emitted boxed `serde_json::Value` deltas on every text/thinking/tool-arg token, and `engine/provider_wire.rs::stream_decode` buffered the entire raw HTTP-200 SSE payload into `body: Vec<u8>` solely to re-parse Anthropic billing usage and `response_id` after stream end.
  2. Foreground `run_command` (`engine/tools/command.rs`, `engine/tools/command_stdin.rs`) polled child exit at 100 Hz (`COMMAND_POLL_MS = 10`, producing a ~12 ms p50 floor on `true`), spawned a per-command `/proc` stdin-probe thread eagerly even for short commands, and re-read/re-parsed `tofu.toolchains.json` on every invocation.
  3. Outbound HTTPS provider calls (`engine/provider_wire.rs`) negotiated HTTP/1.1 only (`alpn_protocols` omitted `h2`), opening one TLS/proxy connection per concurrent worker turn to the same provider origin.
  4. Turn start (`engine/serve/execute_job.rs`) issued two sequential `record.get` RPCs (`tool_wire_baseline_v1` + `tool_disclosure_state_v1`) on the non-prefetched path and wrote `tool_wire_baseline_v1` unconditionally even when the projected baseline was unchanged.
- **Decision (zero `unsafe` code added; zero tuning hyperparameters; hardware never limits work)**:
  1. **Zero-copy SIMD streaming & zero-buffer HTTP-200 decode (`packages/tofu-core-rs/src/stream/framer.rs`, `packages/tofu-core-rs/src/stream.rs`, `packages/tofu-core-rs/src/stream/anthropic.rs`, `packages/tofu-core-rs/src/stream/responses.rs`, `packages/tofu-core-rs/src/stream/gemini.rs`, `packages/tofu-core-rs/src/engine/provider_wire.rs`)**: Switched `IncrementalFramer` to `memchr::memchr2(b'\r', b'\n', ...)` + zero-alloc `feed_bytes_each`; added SIMD `memchr2`/`memchr3` `ToolArgJsonState` scanning with dirty-slot tracking and unboxed fast-path `Translated::{TextDelta, ThinkingDelta, SignatureDelta, ToolArgDelta, BlockClosed}` variants; captured `AnthropicBillingTracker`, `OpenAiBillingStreamObserver`, and `response_id` inline during the single streaming pass so HTTP-200 streaming responses retain 0 raw SSE body bytes (non-2xx error bodies still captured verbatim).
  2. **Event-driven foreground `run_command` & exact toolchain cache (`packages/tofu-core-rs/src/engine/tools/command.rs`, `packages/tofu-core-rs/src/engine/tools/command_stdin.rs`)**: Replaced polling with a `ForegroundWake` `Condvar` hub woken immediately by a blocking `child.wait()` waiter thread (non-handoff) or pipe EOF / cancel / interrupt / handoff / stdin-reply signals (interactive handoff); deferred `command-stdin-probe` thread spawn until pipes remain open past first wait and suppressed spurious wakeups on `Reader::None`; cached parsed `tofu.toolchains.json` in-process keyed by exact `(canonical_path, mtime, len, tmp_roots)` witness with immediate eviction on edit while still checking toolchain directories dynamically.
  3. **Outbound HTTP/2 ALPN multiplexing (`packages/tofu-core-rs/src/engine/provider_wire.rs`)**: Enabled `alpn_protocols = ["h2", "http/1.1"]` on `HttpStreamingTransport` TLS configs (keeping `EngineRouteProbe` on `http/1.1`), backed by a lazy single-thread Tokio `tofu-h2-io` reactor and single-flight `H2Pool` keyed by `KeepAliveKey { scheme, host, port, proxy }`. Concurrent HTTPS/proxied LLM requests multiplex over 1 warm TLS connection with exact flow-control release and per-stream `RST_STREAM(CANCEL)`, transparently falling back to the HTTP/1.1 keep-alive pool whenever ALPN selects `http/1.1` or plaintext `http://`.
  4. **Turn-start RPC coalescing (`packages/tofu-core-rs/src/engine/serve/execute_job.rs`)**: Reuses Wave P6's prefetched surface state when available, batches `tool_wire_baseline_v1` + `tool_disclosure_state_v1` via `StorageV2Client::query_many` on the non-prefetched path, and skips `record.put` when `projection.next_baseline` equals the stored baseline.
- **Alternatives considered**:
  - Keeping raw HTTP-200 SSE buffering behind a size cap (rejected: arbitrary cap violates Principle #5 and still copies/re-parses).
  - Using `pidfd_open`/`waitid` FFI or spawning a fixed-size HTTP/2 worker pool (rejected: `#![forbid(unsafe_code)]` / Principle #3 hardware independence; `Condvar` + single-flight `h2` multiplexing is zero-unsafe and uncapped).
- **Reproducible `--release` benchmark & live verification results** (`packages/tofu-core-rs/tests/bench_suite.rs` `--test-threads=1`, `packages/tofu-core-rs/tests/engine_provider_wire.rs`):

| Benchmark / Probe | Metric | Baseline (`0676ebdb8`, `--release`) | Wave P5 (`--release`) | Wave R2-A (`--release`) | Speedup |
|---|---|---:|---:|---:|---:|
| `bench_r2a_streaming_tool_args_and_run_command` (33,647 B, 1,463 deltas) | OpenAI Chat p50 / p99 | 18,880.70 / 19,248.76 µs | — | **4,000.31 / 5,483.17 µs** | **4.7×** (-78.8%) |
| `bench_r2a_streaming_tool_args_and_run_command` (33,647 B, 1,463 deltas) | Anthropic p50 / p99 | 21,830.69 / 24,579.90 µs | — | **2,648.33 / 2,711.66 µs** | **8.2×** (-87.9%) |
| `bench_stream_large_tool_call` (103,641 B, 3,000 chunks) | OpenAI Chat / Anthropic | 77.96 / 89.63 ms | 9.72–11.33 / 13.36–18.19 ms | **6.74 / 5.53 ms** | **11.6× / 16.2×** vs base |
| `bench_r2a_streaming_tool_args_and_run_command` (`run_command true`, n=25) | p50 / p99 | 12.29 / 12.66 ms | — | **2.84 / 4.23 ms** | **4.3× / 3.0×** |
| `https_h2_alpn_multiplexes_concurrent_streams_over_single_tls_connection_with_per_stream_cancel` | 5 concurrent streams (peak 4 in-flight) | 5 TLS handshakes | — | **1 TLS connection** (`accept_count == 1`) | **5× fewer TLS handshakes** |
| `stream_decode_zero_buffers_http200_while_capturing_verified_usage_and_response_id` | HTTP-200 raw SSE retained buffer | 100% full SSE body | — | **0 bytes** (verified usage + `response_id` inline) | **-100% SSE retention** |

## Wave 7 Track B: Execution host reliability + streaming, PushHub, storage, memory, and boot hot paths (2026-12-16)

- **Problem**: Reliability and hot-path audit across `tofu-runtime`, `tofu-server`, `tofu-front-host`, `tofu-storage-client`, `tofu-core-rs`, and `tofu-memory` identified six structural defects and redundant hot-path costs:
  1. **Execution host reliability**: Dual-written steers (recorded in both durable storage and `TaskControl`) skipped `self.inner` during `confirm_steers`/`requeue_steers`, while `TaskControl::requeue_steers` parked live-only steers into an unread `queue.requeued` field; a panicking settlement observer bypassed `inner.active.remove`, wedging the task forever while `inner.settled` grew unbounded over long uptimes; `with_storage_readiness_fence` dropped attached `settlement`/`commands`/`human_gates` registries; `abort_conversation` cancelled only the first lexicographic active task; `shutdown()` did not call `storage_fence.begin_drain`; and a panic inside `TaskRuntime::finish_captured` left `state.terminalizing = true` permanently (`TaskError::Busy`).
  2. **Turn-start and command-id hygiene (`packages/tofu-server/src/execution_host/storage.rs`)**: `ports()` eagerly resolved `compaction_summarizer` (running OAuth/provider/routing RPCs and cloning `StartRequest.messages`/`provider.tools`) even on turns that never compact, computed `estimate_tool_schemas_tokens` twice per turn, and generated reusable `command_id`s (`tool-baseline:{attempt_id}`, `compaction-usage`, `channel-outbox-wake`) that could trip `database_conflict`.
  3. **PushHub fan-out (`packages/tofu-front-rs/host/src/push/hub.rs`, `packages/tofu-server/src/execution_host/push_sink.rs`)**: `PushHub::client_count()` locked `self.meta`; `PushHubEventSink` re-resolved `(owner_id, conv_id)` on every event, cloned the event JSON map to stamp `"channel"`/`"task"`, and serialized full frames even for unsubscribed background/swarm tasks.
  4. **Headless `/v1/chat/completions` streaming (`packages/tofu-front-rs/host/src/routes/llm_live.rs`, `packages/tofu-front-rs/host/src/routes/llm_live/task_journal.rs`)**: Per-token `journal.append_delta(delta).await` blocked SSE forwarding on every token's storage roundtrip, and `handle_chat_stream_direct` parsed each Anthropic SSE `data:` payload three times (usage observer, stop check, OpenAI chunk translator).
  5. **Storage batching, memory BM25, and server boot**: `StorageV2Client::query_many` cloned owned payload `Map`s; sequential N+1 storage loops existed in `packages/tofu-front-rs/host/src/routes/projects/lead_deliverables.rs`, `packages/tofu-front-rs/host/src/routes/research.rs`, and `packages/tofu-core-rs/src/engine/serve/coordinator_binding.rs`; `packages/tofu-memory/src/search.rs` rebuilt an ephemeral `MemKv` + `Bm25Index` on every search; `packages/tofu-server/src/server.rs` ran `sweep_orphaned_foreground_commands` synchronously on the accept path and serialized `bootstrap_personal_admin_key` with `recover_orphaned_turns_on_boot`; and `packages/tofu-front-rs/host/src/routes/conversations_ext.rs` recovered active owners sequentially.
- **Decision (zero `unsafe` code; zero tuning hyperparameters; strictly `ResourceClass::Retention` for caches)**:
  1. **Execution host & runtime reliability**: Tracked per-`blockId` `SteerProvenance` in `LiveSteerStore` so dual-written steers route to both lanes while live-only steers return to the front of `TaskControl`'s pending queue; wrapped settlement observers in `catch_unwind` and bounded `inner.settled` with generation-tracked FIFO `ResourceClass::Retention` eviction; preserved attached registries across `with_storage_readiness_fence`, cancelled all active tasks in `abort_conversation`, drained `storage_fence` on `shutdown()`, and cleared `state.terminalizing` via an RAII `Drop` guard in `packages/tofu-runtime/src/task.rs`.
  2. **Lazy compaction & single schema count**: Deferred `compaction_summarizer` resolution behind `LazyCompactionSummarizer` (`OnceLock`, capturing lightweight routing metadata with zero `messages`/`tools` clone), ran `estimate_tool_schemas_tokens` once per `ports()`, and incorporated payload hashes/monotonic nonces into `tool-baseline`, `compaction-usage`, and `channel-outbox-wake` command IDs.
  3. **Lock-free & zero-alloc unsubscribed `PushHub`**: Replaced `client_count()` mutex locking with `AtomicUsize`, added `PushHub::deliver_lazy` invoking the frame builder only when matching subscribers/observers exist, cached immutable `(owner_id, conv_id)` per `task_id` with terminal eviction (`ResourceClass::Retention`), and serialized `BorrowedPushFrame<'a>` directly without cloning events.
  4. **Backpressure-coalesced journaling & 1× SSE parse**: Forwarded headless SSE frames immediately while coalescing pending deltas behind at most one in-flight `event.append` commit via `tokio::select!` (synchronous flush before terminal event; zero timers/debounce), and parsed each SSE `data:` payload once via `parse_sse_line` shared across usage, Anthropic stop detection, and OpenAI chunk translation.
  5. **Borrowed storage batching, single-pass BM25, and concurrent boot**: Added `StorageV2Client::query_many_refs` / `query_many_refs_async` wired through `StorageV2ApiPort`, batched N+1 storage loops in `lead_deliverables.rs`, `research.rs`, and `coordinator_binding.rs`, replaced ephemeral `MemKv`+`Bm25Index` construction in `packages/tofu-memory/src/search.rs` with single-pass query-term-only Okapi BM25 scoring (bit-for-bit IEEE-754 parity verified against `Bm25Index`), offloaded `sweep_orphaned_foreground_commands` via `spawn_blocking`, overlapped `bootstrap_personal_admin_key` and `recover_orphaned_turns_on_boot` via `tokio::join!`, and parallelized multi-owner boot recovery via `futures_util::future::join_all`.
- **Alternatives considered**:
  - Adding a timer-based debounce window for headless stream delta journaling (rejected: violates Principle #5; backpressure coalescing behind one in-flight storage future adapts automatically to storage latency with zero latency penalty and zero knobs).
  - Unbounded `inner.settled` or unconditional `PushHub` frame formatting (rejected: leaks unbounded retention state over weeks of uptime and wastes serialization CPU/memory on unsubscribed swarm tasks).

## Wave P8: Copy-on-write `LiveProjection` staging, owned canonical/Gemini wire, host multi-turn batching & FUSE `spawn_blocking` offload (2026-12-24)

- **Problem**: Root-cause audit of long multi-round turns and host read/submit routes (`packages/tofu-core-rs/`, `packages/tofu-front-rs/host/`) identified five structural scaling bottlenecks:
  1. **Quadratic `LiveProjection::prepare_staged` staging (`packages/tofu-core-rs/src/engine/serve/adapters.rs`)**: Every streamed event cloned the entire `ProjectionAccumulator` (`tool_rounds`, `tool_segments`, `committed_segments`, `file_changes`, `rolled_back`, `bg_command_injects`, and lookup maps/sets) in order to support transactional rollback on storage commit failure, causing $O(R^2)$ deep JSON cloning across multi-round turns.
  2. **Redundant full-history clones and double Gemini explicit-cache JSON parse/serialize (`packages/tofu-core-rs/src/{canonical.rs,wire.rs,engine/provider_wire.rs}`)**: `provider_wire.rs` passed owned message vectors by `&[Value]` into `canonical::build_body_for_engine`, deep-cloning every message/media payload a second time; `wire::to_gemini` took `&Msg` and cloned every message/part; `gemini_extract_cacheable_prefix_from_payload` serialized `systemInstruction`, `tools`, and `contents` twice solely to measure `prefix_bytes`, and `gemini_apply_cached_content_to_payload` re-parsed the entire finalized Gemini payload from bytes a second time.
  3. **Duplicate tool-schema token estimation & serial coordinator board reads (`packages/tofu-core-rs/src/engine/serve/execute_job.rs`, `coordinator_boards.rs`)**: `execute_job.rs` called `estimate_tool_schemas_tokens` twice (once for `context_budget`, once for `ledger_runtime_handles`); `coordinator_boards.rs` loaded `head_row` via sequential per-binding `record.get` RPCs.
  4. **Nested N+1 RPC amplification in `tofu-front-host` (`packages/tofu-front-rs/host/src/routes/{swarm.rs,conversations/sync_projection.rs,conversations/history_page.rs,conversations_ext/turn_references.rs,myday.rs}`)**: `/sync` and `/turns/history` hydrated `_swarmSnapshot` one turn/round/agent at a time (`Turns × Rounds × Agents` serial `swarm.session.get` + `record.get` RPCs); `turn_references.rs` fetched referenced conversations serially; `myday.rs` issued sequential `conversation.get` and non-steered `turn.get` RPCs per item.
  5. **Blocking FUSE filesystem I/O on Tokio async worker threads (`packages/tofu-front-rs/host/src/routes/{conversations_ext/turn_submit.rs,server_config.rs,projects/shared_files_handlers.rs}`)**: `ordinary_config` performed synchronous `server_config.json` reads (twice when falling back to defaults), `canonical_data_dir`, `ensure_managed_directory`, and `canonicalize_project_workspace` directly on async workers; `shared_files_handlers.rs` ran `capture_shared_file` (`std::fs` read/write/rename) inline in async handlers.
- **Decision (zero `unsafe` code; zero tuning hyperparameters)**:
  1. Replaced deep-cloned `ProjectionAccumulator` vectors and maps in `packages/tofu-core-rs/src/engine/serve/adapters.rs` with copy-on-write `SharedValue(Arc<Value>)` elements and `Arc<...>` index collections (`Arc::make_mut` on mutation), making `LiveProjection::prepare_staged` $O(1)$ structural sharing while preserving exact transactional rollback on `StagedProjection` drop.
  2. Added `canonical::build_body_for_engine_owned(Vec<Value>, ...)` with `strip_non_api_fields_owned`, switched `wire::to_gemini` to owned `Msg` move semantics, retained `parsed_root: Value` inside `GeminiCacheablePrefix` while computing exact `prefix_bytes` from `create_body.len()` minus JSON framing overhead, and added `wire::gemini_apply_cached_content_from_prefix` wired into `provider_wire.rs` (reducing Gemini explicit-cache path from 2 full parses + 4 serializes to 1 parse + 1 serialize).
  3. Deduplicated `estimate_tool_schemas_tokens` in `execute_job.rs` and batched `head_row` `record.get` lookups in `coordinator_boards.rs` via `query_many`.
  4. Added `hydrate_turns_swarm_snapshots` in `packages/tofu-front-rs/host/src/routes/swarm.rs` (wired into `sync_projection.rs` and `history_page.rs`) deduplicating live `swarm_status` in one `spawn_blocking` call, batch-checking `swarm.session.get` headers via `query_many_results`, and fetching all unresolved archive `(swarm_run_id, agent_id)` entries across all turns in one `query_many_results("record.get", ...)` batch; batched `recorded_run_status`, `turn_references.rs` (`conversation.get`), and `myday.rs` (`conversation.get` + `turn.get`) via `query_many` / `query_many_results`.
  5. Added `server_config::default_conversation_model_and_provider_from_dir` (1 read instead of 2) + `turn_submit::ordinary_config_async` (wired at all 3 async production callers: `turn_submit.rs`, `turn_attempt.rs`, `plan_execute.rs`) and `shared_files_handlers::capture_shared_file_blocking` (all 3 async upload/capture sites) offloading FUSE filesystem operations to `crate::spawn_blocking`.
- **Alternatives considered**:
  - Skipping transactional staging in `LiveProjection` and mutating live state directly (rejected: would leave corrupted in-memory projection on failed storage commits; `Arc`-based CoW retains exact rollback at $O(1)$ per untouched round).
  - Adding an in-process TTL cache for swarm snapshots or `myday` conversations (rejected: violates zero-hyperparameter Principle 5 and risks stale read-after-write views; single-request batching collapses RPC fan-out with zero staleness).
- **Verification**:
  - `tofu-core-rs`: `adapters::tests::prepare_staged_shares_untouched_rounds_and_segments_by_arc_and_rolls_back_on_drop` (proves exact `Arc::as_ptr` reuse across 64 heavy rounds and exact rollback on drop), `wire::tests::gemini_prefix_apply_from_prefix_matches_reparse_and_exact_byte_count` (byte-identical output and exact `prefix_bytes`), plus `adapters::`, `canonical::`, `wire::tests::gemini`, `coordinator_boards::`, `provider_wire::`, `--test execute_wire`, and `--test engine_provider_wire`.
  - `tofu-front-host`: `routes::swarm::tests::hydrate_turns_swarm_snapshots_batches_sessions_and_archive_records_across_turns` (proves 0 serial `query()` calls and exactly 1 `swarm.session.get` batch + 1 `record.get` batch across 4 turns × 2 rounds × 3 agents = 24 records), plus `swarm::`, `turn_references::`, `myday::`, `turn_submit::`, `shared_files`, `sync_projection`, and `history_page` suites.
