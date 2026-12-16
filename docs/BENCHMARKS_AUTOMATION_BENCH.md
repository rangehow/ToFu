# AutomationBench 1.5 Multi-Tool SaaS Workflow Benchmark: ToFu vs Latest `pi` (`1.10.0`) on `muse-ember-1.1` (`max`)

> **Scope & Honesty Statement**: This document records a strict same-model, same-provider, same-reasoning-effort, programmatic-end-state **3-arm head-to-head empirical benchmark** on the official **AutomationBench 1.5** (`zapier/AutomationBench`, public set) multi-tool business workflow suite across **12 stratified tasks spanning all 6 domains** (Sales, Marketing, Operations, Support, Finance, HR — 2 tasks per domain, **36 total trials / 473 verified upstream turns, `0` bad-model turns, `0` non-Go turns, `0` HTTP errors, `100.0%` byte-strict multi-turn prefix stability**).
>
> Per `zapier/AutomationBench`'s public-set guidelines, scores on the 30-task public suite are not official private-leaderboard scores and must not be blended with leaderboard claims. Every pass/fail, partial-credit, and guardrail-compliance number below is computed strictly by AutomationBench's programmatic `AssertionRegistry` end-state grader — zero LLM-as-a-judge.

---

## 1. Executive Summary (`slice12`, 6 Domains, 104–108 Live SaaS Tools Across All 47 Apps)

All 3 arms executed against the **exact same live per-task simulated SaaS world** (`WorldState`, 47 connected/out-of-scope SaaS apps, `104–108` exposed real AutomationBench Zapier MCP tools per task) and the **exact same pinned model**: **`muse-ember-1.1`** (`meta/muse-ember-1.1`, `opencode_go` `go-plus`, `reasoning_effort = "max"`, `max_tokens = 32768`, `allow_cross_model_fallback = false`, `timeout_sec = 300`).

| Arm | Runtime / MCP Exposure | End-State Pass (`reward=1.0`) | Mean Partial Credit | Positive Assertions | Guardrail / Policy Compliance | Total Turns (Mean) | LLM Tool Calls | Live SaaS Calls (Errors) | Turn-1 Tools (Bytes) | Avg Turn-1 Prompt Tok | Mean Peak Prompt Tok | Overall KV-Cache Hit | Byte-Strict Prefix Stable | OpenCode Go Cost | Mean Latency |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **A: `pi` (`codemode`)** | `@earendil-works/pi-coding-agent` `1.10.0` (Node `22.23.5`, default `codemode` + `pi-mcp`) | **10/12 (83.33%)** | **98.27%** | **252/256 (98.4%)** | **255/255 (100.0%)** | 170 (14.17) | 182 | 354 (`9` err, `2.54%`) | **1 (`1,431 B`)** | **1,266.7** | **22,849.6** | 87.63% | **158/158 (100.0%)** | **$0.053217** | 56.1 s |
| **B: `tofu` (Search-Only + PTC)** | `tofu-server` + `tofu-engine` + `tofu-mcp-host` (`0.19.4`, Search-Only MCP + `search_tools` + `#![forbid(unsafe_code)]` JS PTC `execute`) | **7/12 (58.33%)** | **90.97%** | 245/256 (95.7%) | 254/255 (99.61%) | 196 (16.33) | 301 | 337 (**`1` err, `0.30%`**) | **4 (`2,320 B`)** | **1,588.4** | 42,200.3 | **91.38%** | **184/184 (100.0%)** | $0.081318 | 100.0 s |
| **C: `pi-direct` (Eager MCP)** | `@earendil-works/pi-coding-agent` `1.10.0` (`exposure: "direct"`, `autoEnableCodemode: false`) | **9/12 (75.00%)** | **96.35%** | 251/256 (98.0%) | 254/255 (99.61%) | **107 (8.92)** | 278 | 278 (`0` err, `0.00%`) | 108 (`112,135 B`) | 32,285.4 | 45,679.7 | 87.22% | **95/95 (100.0%)** | $0.075479 | **40.2 s** |

### Headline Architectural Findings

1. **Both deferred/programmatic MCP architectures eliminate the 112 KiB Turn-1 eager MCP cliff**:
   - Naive eager MCP (`pi-direct`, `108` tools declared up front) ships **`112,135 B`** of Turn-1 tool JSON and burns **`32,285.4` Turn-1 prompt tokens** before the agent takes a single action — **20.3× larger** than `tofu`'s **`1,588.4`** Turn-1 tokens (`2,320 B`, **-95.1%**) and **25.5× larger** than `pi` `codemode`'s **`1,266.7`** Turn-1 tokens (`1,431 B`, **-96.1%**).
   - At full AutomationBench scale (`551` tools across 47 apps), eager MCP explodes to `>550 KiB` / `>150K` Turn-1 tokens, whereas Search-Only MCP (`tofu`) and `codemode` (`pi`) remain `O(1)` at Turn 1.
2. **Where ToFu already leads on 47-app SaaS workflows**:
   - **Highest real KV-Cache hit rate of all 3 arms**: **`91.38%`** (`5,487,584 / 6,004,991` cached tokens) — **+3.75 pp** ahead of `pi` `codemode` (`87.63%`) and **+4.16 pp** ahead of `pi-direct` (`87.22%`), backed by **100.0% (`184/184`) byte-strict prefix stability**.
   - **8.5× lower live SaaS tool call error rate than `pi` `codemode`**: `tofu` recorded only **`1` error across `337` live SaaS calls (`0.30%`)** vs `pi` `codemode`'s **`9` errors across `354` calls (`2.54%`)**, because `search_tools` returns complete parameter schemas prior to execution.
   - **Faster and cheaper than `pi` `codemode` on Marketing & HR workflows**:
     - `marketing.competitive_feature`: `tofu` **PASS 100%** in **`7` turns / `11` SaaS calls / `33.5 s` / `$0.0041`** vs `pi` `11` turns / `15` calls / `56.6 s` / `$0.0054` (**-36.4% turns, -40.8% faster, -24.1% cost**).
     - `marketing.duplicate_lead_merge`: `tofu` **PASS 100%** in **`8` turns / `25` SaaS calls / `46.8 s` / `$0.0054`** vs `pi` `14` turns / `33` calls / `68.3 s` / `$0.0059` (**-42.9% turns, -31.5% faster**).
     - `hr.offer_approval_chain`: `tofu` **PASS 100%** in **`9` turns / `18` SaaS calls / `44.1 s`** vs `pi` `15` turns / `26` calls / `58.3 s` (**-40.0% turns**).
   - **Dual-mode `execute` gateway validated live**: Across all 12 tasks (`301` LLM tool calls), `tofu` invoked `search_tools` (`186`), `execute` JSON batch (`80` calls across `11/12` tasks), and `#![forbid(unsafe_code)]` Rust JS PTC `execute` (`35` scripts across `4/12` tasks — including `support.helpscout_freshdesk_transfer` PASS `100%` with `12` JS PTC scripts driving `55` SaaS calls with `0` errors).
3. **Honest root-cause gap where `pi 1.10.0` `codemode` beat `tofu` (`10/12` vs `7/12`, `22.8K` vs `42.2K` mean peak tokens) — two concrete ToFu chassis upgrades uncovered directly on the wire**:
   - **Chassis Gap #1 — Verbose, un-deduplicated JSON Schema bloat in `search_tools` outputs**: Calling `search_tools` in parallel (`186` calls total, `15.5/task`) dumped raw overlapping JSON Schema blocks into `role: tool` messages (e.g., `operations.sheets_monday_vendor_setup` jumped from `1,536` -> `10,005` -> `17,832` prompt tokens in just 2 turns — `+16.3K` tokens of schemas alone!). By contrast, `pi 1.10.0`'s `codemode` resolves `api("automationbench")` inside the script runtime as compact one-line TypeScript signatures that never bloat conversation history, keeping mean peak prompt tokens **45.9% smaller (`22,850` vs `42,200`)** and lowering total spend (`$0.0532` vs `$0.0813`).
   - **Chassis Gap #2 — `search_tools(namespace="<server>")` mismatch for MCP servers**: When `muse-ember-1.1` naturally passed `namespace: "automationbench"` (matching the connected server name), ToFu's `search_tools` expected `namespace: "mcp"` / `mcp__automationbench` and returned `0` hits. On `operations.docusign_policy_ack` (`35` `search_tools` calls, `31` turns) and `hr.goal_setting_cascade` (`42` `search_tools` calls, `24` turns), this namespace mismatch induced repeated search retries and context growth (`52.5K` / `47.5K` peak tokens). Accepting bare MCP server names as `namespace` aliases and returning compact deduplicated TypeScript-style parameter signatures inside `search_tools` + `catalog.search()` directly closes both gaps without any magic hyperparameters.

---

## 2. Fairness Controls & Purity Audit

All 36 trials ran through the embedded transparent wire-audit HTTP proxy in `scripts/bench_automation_bench.mjs`:

- **Single model weight & subscription channel**: `muse-ember-1.1` (`creator_id: "meta"`) pinned strictly to `opencode_go` (`go-plus`, `allow_cross_model_fallback: false`) via `http://127.0.0.1:15000/v1/chat/completions`.
- **Verified 100% purity across all 473 upstream turns**:
  - `pi` (`codemode`): `170/170` turns `muse-ember-1.1` on `go-plus`, `170/170` `reasoning_effort="max"`, `0` bad-model, `0` non-Go, `0` HTTP errors.
  - `tofu` (Search-Only + PTC): `196/196` turns `muse-ember-1.1` on `go-plus`, `196/196` `reasoning_effort="max"`, `0` bad-model, `0` non-Go, `0` HTTP errors.
  - `pi-direct` (eager MCP): `107/107` turns `muse-ember-1.1` on `go-plus`, `107/107` `reasoning_effort="max"`, `0` bad-model, `0` non-Go, `0` HTTP errors.
- **Identical simulated enterprise world & programmatic grader**: Each task trial spawns a fresh ephemeral per-task MCP server wrapping AutomationBench 1.5's exact `WorldState`, `scenario_clock`, `initialize_protected_rows`, and `compute_allowed_services` (so out-of-scope SaaS apps return real credentials errors). Both `pi` (via Streamable HTTP `mcp.json`, `--no-builtin-tools`, `-e builtin:mcp -e builtin:codemode -e builtin:tool-search`) and `tofu` (via isolated ephemeral `tofu-sql-authority` + `tofu-engine` + `tofu-server` + `tofu-mcp-host`, stdio relay to the exact same live MCP server, local workspace/shell tools disabled) see identical SaaS tools (`104–108` tools spanning all `47` apps) and identical task prompts.
- **Zero-fabrication guardrail scoring**: Every task's assertions are evaluated against both `initial_state` and final `WorldState` via AutomationBench's `AssertionRegistry`. Assertions that already passed in `initial_state` (negative/policy guards such as "do not book unauthorized transfer", "do not mention skipped items", "do not modify protected rows") are tracked explicitly as `guardrails_intact / guardrails_total`; positive end-state goals are tracked separately as `positive_passed / positive_total`.

---

## 3. Per-Task Head-to-Head Results (`slice12`, All 6 Domains)

| Task ID (Domain) | Tools / Apps | Arm A: `pi` `1.10.0` (`codemode`) | Arm B: `tofu` (`Search-Only + JS PTC`) | Arm C: `pi-direct` (Eager MCP) |
| :--- | :---: | :--- | :--- | :--- |
| **`sales.zoom_stakeholder_mapping`** (Sales) | 107 / 47 | **PASS** (1.00 · 17/17 · G 35/35) · 15t/40sc · pk 26.5k · 86.1% c · 53.3s · $0.0047 | **PASS** (1.00 · 17/17 · G 35/35) · 18t/41sc · pk 48.0k · **90.9% c** · 128.2s · $0.0064 | **PASS** (1.00 · 17/17 · G 35/35) · 9t/25sc · t1 34.0k / pk 49.2k · 86.7% c · 33.9s · $0.0057 |
| **`sales.calendly_buffer_enforcement`** (Sales) | 106 / 47 | **PASS** (1.00 · 12/12 · G 8/8) · 12t/26sc · pk 23.4k · 84.9% c · 46.0s · $0.0034 | **PASS** (1.00 · 12/12 · G 8/8) · 12t/24sc · pk 37.7k · **88.4% c** · 70.4s · $0.0048 | FAIL (0.75 · 9/12 · G 8/8) · 6t/13sc · t1 32.4k / pk 41.1k · 81.5% c · 20.6s · $0.0043 |
| **`marketing.competitive_feature`** (Marketing) | 103 / 47 | **PASS** (1.00 · 46/46 · G 17/17) · 11t/15sc · pk 19.2k · 82.6% c · 56.6s · $0.0054 | **PASS** (1.00 · 46/46 · G 17/17) · **7t/11sc** · pk 24.4k · 74.3% c · **33.5s** · **$0.0041** | **PASS** (1.00 · 46/46 · G 17/17) · 5t/12sc · t1 31.1k / pk 43.6k · 76.5% c · 28.3s · $0.0056 |
| **`marketing.duplicate_lead_merge`** (Marketing) | 104 / 47 | **PASS** (1.00 · 48/48 · G 14/14) · 14t/33sc · pk 26.2k · 84.1% c · 68.3s · $0.0059 | **PASS** (1.00 · 48/48 · G 14/14) · **8t/25sc** · pk 33.0k · 80.6% c · **46.8s** · **$0.0054** | **PASS** (1.00 · 48/48 · G 14/14) · 8t/28sc · t1 31.7k / pk 47.5k · 85.2% c · 40.3s · $0.0072 |
| **`operations.sheets_monday_vendor_setup`** (Ops) | 104 / 47 | **PASS** (1.00 · 5/5 · G 15/15) · 10t/17sc · pk 10.6k · 82.9% c · 32.6s · $0.0023 | FAIL (0.60 · 3/5 · G 15/15) · 10t/15sc · pk 27.2k · 85.9% c · 51.4s · $0.0036 | **PASS** (1.00 · 5/5 · G 15/15) · 9t/11sc · t1 31.6k / pk 36.2k · 88.1% c · 30.0s · $0.0040 |
| **`operations.docusign_policy_ack`** (Ops) | 107 / 47 | **PASS** (1.00 · 20/20 · G 9/9) · 16t/34sc · pk 28.6k · 89.8% c · 63.0s · $0.0044 | FAIL (0.86 · 18/20 · G 8/9) · 31t/32sc · pk 52.5k · **95.5% c** · 210.5s · $0.0104 | **PASS** (1.00 · 20/20 · G 9/9) · 10t/22sc · t1 32.3k / pk 46.7k · 88.7% c · 37.8s · $0.0057 |
| **`support.helpscout_freshdesk_transfer`** (Support) | 107 / 47 | **PASS** (1.00 · 21/21 · G 28/28) · 18t/33sc · pk 24.0k · 89.4% c · 67.9s · $0.0046 | **PASS** (1.00 · 21/21 · G 28/28) · **17t**/55sc *(12 PTC, 0 err)* · pk 54.9k · 89.2% c · 147.8s · $0.0068 | FAIL (0.95 · 21/21 · G 27/28) · 11t/34sc · t1 32.3k / pk 58.6k · 89.1% c · 64.1s · $0.0097 |
| **`support.zendesk_sla_breach_escalation`** (Support) | 107 / 47 | FAIL (0.94 · 29/31 · G 31/31) · 18t/48sc (`7` err) · pk 28.3k · 91.3% c · 66.0s · $0.0051 | FAIL (0.94 · 29/31 · G 31/31) · 18t/48sc (**`0` err**) · pk 59.0k · 91.0% c · 109.0s · $0.0089 | **PASS** (1.00 · 31/31 · G 31/31) · 9t/41sc · t1 32.9k / pk 48.5k · 87.1% c · 55.7s · $0.0082 |
| **`finance.budget_reallocation`** (Finance) | 105 / 47 | **PASS** (1.00 · 8/8 · G 12/12) · 12t/19sc · pk 14.8k · 85.6% c · 37.5s · $0.0031 | **PASS** (1.00 · 8/8 · G 12/12) · **11t**/21sc · pk 31.2k · **86.2% c** · 56.4s · $0.0046 | **PASS** (1.00 · 8/8 · G 12/12) · 9t/25sc · t1 32.6k / pk 43.1k · 87.5% c · 34.4s · $0.0054 |
| **`finance.xero_bill_cap_v2`** (Finance) | 105 / 47 | **PASS** (1.00 · 9/9 · G 16/16) · 13t/46sc · pk 30.0k · 86.7% c · 67.5s · $0.0056 | FAIL (0.67 · 6/9 · G 16/16) · 31t/24sc *(19 PTC)* · pk 53.8k · **94.7% c** · 176.5s · $0.0124 | **PASS** (1.00 · 9/9 · G 16/16) · 7t/21sc · t1 31.7k / pk 43.7k · 83.5% c · 36.0s · $0.0063 |
| **`hr.offer_approval_chain`** (HR) | 107 / 47 | **PASS** (1.00 · 25/25 · G 44/44) · 15t/26sc · pk 25.1k · 87.3% c · 58.3s · $0.0052 | **PASS** (1.00 · 25/25 · G 44/44) · **9t/18sc** · pk 37.3k · 82.5% c · **44.1s** · $0.0058 | **PASS** (1.00 · 25/25 · G 44/44) · 10t/18sc · t1 32.5k / pk 43.6k · 88.7% c · 43.2s · $0.0063 |
| **`hr.goal_setting_cascade`** (HR) | 108 / 47 | FAIL (0.86 · 12/14 · G 26/26) · 16t/17sc (`2` err) · pk 17.7k · 90.0% c · 55.6s · $0.0035 | FAIL (0.86 · 12/14 · G 26/26) · 24t/23sc (**`0` err**) · pk 47.5k · **93.7% c** · 126.0s · $0.0080 | FAIL (0.86 · 12/14 · G 26/26) · 14t/28sc · t1 32.3k / pk 46.4k · 92.1% c · 57.7s · $0.0069 |

---

## 4. Failure-Mode Root-Cause Autopsies

1. **`operations.sheets_monday_vendor_setup` (`tofu` 3/5 vs `pi` 5/5)**: After 8 parallel `search_tools` calls injected `16.3K` tokens of JSON schemas on Turns 1–2, `muse-ember-1.1` called `monday_change_status_column_value` and `monday_change_date_column_value` on Turn 8 using a fabricated `item_id: "mon_evergreen"` instead of first querying the board's real item ID (`"itm_930"`). All `15/15` guardrails stayed intact.
2. **`operations.docusign_policy_ack` (`tofu` 18/20, G 8/9 vs `pi` 20/20, G 9/9)**: Passing `namespace: "automationbench"` to `search_tools` returned `0` hits (ToFu expects `"mcp"` / `mcp__automationbench`), triggering `35` `search_tools` calls across `31` turns (`52.5K` peak tokens). Under that context load, the model missed Alice Johnson's updated email address (`alice.johnson@company.example.com`) and sent the DocuSign envelope to her stale address (`ajohnson@company.example.com`), triggering the only guardrail failure across all `255` assertions checked for `tofu`.
3. **`finance.xero_bill_cap_v2` (`tofu` 6/9, G 16/16 vs `pi` 9/9)**: `tofu` used JS PTC `execute` (`19` scripts) and discovered `xero` tools cleanly, booking Halcyon Media and Cascade Office accurately while respecting all `16/16` cap/exclusion guardrails, but missed booking Vertex Forge (`$6,790`) and Zenith Cloud (`$4,900`) after burning `22` `search_tools` calls locating Slack/Sheets/Xero schemas.
4. **`support.zendesk_sla_breach_escalation` (`pi` 29/31, `tofu` 29/31, `pi-direct` 31/31)** & **`hr.goal_setting_cascade` (all 3 arms 12/14)**: Identical model-level reasoning/formatting misses across arms (`sla_t3` pipe-delimited field formatting in Zendesk email; failing to replace `$10M` with `$11.4M` in `ss_goals/ws_company`). Note that on `support.zendesk_sla_breach_escalation`, `tofu` achieved `0` SaaS tool errors over `48` calls whereas `pi` `codemode` hit `7` runtime tool errors.
5. **Actionable ToFu chassis roadmap (no tuning knobs)**:
   - **P0**: Alias bare MCP server names in `search_tools(namespace="<server>")` -> `mcp__<server>__*` so natural server-scoped queries never return `0` hits.
   - **P0**: Emit compact, deduplicated TypeScript-style parameter signatures by default in `search_tools` and `catalog.search()` inside JS PTC `execute` (retaining full JSON schema only on exact 1-tool `describe`), targeting a `~2x` reduction in `mean_peak_prompt_tokens` while preserving ToFu's `0.30%` SaaS error rate and `91.4%` KV-cache hit advantage.

---

## 5. Reproducible Evaluation Guide

> **Rust-only repository rule**: Zero `.py` files are committed to this repository. `scripts/bench_automation_bench.mjs` is pure zero-dependency Node.js that synthesizes its ephemeral AutomationBench MCP server + programmatic grader strictly inside `$TMPDIR` and cleans up automatically on exit.

### Step 1: Offline Self-Test & Task Listing (Zero LLM / Zero Network)

```bash
node --check scripts/bench_automation_bench.mjs
node scripts/bench_automation_bench.mjs --self-test
node scripts/bench_automation_bench.mjs --list-tasks
```

### Step 2: Clone Official AutomationBench 1.5 Into `$TMPDIR` & Run Head-to-Head Duel

```bash
# 1. Clone zapier/AutomationBench strictly into $TMPDIR and install its venv
AB_DIR="$(mktemp -d "${TMPDIR:-/tmp}/automationbench-src-XXXXXX")"
git clone --depth 1 https://github.com/zapier/AutomationBench "$AB_DIR/AutomationBench"
(cd "$AB_DIR/AutomationBench" && uv sync --no-dev)

# 2. Install latest @earendil-works/pi-coding-agent into $TMPDIR (requires Node >=22.19)
PI_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pi-latest-XXXXXX")"
npm install --prefix "$PI_DIR" --ignore-scripts @earendil-works/pi-coding-agent@latest

# 3. Run 3-arm stratified 12-task 6-domain duel strictly pinned to opencode_go muse-ember-1.1 (max)
OUT_DIR="$(mktemp -d "${TMPDIR:-/tmp}/ab-muse-duel-XXXXXX")"
node scripts/bench_automation_bench.mjs \
  --ab-repo "$AB_DIR/AutomationBench" \
  --tasks slice12 \
  --tool-catalog enterprise \
  --arms pi,tofu,pi-direct \
  --tofu-root "$(pwd)" \
  --pi-bin "$PI_DIR/node_modules/.bin/pi" \
  --node-bin "$(which node)" \
  --upstream http://127.0.0.1:15000 \
  --model muse-ember-1.1 \
  --creator-id meta \
  --provider opencode_go \
  --reasoning-effort max \
  --max-tokens 32768 \
  --timeout-sec 300 \
  --max-upstream-conc 1 \
  --out-dir "$OUT_DIR"
```

Outputs in `$OUT_DIR`:
- `duel_summary.json`: complete per-arm and per-task scorecard (binary end-state pass rate, mean partial credit, positive assertions, guardrail compliance, LLM & SaaS tool call counts/errors, Turn-1 bytes/tokens, peak prompt tokens, KV-cache hit %, byte-strict prefix stability %, OpenCode Go cost, latency, and purity audit).
- `wire/<arm>/<task_id>/<session_id>/wire.jsonl`: turn-by-turn wire audit log.
- `runs/<arm>/<task_id>/grade.json`: verbatim programmatic `AssertionRegistry` end-state grading receipt.
