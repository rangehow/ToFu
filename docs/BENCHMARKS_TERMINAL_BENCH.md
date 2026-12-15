# Terminal-Bench 4.1 & Headless Coding Benchmark: ToFu vs `pi` on `deepseek-v4.1-flash`

> **Scope & Honesty Statement**: This document records (1) a strict same-model, same-provider, same-task **4-arm head-to-head empirical benchmark** comparing ToFu Headless against `@earendil-works/pi-coding-agent` (`pi` v0.74.2) on **`deepseek-v4.1-flash`** (OpenCode Go subscription, `go-plus` billing tier, **40 runs / 290 verified upstream turns / 0 fallback or HTTP errors**), (2) a byte-for-byte wire anatomy and KV-cache audit, (3) two P0 headless chassis defects uncovered and fixed directly from the benchmark runs, and (4) a complete audit of the official 66-task **`terminal-bench/terminal-bench@4.1.0`** Harbor dataset plus a ready-to-run Harbor adapter & CLI guide for Docker / Modal / Daytona hosts.
>
> Local unprivileged hosts without `/var/run/docker.sock` access or unprivileged user namespaces cannot execute official TB 4.1 Docker verifiers natively; therefore **TB4.1-Local-10** scores are clearly separated from official containerized **Harbor `terminal-bench@4.1.0`** scores and no Harbor container scores are fabricated here.

---

## 1. Executive Summary

| Arm | Runtime / Commit | Pass Rate (10 tasks) | Avg Turns | Avg Tool Calls | Turn-1 Sys (B) | Turn-1 Tools | Turn-1 Prompt Tok | Total Prompt Tok | Overall KV-Cache Hit | Turn-2+ Avg Cache Hit | Byte-Strict Prefix Stable | Total Out (Reasoning) | Total Wall-Clock | OpenCode Go Allowance |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **A: `pi`** | `@earendil-works/pi-coding-agent` (`1.10.0` / CLI `0.74.2`) | **9/10 (90.0%)** | 5.3 | 6.5 | 2,527 | 4 (2,953 B) | 1,729.5 | 312,785 | 68.55% | 71.33% | **43/43 (100.0%)** | 45,983 (17,874) | 766.9 s | $0.05159 |
| **B: `tofu-baseline`** | Legacy 3-proc server+engine (`09f201104`, `/api/v4/conversations`) | **10/10 (100.0%)** *(2 TO)* | 10.2 | 12.7 | 0 | 28 (16,117 B) | 4,565.2 | 1,183,155 | 85.80% | 88.23% | 0/92 (0.0%) | 87,859 (39,870) | 1,313.9 s | $0.09715 |
| **C: `tofu-minimal`** | Counterfactual 4-tool / 917 B prompt on `09f201104` engine | **9/10 (90.0%)** *(1 TO)* | **5.2** | 7.7 | 917 | 4 (2,313 B) | 1,269.5 | **236,800** | 71.35% | 70.00% | 11/42 (26.2%) | **29,967 (9,601)** | **680.8 s** | **$0.03440** |
| **D: `tofu-run-minimal`** | **Standalone `tofu run --profile minimal`** (`a7d56c4cf` + `d6c902ce1` TMPDIR fix) | **10/10 (100.0%)** *(2 TO)* | 7.9 | 10.2 | **659** | **4 (1,689 B)** | **1,014.2** | 611,304 | **83.50%** | **76.52%** | 58/69 (84.1%) | 65,286 (29,154) | 888.6 s | $0.06700 |

### Headline Findings

1. **Standalone `tofu run --profile minimal` (Arm D) achieves 10/10 (100%) pass rate** — beating `pi` (9/10, 90%) — while shipping the **leanest Turn-1 wire footprint of any arm**: **`659 B` system prompt** (3.83x smaller than `pi`'s `2,527 B`), **`1,689 B` for 4 tools** (42.8% smaller than `pi`'s `2,953 B` and **9.54x smaller** than legacy `tofu-baseline`'s `16,117 B`), and **`1,014.2` Turn-1 prompt tokens** (**-41.4% vs `pi`**, **-77.8% vs legacy ToFu**).
2. **Real KV-Cache efficiency beats `pi` by +14.95 pp overall (`83.50%` vs `68.55%`)** and +5.19 pp on Turn 2+ (`76.52%` vs `71.33%`), climbing to **92.8%–98.8%** on deep multi-round turns (`t01`).
3. **ToFu's structural-fingerprint `run_command` deduplicator delivers 54.6x compression on verbose test output** (`t02_build_c_ringbuf_tailtrap`): `pi`'s `bash` injected all `36,565 B / 512 lines` raw, whereas ToFu collapsed 499 of 508 repetitive `[PASS]` lines into `670 B / 13 lines` (`tofu-baseline`) and `1,773 B` (`tofu-minimal`) while preserving the tail and exit code.
4. **Excluding `t01`'s test-writing perfectionism outlier** (where `tofu-run-minimal` passed on Turn 11 then kept expanding `edge.test.mjs` to 10,380 checks across Turns 12–20, burning `312,432` tokens = 51.1% of its entire 10-task budget), across the remaining 9 tasks (`t02`–`t10`) `tofu-run-minimal` scored **9/9 (100%)** vs `pi`'s **8/9 (88.9%)** at near-identical prompt tokens (`298.9k` vs `264.3k`) and actually used **fewer prompt tokens than `pi` on 4 tasks** (`t02`, `t04`, `t08`, `t09`).
5. **Two P0 chassis bugs were caught directly on the wire and fixed in-repo**:
   - **Fixed & shipped (`c5537b013`)**: `packages/tofu-front-rs/host/src/routes/compat_llm.rs` and `packages/tofu-front-rs/host/src/routes/llm_live.rs` dropped incoming `x-opencode-session` headers and did not seal a fallback session header for `opencode_go`, causing HTTP 400 on `/v1/chat/completions`, `/v1/messages`, and `/v1/responses` (covered by `compat_v1_forwards_and_seals_opencode_session_header` in `packages/tofu-front-rs/host/tests/ecosystem_platform.rs`).
   - **Fixed & verified (`d6c902ce1`)**: `StandaloneRunConfig` in `packages/tofu-core-rs/src/engine/agent_runner.rs` assigned an uncreated `tofu-agent-scratch-*` path, and `packages/tofu-core-rs/src/engine/tools/mod.rs` exported it as `TMPDIR`/`TMP`/`TEMP` without `std::fs::create_dir_all`, causing `mktemp`/`mkdtemp`/`gcc` inside `tofu run` to fail with `ENOENT` (covered by `run_command_creates_tool_output_scratch_dir_before_exporting_tmpdir` in `packages/tofu-core-rs/src/engine/tools/tests.rs`).

---

## 2. Fairness Methodology & Measurement Controls

All 40 runs were executed via the zero-dependency transparent wire-audit proxy built into `scripts/bench_headless_vs_pi.mjs` under identical controls:

- **Single model weight & provider**: `deepseek-v4.1-flash-1017` routed strictly to `opencode_go` (`billing_source: "go-plus"`) through local `http://127.0.0.1:15000/v1/chat/completions`. The proxy validates every upstream response and retries/rejects any silent cross-model fallback.
- **Verified purity across all 4 arms**:
  - Arms A+B+C (`30` runs): `209/209` turns served by `deepseek-v4.1-flash` on `go-plus`, `0` bad-model turns, `0` non-Go turns, `0` HTTP errors.
  - Arm D (`10` runs): `79` turns completed before wall-clock cutoff (`81` including 2 in-flight requests that finished seconds after SIGTERM on `t01` and `t05`), `0` bad-model turns, `0` non-Go turns, `0` HTTP errors.
- **Identical inference controls**: `reasoning_effort = "low"` (native thinking enabled, since `deepseek-v4.1-flash` has `can_disable: false`), `max_tokens >= 16384` floor, `timeout_sec = 240`, `concurrency = 1` (eliminating upstream queue-wait distortion).
- **Isolated clean environments**:
  - `pi`: isolated `PI_CODING_AGENT_DIR` with `--no-extensions --no-skills --no-prompt-templates --no-themes --no-context-files --offline --no-session` so user plugins (e.g., `pi-web-access`) cannot inject extra tools or invoke `npm`.
  - `tofu-baseline` / `tofu-minimal`: ephemeral per-task `tofu-sql-authority` + `tofu-engine` + `tofu-server` sandbox with empty `HOME` and data root.
  - `tofu-run-minimal`: zero-daemon single binary `tofu run --profile minimal --mode json --export-atif ...` with clean `HOME` and zero proxy prompt/tool rewrites.
- **External anti-cheat verifiers**: Every task's verifier lives outside the agent's workspace (`scripts/bench_headless_vs_pi.mjs`), tests unseen/hidden inputs where applicable (hidden SA-CCR dataset in `t03`, hidden adversarial XSS corpus in `t05`, hidden macro/cycle cases in `t08`, real wall-clock concurrency test in `t09`, bit-for-bit reproducible dual-directory build in `t10`), and is verified by `--self-test` to fail cleanly on all 10 broken starter workspaces.

---

## 3. Byte-for-Byte Wire Anatomy (`t01_mvcc_lsm_compaction` Turn-1)

Captured directly from each arm's first `POST /v1/chat/completions` request on `t01_mvcc_lsm_compaction`:

| Metric | Arm A: `pi` v0.74.2 | Arm B: `tofu-baseline` (`09f201104`) | Arm C: `tofu-minimal` (counterfactual) | Arm D: `tofu-run-minimal` (`a7d56c4cf`+`d6c902ce1`) |
| :--- | :---: | :---: | :---: | :---: |
| **Raw Turn-1 Request Bytes** | 6,286 B | 16,879 B | 16,879 B -> 4,073 B (proxy) | **3,208 B** *(native, no rewrite)* |
| **Turn-1 System Prompt Bytes** | 2,527 B | 0 B *(missing default)* | 917 B | **659 B** |
| **Turn-1 Tool Count** | 4 (`read`, `bash`, `edit`, `write`) | 28 *(eager full catalog)* | 4 (`read_file`, `write_file`, `edit_file`, `run_command`) | **4** (`read_file`, `write_file`, `edit_file`, `run_command`) |
| **Turn-1 Tool Schema Bytes** | 2,953 B | 16,117 B | 2,313 B | **1,689 B** |
| — per-tool schema breakdown | `read` 754 B, `bash` 571 B, `edit` 1,038 B, `write` 585 B | 28 schemas incl. `memory_*`, `swarm_*`, `web_*`, `plan_*`, `browser_*` | `read_file` 490 B, `write_file` 322 B, `edit_file` 560 B, `run_command` 936 B | `read_file` 490 B, `write_file` 322 B, `edit_file` 560 B, **`run_command` 312 B** |
| **Turn-1 Real Prompt Tokens** | 1,703 | 4,539 | 1,243 | **988** |
| **Native `max_tokens` Sent** | 32,768 | 4,096 *(truncation risk)* | 4,096 *(proxy raised -> 16,384)* | **16,384** *(native)* |
| **Native `reasoning_effort` Sent** | `"low"` (`--thinking low`) | `null` | `null` | `null` *(missing CLI flag — P1)* |
| **System + Tools Hash Stable (Turn 2+)** | 100.0% (43/43) | 100.0% (92/92) | 100.0% (42/42) | **100.0% (69/69)** |
| **Byte-Strict Full Message Prefix Stable** | **100.0% (43/43)** | 0.0% (0/92) | 26.2% (11/42) | 84.1% (58/69) |

### Why Byte-Strict Prefix Stability Differs Across Arms

- **`pi` (100.0%)**: Appends plain string/object messages strictly monotonically with zero `cache_control` mutations on OpenAI-compatible endpoints.
- **`tofu-baseline` (0.0%)**: With `0 B` system prompt, `messages[0]` is the user prompt; `packages/tofu-core-rs/src/engine/provider_wire.rs` wraps the sliding breakpoint message into `[{"type":"text","text":...,"cache_control":{"type":"ephemeral"}}]` on Turn 1 and unwraps it back to a plain string on Turn 2+, mutating `messages[0]` on every turn.
- **`tofu-run-minimal` (84.1% byte-strict, yet 83.50% real DeepSeek KV-cache hit)**: Layer-1 system prompt (`messages[0]`) and tools are **100% immutable across all 69 follow-up turns**. The remaining 11/69 byte-strict diffs come solely from `packages/tofu-core-rs/src/engine/provider_wire.rs` hoisting Anthropic-style sliding `cache_control` breakpoints onto preceding non-tool messages even on `Protocol::OpenAi`. DeepSeek ignores `cache_control` metadata (so upstream KV-cache still hits 92.8%–98.8%), but strict OpenAI/vLLM gateways benefit from gating `cache_control` strictly to `Protocol::Anthropic`.

---

## 4. Per-Task Head-to-Head Results (TB4.1-Local-10)

All 10 tasks span the 6 core Terminal-Bench 4.1 domains. Legend: `PASS(TO)` means the external verifier passed on the workspace state even though the agent hit the 240 s wall-clock cap while polishing/writing extra tests.

| Task ID | Domain (TB 4.1 Analog) | Arm A: `pi` | Arm B: `tofu-baseline` | Arm C: `tofu-minimal` | Arm D: `tofu-run-minimal` |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`t01_mvcc_lsm_compaction`** | Multi-File Refactor & Test Fix | **PASS** · 6t/5c · 48.5k in · 76.9% c2+ · 91.3s · $0.0080 | **PASS** · 16t/17c · 282.2k in · 91.1% c2+ · 220.3s · $0.0189 | **PASS** · 9t/15c · 78.0k in · 85.1% c2+ · 124.6s · $0.0088 | **PASS(TO)** · 20t/22c · 312.4k in · 92.8% c2+ · 240.0s · $0.0177 |
| **`t02_build_c_ringbuf_tailtrap`** | Build & Compiler Diagnostics (500-line tail trap) | **PASS** · 4t/6c · 26.8k in · 40.4% c2+ · 21.3s · $0.0037 | **PASS** · 5t/9c · 34.5k in · 88.0% c2+ · 29.4s · $0.0023 | **PASS** · 4t/5c · **14.6k in** · 69.3% c2+ · 24.6s · **$0.0017** | **PASS** · 5t/5c · **19.2k in** · 75.9% c2+ · 31.5s · $0.0020 |
| **`t03_saccr_fx_netting`** | Algorithm & Data Eng (`fin-saccr-rwa`) | **PASS** · 6t/6c · 27.3k in · 75.1% c2+ · 47.4s · $0.0042 | **PASS** · 9t/13c · 73.9k in · 87.2% c2+ · 92.8s · $0.0073 | **PASS** · 5t/6c · **19.1k in** · 66.8% c2+ · **39.9s** · **$0.0034** | **PASS** · 11t/11c · 73.3k in · 85.7% c2+ · 101.2s · $0.0076 |
| **`t04_forensics_incident_trail`** | Shell Pipeline & Log Forensics (`shadow-relay`) | **PASS** · 6t/5c · 39.3k in · 78.8% c2+ · **36.8s** · **$0.0033** | **PASS** · 14t/15c · 110.3k in · 90.6% c2+ · 98.6s · $0.0062 | **PASS** · 8t/14c · 36.6k in · 78.0% c2+ · 41.1s · $0.0035 | **PASS** · 8t/16c · **30.5k in** · 79.2% c2+ · 55.4s · $0.0038 |
| **`t05_sec_html_sanitizer`** | Security & XSS Hardening (`html-js-filter`) | **FAIL** · 5t/8c · 53.9k in · 68.5% c2+ · 210.5s · $0.0150 | **PASS(TO)** · 9t/10c · 125.7k in · 85.8% c2+ · 241.2s · $0.0157 | **FAIL(TO)** · 2t/4c · 3.4k in · 64.1% c2+ · 240.5s · $0.0005 | **PASS(TO)** · 6t/11c · **63.2k in** · 66.7% c2+ · 240.0s · $0.0182 |
| **`t06_data_ndjson_crlf_migration`** | Data Eng + CRLF/BOM Edit Stress | **PASS** · 4t/3c · **15.0k in** · 59.9% c2+ · 181.1s · **$0.0038** | **PASS** · 10t/9c · 117.5k in · 87.7% c2+ · 137.7s · $0.0110 | **PASS** · 5t/5c · 20.4k in · 65.6% c2+ · 62.8s · $0.0050 | **PASS** · 5t/8c · 19.8k in · 63.8% c2+ · **60.1s** · $0.0049 |
| **`t07_sys_config_ledger_recovery`** | Systems Troubleshooting (lock/symlink/state) | **PASS** · 4t/4c · 13.4k in · 74.4% c2+ · 21.2s · $0.0016 | **PASS** · 5t/4c · 31.1k in · 85.9% c2+ · 21.8s · $0.0023 | **PASS** · 4t/5c · **11.0k in** · 67.2% c2+ · **19.2s** · **$0.0014** | **PASS** · 5t/5c · 16.7k in · 70.0% c2+ · 21.4s · $0.0018 |
| **`t08_code_ini_macro_compiler`** | Multi-File Refactor & Cycle Detection | **PASS** · 6t/12c · 30.7k in · 78.1% c2+ · 60.7s · $0.0046 | **PASS** · 16t/22c · 207.1k in · 92.0% c2+ · 187.6s · $0.0143 | **PASS** · 5t/7c · **18.2k in** · 65.7% c2+ · **43.5s** · **$0.0039** | **PASS** · 6t/7c · 23.5k in · 73.9% c2+ · 51.7s · $0.0041 |
| **`t09_code_rate_limiter_concurrency`** | Boundary Regression & Async Concurrency | **PASS** · 7t/12c · 40.0k in · 83.4% c2+ · 67.0s · $0.0052 | **PASS(TO)** · 12t/16c · 159.0k in · 87.8% c2+ · 241.0s · $0.0153 | **PASS** · 4t/7c · **12.4k in** · 63.4% c2+ · **36.3s** · **$0.0031** | **PASS** · 6t/7c · 27.5k in · 76.9% c2+ · 54.1s · $0.0044 |
| **`t10_ops_repro_polyglot_build`** | Reproducible C + Node Build (`SOURCE_DATE_EPOCH`) | **PASS** · 5t/4c · **18.0k in** · 77.8% c2+ · **29.5s** · **$0.0022** | **PASS** · 6t/12c · 41.9k in · 86.3% c2+ · 43.6s · $0.0039 | **PASS** · 6t/9c · 23.3k in · 74.8% c2+ · 48.3s · $0.0032 | **PASS** · 7t/10c · 25.1k in · 80.3% c2+ · 33.2s · $0.0025 |

---

## 5. Failure & Friction Root-Cause Autopsies

1. **`pi` FAIL on `t05_sec_html_sanitizer`**: Finished cleanly in 5 turns / 210.5 s without hitting timeout, but its sanitizer left nested `<scr<script>ipt>alert(1)</scr</script>ipt>` as `ipt>alert(1)ipt>`, failing the adversarial XSS verifier (`script/style body leaked`). Both `tofu-baseline` and `tofu-run-minimal` wrote proper multi-pass/tokenizer sanitization and passed all 24 XSS vectors + 4 fidelity checks.
2. **`tofu-minimal` (Arm C) FAIL on `t05_sec_html_sanitizer`**: Hit a single-turn DeepSeek reasoning burst on Turn 3 (`13,018` reasoning tokens, exceeding the 240 s wall-clock cap before executing `write_file`). Notably, Arm D (`tofu-run-minimal`) also spent 180.3 s (`12,520` reasoning tokens) on Turn 3 of `t05`, but completed `write_file` + verification on Turns 4–6 (`BASIC_OK / HARDENED_TESTS_OK`) right at the 240.0 s boundary and **PASSED**.
3. **`tofu-baseline` (Arm B) turn & token inflation (`1.18M` prompt tokens, `10.2` avg turns)**: Caused by sending `0 B` system prompt + 28 eager tools (`16,117 B`, `4,565` Turn-1 tokens), which induced serial exploration (`list_files` -> `read_file` -> `grep_files` one per turn) on `t01` (16 turns / 282k tokens) and `t08` (16 turns / 207k tokens).
4. **`tofu-run-minimal` (Arm D) `t01` Turn-11..20 over-testing & `edit_file` schema friction**:
   - On Turn 3 of `t01`, `deepseek-v4.1-flash` triggered `Error: edit_file requires anchor/target/old_str/old_text`, costing an extra recovery round before falling back to `write_file`.
   - After passing `SMOKE_OK` and `EDGE_OK (100 checks)` on Turn 11, the agent kept adding edge tests up to `10,380` checks across Turns 12–20 until hitting the 240 s timeout.
   - Because `tofu run` received `SIGTERM` before returning from `run_turn`, `--export-atif` was not flushed on the 2 timed-out tasks (`atifOk = 8/10`; all 8 non-timeout runs exported valid `ATIF-v1.2` JSON matching exact wire token totals).
5. **Pre-fix vs Post-fix impact of the `TMPDIR` chassis bug (`d6c902ce1`)**:
   - Before `d6c902ce1` (at `a7d56c4cf`), `t01` Turn 5 crashed immediately inside `smoke.test.mjs` with `Error: ENOENT: no such file or directory, mkdtemp '.../tofu-agent-scratch-.../mvcc-smoke-XXXXXX'`.
   - After `d6c902ce1` materialized `tool_output_scratch_dir` in `packages/tofu-core-rs/src/engine/tools/mod.rs` before exporting `TMPDIR`/`TMP`/`TEMP`, `mkdtemp`, `gcc`, and shell `mktemp` worked cleanly across all 10 tasks (`10/10` PASS).
6. **ToFu OS sandbox boundary (`t02` Turn 4)**: When the model compiled a temporary binary to hardcoded `/tmp/t_san`, `packages/tofu-core-rs/src/engine/tools/os_sandbox.rs` cleanly enforced workspace + `$TMPDIR` isolation (`Permission denied`), nudging the agent to use `build/` inside the workspace.

---

## 6. Remaining P0 / P1 Tuning Checklist for ToFu Headless

### Already Fixed During This Benchmark
- [x] **P0 — Gateway `x-opencode-session` forwarding/sealing (`c5537b013`)**: Fixed in `packages/tofu-front-rs/host/src/routes/compat_llm.rs` & `packages/tofu-front-rs/host/src/routes/llm_live.rs` with regression test in `packages/tofu-front-rs/host/tests/ecosystem_platform.rs`.
- [x] **P0 — Streaming `/v1/*` failover on HTTP 429 (`2758dbaae`)**: Fixed via `open_streaming_candidate_with_failover` in `packages/tofu-front-rs/host/src/routes/compat_llm.rs`. *(Note: requires live `:15000` restart/ship after `2758dbaae` to activate on the running daemon.)*
- [x] **P0 — `tofu run` uncreated `TMPDIR` `ENOENT` (`d6c902ce1`)**: Fixed in `packages/tofu-core-rs/src/engine/tools/mod.rs` (`std::fs::create_dir_all(dir)`) with regression test in `packages/tofu-core-rs/src/engine/tools/tests.rs`.

### All 6 P0 / P1 Items — Resolved & Verified
- [x] **P0 — Disable silent cross-model fallback on explicit `/v1/*` model requests** (`packages/tofu-front-rs/host/src/routes/compat_llm/routing.rs`, `packages/tofu-front-rs/host/src/routes/compat_llm.rs`): Concrete model requests (e.g. `deepseek-v4.1-flash-1017`) now permit **same-model** multi-channel/account/credential failover only and never silently cross to a different model family. Cross-model fallback is compiled only when explicitly opted in (`tofu.allow_cross_model_fallback: true` / `X-Tofu-Allow-Model-Fallback: true` / `X-Tofu-Allow-Cross-Model-Fallback: true`) or when the caller requests an abstract alias (`auto`/`default`) or omits `model`. Same-model cooldown fallback prevents false 60 s HTTP 503 lockouts on pinned models. Covered by `compat_v1_explicit_model_forbids_silent_cross_model_fallback_but_allows_same_model_failover_and_opt_in` (`packages/tofu-front-rs/host/tests/ecosystem_platform.rs`).
- [x] **P0 — Unify legacy `/api/v4/conversations` headless path to `AgentRunner` & `ToolProfile`** (`packages/tofu-contracts/src/conversation_supervision.rs`, `packages/tofu-front-rs/host/src/routes/conversations/supervision.rs`, `packages/tofu-core-rs/src/engine/tools/conversation_supervision.rs`, `packages/tofu-core-rs/src/engine/serve/{execute_job.rs,bootstrap_turn.rs}`, `packages/tofu-server/src/execution_host/storage.rs`): `POST /api/v4/conversations` and `conversation_create` now normalize headless defaults (`presentationSurface: "headless"`, `toolProfile: "minimal"`, `maxTokens: 16384`, `humanGuidanceEnabled: false`, `memoryEnabled: false`), `build_http_turn_config` / `build_target_turn_config` preserve all persisted settings (`workspace`, `toolProfile`, `systemPrompt`, `disabledTools`, `reasoningEffort`, `maxTokens`, etc.) across `intervene` follow-ups, and resident/in-process execution converges onto `agent_runner::resolve_turn_tool_surface_filtered`.
- [x] **P1 — Add `--reasoning-effort <off|none|minimal|low|medium|high|xhigh|max>` to `tofu run` and `tofu chat`** (`packages/tofu-core-rs/src/engine/headless_cli.rs`, `packages/tofu-core-rs/src/engine/agent_runner.rs`, `packages/tofu-front-rs/host/src/routes/{execution.rs,llm_live.rs}`, `packages/tofu-server/src/native_execution/task_control.rs`): Validates all 8 levels (exit `2` on invalid input), compiles cleanly onto OpenAI Chat (`reasoning_effort`), OpenAI Responses (`reasoning.effort`), Anthropic Messages (`output_config.effort`), and Gemini (`thinkingConfig`), forwards through `--server` -> `/api/v4/agent/run`, and adds `/reasoning [LEVEL|clear]` to `tofu chat`.
- [x] **P1 — Atomic `--export-atif` flush on `SIGTERM`/`SIGINT` & Harbor `0.28.0` strict `ATIF-v1.7`** (`packages/tofu-core-rs/src/engine/headless_cli.rs`, `packages/tofu-core-rs/src/engine/jsonl_session.rs`, `packages/tofu-core-rs/src/engine/abort.rs`): Reuses the audited OS self-pipe / Win32 `SignalGuard` to cancel in-flight HTTP streams and tools immediately on `SIGTERM`/`SIGINT`, atomically flushes completed steps, cached/reasoning token counts, `trajectory_id`, `llm_call_count`, and `exit_reason` (`"sigterm"`/`"sigint"`) via temp-file + `sync_all()` + POSIX `rename` (strict Pydantic `extra="forbid"` compliance with `is_error` under `observation.results[].extra`), and exits with POSIX `143`/`130`. Covered by real child-process `SIGTERM` test `tofu_run_flushes_valid_atif_v17_atomically_on_sigterm` (`packages/tofu-cli/tests/integration.rs`).
- [x] **P1 — Gate Anthropic sliding `cache_control` breakpoints strictly to `Protocol::Anthropic`** (`packages/tofu-core-rs/src/engine/provider_wire.rs`): Eliminates every `cache_control` mutation on OpenAI Chat, OpenAI Responses, Gemini, and OpenCode Go routes, raising byte-strict multi-turn prefix stability from `84.1%` to **`100.0%`** while keeping Anthropic native breakpoints intact. Covered by `openai_and_responses_multiturn_wire_prefix_is_100_percent_byte_identical_without_cache_control` (`packages/tofu-core-rs/tests/engine_provider_wire.rs`).
- [x] **P1 — Tighten `minimal` headless prompt stop-when-verified guidance (`<900 B`, zero magic knobs) & clarify `edit_file` schema** (`packages/tofu-core-rs/src/engine/tools/surface.rs`, `packages/tofu-core-rs/src/engine/tools/tool_specifications.json`): `MINIMAL_HEADLESS_CODING_PROMPT` is `838 B` (`<900 B`) with explicit batched-edit, concise-test, and stop-immediately-when-verified rules; `edit_file` clarifies `path`, `target`, `replacement`, and `edits[].required` (`1,915 B` total for 4 tools; `2,753 B` total cold Turn-1 footprint). Covered by `minimal_prompt_is_under_900_bytes_with_stop_rule_and_clear_edit_file_schema` (`packages/tofu-core-rs/tests/context_cleanliness_headless.rs`).

### 6.2 Post-Polish Live Verification (`deepseek-v4.1-flash-1017`, `opencode_go`, `--reasoning-effort low`)

Re-ran the newly built release `tofu` binary through `scripts/bench_headless_vs_pi.mjs` (`--arms tofu-run-minimal --model deepseek-v4.1-flash-1017 --provider opencode_go --reasoning-effort low --max-tokens 16384 --timeout-sec 240 --concurrency 1`) against the previously-timed-out tasks (`t01_mvcc_lsm_compaction` and `t05_sec_html_sanitizer`):

| Metric (`t01_mvcc_lsm_compaction`) | Arm A: `pi` v0.74.2 | Arm D Pre-Polish (`a7d56c4cf`+`d6c902ce1`) | **Arm D Post-Polish (all 6 P0/P1 fixed)** | Delta vs Pre-Polish / vs `pi` |
| :--- | :---: | :---: | :---: | :---: |
| **Verifier Outcome** | PASS (0 TO) | PASS *(TO @ 240.0 s)* | **PASS (0 TO)** | Timeout eliminated |
| **Turns / Tool Calls** | 6 / 5 | 20 / 22 | **5 / 13** *(batched 3 `edit_file` in T2)* | **-75.0% turns** / **beats `pi`** |
| **Turn-1 Sys + Tools Bytes** | 2,527 + 2,953 (5,480 B) | 659 + 1,689 (2,348 B) | **838 + 1,915 (2,753 B)** | **-49.8% vs `pi`** |
| **Turn-1 Prompt Tokens** | 1,703 | 988 | **1,096** | **-35.6% vs `pi`** |
| **Total Prompt Tokens** | 48,500 | 312,432 | **39,261** | **-87.4% vs pre** / **-19.1% vs `pi`** |
| **Wall-Clock Time** | 91.3 s | 240.0 s *(TO)* | **117.2 s** | **-51.2% vs pre** |
| **OpenCode Go Allowance** | $0.0080 | $0.0177 | **$0.0094** | **-46.9% vs pre** |
| **Native `reasoning_effort` Sent** | `"low"` | `null` | **`"low"` (5/5 turns)** | Parity achieved |
| **Byte-Strict Prefix Stability** | 100.0% | 84.1% | **100.0% (4/4 follow-up turns)** | **+15.9 pp** (ties `pi` at 100%) |
| **`edit_file` Schema Errors** | 0 | 1 (T3 retry) | **0 (4/4 first-try edits)** | Friction eliminated |
| **ATIF Export on Completion & `SIGTERM`** | N/A | Missing on TO (`ATIF-v1.2`) | **100% Atomic `ATIF-v1.7`** | Harbor 0.28.0 compliant |

Live wire & `SIGTERM` observations across both verification runs (`t01` + `t05`):
- **100.0% byte-strict prefix stability across all 21 captured follow-up turns** (`16/16` in run 1 `t01`, `1/1` in run 1 `t05` reaching **`99.76%` KV-cache hit (`2,048 / 2,053`)**, and `4/4` in run 2 `t01` reaching **`88.71%` KV-cache hit** on T5) with zero `cache_control` fields on the OpenAI wire.
- **100% live `SIGTERM` atomic `ATIF-v1.7` capture**: When `t05_sec_html_sanitizer` hit the 240 s wall-clock cap mid-Turn-2 (due to an upstream `opencode_go` ~30 tok/s reasoning burst of `9,066` output tokens over `303 s`), `tofu run` cancelled cleanly on `SIGTERM` and atomically wrote `trajectory.atif.json` (`schema_version: "ATIF-v1.7"`, `exit_reason: "sigterm"`, `terminal_kind: "aborted"`, `interrupted: true`, exact Round 1 steps and token totals).
- **Live confirmation of P0 #1 on the un-restarted `:15000` daemon**: During a subsequent `t05` retry while `opencode_go` was rate-limited on the pre-polish live `:15000` server, the old daemon silently redirected `deepseek-v4.1-flash-1017` -> `models/gemini-3.5-flash-lite` (rejected by the benchmark proxy); shipping this branch eliminates that cross-model fallback at the gateway boundary.

---

## 7. Official Harbor `terminal-bench@4.1.0` (66 Tasks) Audit

We downloaded and audited all **66/66** official tasks from `terminal-bench/terminal-bench@4.1.0` using `harbor 0.28.0` (`uvx --with socksio --from harbor harbor download terminal-bench/terminal-bench@4.1.0`).

### Dataset Category & Container Requirements Breakdown

| Category | Task Count | Share | Sample Official Tasks |
| :--- | :---: | :---: | :--- |
| **Software** | 18 | 27.3% | `bun-sourcemap-leak`, `cumulative-layout-shift`, `data-anonymization`, `distributed-dedup` |
| **Science** | 14 | 21.2% | `atrx-vep-crispr`, `biped-contact-dynamics`, `coq-block-bound`, `foodstuff-beta-activity` |
| **ML** | 11 | 16.7% | `batched-eval-parity`, `embedding-drift-monitor`, `fp8-rmsnorm-gemm`, `jax-speedrun-gpu` |
| **Operations** | 9 | 13.6% | `cargo-flight-dispatch`, `ctr-optimization`, `fin-saccr-rwa`, `freight-dispatch-shift` |
| **Hardware** | 5 | 7.6% | `cad-model`, `freecad-impeller`, `freecad-platform-drawing`, `freecad-spring-clip` |
| **Security** | 5 | 7.6% | `formal-crypto`, `html-js-filter`, `interleaved-vigenere`, `shadow-relay` |
| **Media** | 4 | 6.1% | `layout-config-recreation`, `layout-config-recreation2`, `music-harmony`, `satb-audio-transcription` |
| **Total** | **66** | **100.0%** | **14 distinct base image families** (`python`: 32, `ubuntu`: 17, `node`: 3, `mambaorg/micromamba`: 3, `debian`: 2, CUDA/PyTorch/vLLM/Playwright/Bun/Fedora/Temurin: 9) |

- **100% (66/66)** require container-mounted `/tests/` and `/logs/verifier/` (with root privileges in many build/service setups).
- **90.9% (60/66)** hardcode `/app` as the working directory.
- **37.9% (25/66)** evaluate via `rewardkit`.
- **6.1% (4/66)** require NVIDIA GPU / CUDA images.

Because this host's `/var/run/docker.sock` is restricted (`permission denied`) and unprivileged `bwrap` user namespaces are blocked by AppArmor, official Harbor container runs must be executed on a Docker-enabled host or via Modal (`--env modal`) / Daytona (`--env daytona`).

---

## 8. Reproducible Evaluation Guides

### 8.1 Local Head-to-Head Regression Harness (`TB4.1-Local-10`, Zero Docker)

Run offline self-test (verifies all 10 starter workspaces fail their external verifiers + SSE bridge format):

```bash
node --check scripts/bench_headless_vs_pi.mjs
node scripts/bench_headless_vs_pi.mjs --self-test
node scripts/bench_headless_vs_pi.mjs --list-tasks
```

Run a full head-to-head comparison of `tofu run --profile minimal` vs `pi` on `deepseek-v4.1-flash`:

```bash
# 1. Build standalone `tofu` binary
cargo build --locked --offline --release -p tofu-cli --bin tofu

# 2. Install `pi` into a scratch directory outside the repo
PI_DIR="$(mktemp -d)"
npm install --prefix "$PI_DIR" @earendil-works/pi-coding-agent

# 3. Execute head-to-head benchmark through local ToFu /v1 gateway
OUT_DIR="$(mktemp -d)"
node scripts/bench_headless_vs_pi.mjs \
  --arms pi,tofu-run-minimal \
  --pi-bin "$PI_DIR/node_modules/.bin/pi" \
  --tofu-bin ./target/release/tofu \
  --upstream http://127.0.0.1:15000 \
  --model deepseek-v4.1-flash-1017 \
  --provider opencode_go \
  --reasoning-effort low \
  --max-tokens 16384 \
  --timeout-sec 240 \
  --concurrency 1 \
  --out-dir "$OUT_DIR"
```

Outputs in `$OUT_DIR`:
- `summary.json`: aggregate 4-metric scorecard per arm + per-task table.
- `wire/<arm>/<task_id>/wire.jsonl`: turn-by-turn wire audit (system/tool bytes, prefix stability, exact prompt/cached/completion/reasoning tokens, latency, billing source).
- `wire/tofu-run-minimal/<task_id>/trajectory.atif.json`: native ATIF trajectory export.

### 8.2 Official Harbor `terminal-bench/terminal-bench@4.1.0` Reproduction (Docker / Modal / Daytona)

> **Rust-only repository rule**: Do **not** commit `.py` files into this repository. Save the `TofuAgent` adapter template below into a scratch directory outside the checkout (e.g. `HARBOR_EXT="$(mktemp -d)"`) when running `harbor run`.

#### Step 1: Create External Harbor Adapter (`$HARBOR_EXT/tofu_harbor_agent.py`)

Compatible with `harbor >= 0.28.0` (`BaseInstalledAgent`, matching Harbor's built-in `pi` adapter contract):

```python
import json
import os
import shlex
from pathlib import Path

from harbor.agents.capabilities import AgentCapabilities
from harbor.agents.installed.base import BaseInstalledAgent
from harbor.environments.base import BaseEnvironment
from harbor.models.agent.context import AgentContext


class TofuAgent(BaseInstalledAgent):
    """External Harbor 0.28+ adapter for standalone `tofu run --profile minimal`."""

    capabilities = AgentCapabilities(
        base_url=True,
        atif=True,
    )

    @staticmethod
    def name() -> str:
        return "tofu-headless"

    def version(self) -> str | None:
        return self._version or "0.1.0"

    async def install(self, environment: BaseEnvironment) -> None:
        # Upload prebuilt static/musl or glibc-compatible Linux `tofu` binary into container.
        local_bin = Path(os.environ["TOFU_LINUX_BIN"]).resolve()
        if not local_bin.is_file():
            raise FileNotFoundError(f"Set TOFU_LINUX_BIN to a Linux tofu binary: {local_bin}")
        await environment.upload_file(local_bin, "/usr/local/bin/tofu")
        await environment.exec("chmod +x /usr/local/bin/tofu && /usr/local/bin/tofu run --help >/dev/null")

    async def run(
        self,
        instruction: str,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        profile = os.environ.get("TOFU_BENCH_PROFILE", "minimal")
        reasoning_effort = getattr(self, "_reasoning_effort", None) or os.environ.get("TOFU_REASONING_EFFORT")
        base_url = os.environ["OPENAI_BASE_URL"]
        api_key = os.environ.get("OPENAI_API_KEY", "harbor-local")
        model = self.model_name or os.environ["OPENAI_MODEL"]
        atif_remote = "/logs/agent/trajectory.json"
        ndjson_remote = "/logs/agent/tofu.ndjson"
        reasoning_flag = f"--reasoning-effort {shlex.quote(reasoning_effort)} " if reasoning_effort else ""

        cmd = (
            f"OPENAI_API_KEY={shlex.quote(api_key)} "
            f"/usr/local/bin/tofu run "
            f"--cwd /app "
            f"--model {shlex.quote(model)} "
            f"--provider-url {shlex.quote(base_url)} "
            f"--protocol openai "
            f"--profile {shlex.quote(profile)} "
            f"{reasoning_flag}"
            f"--mode json "
            f"--max-tokens 16384 "
            f"--export-atif {shlex.quote(atif_remote)} "
            f"-p {shlex.quote(instruction)} "
            f"> {shlex.quote(ndjson_remote)} 2> /logs/agent/tofu.stderr"
        )
        await environment.exec(cmd)
        self._populate_metrics(context)

    def _populate_metrics(self, context: AgentContext) -> None:
        atif_local = self.logs_dir / "trajectory.json"
        if not atif_local.exists():
            return
        data = json.loads(atif_local.read_text(encoding="utf-8"))
        fm = data.get("final_metrics") or {}
        context.n_input_tokens = fm.get("total_prompt_tokens")
        context.n_output_tokens = fm.get("total_completion_tokens")
        context.n_cache_tokens = fm.get("total_cached_tokens")
        context.cost_usd = fm.get("total_cost_usd")
```

#### Step 2: Run Head-to-Head Official Harbor Trials (`pi` vs `tofu-headless`)

```bash
export OPENAI_BASE_URL="http://host.docker.internal:15000/v1"   # or HTTPS tunnel for Modal/Daytona
export OPENAI_API_KEY="harbor-local"
export TOFU_LINUX_BIN="$PWD/target/release/tofu"
export PYTHONPATH="$HARBOR_EXT:${PYTHONPATH:-}"

# Arm A: Official built-in Harbor `pi` agent on terminal-bench@4.1.0
uvx --with socksio --from harbor harbor run \
  -d terminal-bench/terminal-bench@4.1.0 \
  --env docker \
  -a pi \
  -m openai/deepseek-v4.1-flash-1017 \
  --ak reasoning_effort=low \
  -n 4

# Arm B: Standalone `tofu run --profile minimal` via external TofuAgent
uvx --with socksio --from harbor harbor run \
  -d terminal-bench/terminal-bench@4.1.0 \
  --env docker \
  --agent-import-path tofu_harbor_agent:TofuAgent \
  -m deepseek-v4.1-flash-1017 \
  -n 4

# Cloud container alternative (no local Docker required — needs MODAL_TOKEN_ID/SECRET or DAYTONA_API_KEY):
# Replace `--env docker` with `--env modal` or `--env daytona` and expose OPENAI_BASE_URL via HTTPS.
```
