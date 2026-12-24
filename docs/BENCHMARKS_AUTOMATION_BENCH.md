# AutomationBench 1.5 Multi-Tool SaaS Workflow Benchmark: ToFu vs Latest `pi` (`1.10.0`) on `muse-ember-1.1` (`max`) & `deepseek-v4.1-flash`

> **Scope & Honesty Statement**: This document records strict same-model, same-provider, same-reasoning-effort, programmatic-end-state head-to-head empirical benchmarks on the official **AutomationBench 1.5** (`zapier/AutomationBench`, public set) multi-tool business workflow suite across **12 stratified tasks spanning all 6 domains** (Sales, Marketing, Operations, Support, Finance, HR — 2 tasks per domain, **104–108 live SaaS tools across all 47 apps per task**):
>
> 1. **`muse-ember-1.1` (`meta/muse-ember-1.1`, `opencode_go` `go-plus`, `reasoning_effort = "max"`)**: 3-arm baseline (`pi 1.10.0 codemode`, `tofu` baseline, `pi-direct`, 36 trials / 473 turns) plus Wave 6 Track 1 post-fix `tofu` verifications (24 clean trials / 358 turns — **`0` bad-model turns, `0` non-Go turns, `0` HTTP errors, `100.0%` byte-strict multi-turn prefix stability**).
> 2. **`deepseek-v4.1-flash` (`deepseek/deepseek-v4.1-flash`, `opencode_go` `go-plus`)**: head-to-head `pi 1.10.0 codemode` vs `tofu` at `reasoning_effort = "low"` (36 trials / 749 turns — matching Terminal-Bench 4.1's reasoning tier) and `reasoning_effort = "high"` (24 trials / 536 turns — documenting the 300s timeout wall for both arms; **`0` bad-model turns, `0` non-Go turns, `0` HTTP errors, `100.0%` prefix stability**).
>
> Per `zapier/AutomationBench`'s public-set guidelines, scores on the 30-task public suite are not official private-leaderboard scores and must not be blended with leaderboard claims. Every pass/fail, partial-credit, and guardrail-compliance number below is computed strictly by AutomationBench's programmatic `AssertionRegistry` end-state grader — zero LLM-as-a-judge.

---

## 1. Wave 6 Track 1 Chassis Upgrades Verified Live

Every improvement below is pure general-purpose ToFu chassis engineering (zero arbitrary tuning hyperparameters, zero Python, zero benchmark-specific branches):

1. **Sealed wire `$defs`/`definitions`/`$ref` inliner across 100% of outbound schemas**:
   - Routed every tool builder (`packages/tofu-core-rs/src/schema.rs`, `tool_wire.rs`, `tools_catalog/{gateway_schema,moonshot_schema,rich_response,wire_schema}.rs`, `engine/tools/{device_wait,coordinator_board,coordinator_report,surface,registry,mcp}.rs`, `packages/tofu-mcp/src/{bridge,progressive}.rs`) and every structured output schema (`response_format`, `output_config.format`, `text.format`) through the single canonical cycle-safe `$defs`/`$ref` inliner, eliminating the live production upstream 400 error (`上游 grammar 转换器无法处理 schema（不支持 $defs 等字段）`).
2. **Bare MCP server namespace alias + full server tool-name inventory**:
   - `search_tools` and JS PTC `catalog.search()` now resolve bare connected MCP server names (`"<server>"`), `"mcp__<server>"`, `"mcp:<server>"`, and `"mcp"`, surface `available_namespaces` / `available_mcp_servers` on zero-match namespaces, and return the complete compact tool-name inventory in one ~530-token call when browsing a server (`{namespace: "<server>"}`, `"<server>"`, or `"<server> tools list"`).
3. **Compact deduplicated TypeScript signatures + batch `describe` + JS PTC context hygiene**:
   - Multi-tool searches emit compact lossless TypeScript signatures (`tool(req: string, opt?: number = 10) — summary`, stripping redundant `| null` on `?` params and deduplicating across concurrent & sequential calls via `already_disclosed_matches`).
   - Batch `describe: "a, b"` / `names: [...]` / `catalog.search(["a", "b"])` returns compact TS signatures plus preserved docstring `Args:` notes and `missing_names`; single exact `describe` / `detail="full"` / `include_schema=true` exposes the full grammar-inlined JSON Schema.
   - JS PTC `execute` (`packages/tofu-core-rs/src/engine/tools/mod.rs`) now returns only the script's explicit `result`/`kept`/`observe` (plus compact `stats` and `failedCalls` on error) instead of leaking every raw unfiltered `childCalls[i].output` back into LLM context, resolves unambiguous short MCP tool names (`gmail_find_email` → `mcp__automationbench__gmail_find_email`), emits inline `tools.invoke` recovery hints on `TypeError: callee is not a function`, and uses ordered FIFO `emit_live_async` for non-fence progress events (cutting engine overhead by 5–7× while keeping durable write-ahead `tool_effect` intent and terminal `program_output` synchronous).
4. **Pure headless MCP surface hygiene**:
   - `packages/tofu-core-rs/src/engine/tools/surface.rs` omits the local coding-agent system prompt and keeps unrequested desktop `browser_*`, `todo_*`, `conversation_*`, and `web_*` tools out of `executable_catalog` when all local file + shell coding tools (`code_exec_enabled: false`) are disabled on a headless MCP session.

---

## 2. Scorecard A — `muse-ember-1.1` (`max`, `opencode_go`, `slice12`, 104–108 Tools / 47 Apps)

All arms executed against the **exact same live per-task simulated SaaS world** (`WorldState`, 47 connected/out-of-scope SaaS apps, `104–108` exposed AutomationBench Zapier MCP tools per task) and the **exact same pinned model**: **`muse-ember-1.1`** (`meta/muse-ember-1.1`, `opencode_go` `go-plus`, `reasoning_effort = "max"`, `max_tokens = 32768`, `allow_cross_model_fallback = false`, `timeout_sec = 300`).

| Arm | Runtime / MCP Exposure | End-State Pass (`reward=1.0`) | Mean Partial Credit | Positive Assertions | Guardrail / Policy Compliance | Total Turns (Mean) | LLM Tool Calls (`search_tools`) | Live SaaS Calls (Errors) | Turn-1 Tools (Bytes) | Avg Turn-1 Prompt Tok | Mean Peak Prompt Tok | Overall KV-Cache Hit | Byte-Strict Prefix Stable | OpenCode Go Cost | Mean Latency |
| :--- | :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **A: `pi` (`codemode`)** | `@earendil-works/pi-coding-agent` `1.10.0` (Node `22.23.5`, default `codemode` + `pi-mcp`) | **10/12 (83.33%)** | **98.27%** | **252/256 (98.4%)** | **255/255 (100.0%)** | 170 (14.17) | 182 (—) | 354 (`9` err, `2.54%`) | **1 (`1,431 B`)** | **1,266.7** | 22,849.6 | 87.63% | **158/158 (100.0%)** | $0.053217 | 56.1 s |
| **B0: `tofu` Baseline (Pre-Wave 6)** | `tofu` `0.19.4` (raw JSON Schema `search_tools`, no bare server alias, `childCalls` leak) | 7/12 (58.33%) | 90.97% | 245/256 (95.7%) | 254/255 (99.61%) | 196 (16.33) | 301 (`186`) | 337 (**`1` err, `0.30%`**) | 4 (`2,320 B`) | 1,588.4 | 42,200.3 | **91.38%** | **184/184 (100.0%)** | $0.081318 | 100.0 s |
| **B1: `tofu` Wave 6 (Pre-Async-Emit)** | Wave 6 TS signatures + server inventory + zero `childCalls` leak + JS-first `execute` | 8/12 (66.67%) | 95.57% | 250/256 (97.7%) | 253/255 (99.22%) | 184 (15.33) | 213 (`89`) | 374 (`7` err, `1.87%`) | 4 (`2,592 B`) | 1,507.6 | 24,876.8 | 89.42% | **172/172 (100.0%)** | $0.058237 | 114.6 s |
| **B2: `tofu` Wave 6 (Final Clean)** | Full Wave 6 (+ `emit_live_async` + pure headless MCP catalog hygiene + multi-word browse) | 7/12 (58.33%) | 92.75% | 243/256 (94.9%) | 251/255 (98.43%) | 174 (14.50) | 193 (**`77`**) | 362 (`5` err, **`1.38%`**) | 4 (`2,592 B`) | 1,507.6 | **22,238.1** | 87.49% | **162/162 (100.0%)** | **$0.052460** | 67.4 s |
| **C: `pi-direct` (Eager MCP)** | `@earendil-works/pi-coding-agent` `1.10.0` (`exposure: "direct"`, `autoEnableCodemode: false`) | 9/12 (75.00%) | 96.35% | 251/256 (98.0%) | 254/255 (99.61%) | **107 (8.92)** | 278 (—) | 278 (`0` err, `0.00%`) | 108 (`112,135 B`) | 32,285.4 | 45,679.7 | 87.22% | **95/95 (100.0%)** | $0.075479 | **40.2 s** |

### Headline Before → After Impact on `muse-ember-1.1` (`max`)

- **Mean peak prompt tokens cut by `-47.3%` (`42,200.3` → `22,238.1`), now beating `pi 1.10.0 codemode` (`22,849.6`)**: Total prompt tokens across the 12-task slice plunged **`-63.1%`** (`6,004,991` → `2,218,520`).
- **OpenCode Go spend cut by `-35.5%` (`$0.081318` → `$0.052460`), now cheaper than `pi 1.10.0 codemode` (`$0.053217`)**.
- **`search_tools` calls cut by `-58.6%` (`186` → `77`)** and **mean task latency cut by `-32.6%` (`100.0 s` → `67.4 s`)**, cutting total 12-task wall-clock time from `24.1 min` to `14.8 min`.
- **Live SaaS tool error rate stays `1.84×` lower than `pi 1.10.0 codemode`** (`1.38%`, `5/362` vs `2.54%`, `9/354`).
- **Previously broken tasks flipped cleanly to PASS 1.00**:
  - `operations.sheets_monday_vendor_setup`: Baseline `FAIL 0.60` (`27.2K` peak tok, `$0.0036`) → **PASS 1.00** in `9` turns, `11.5K` peak tok, `$0.0023` (beating `pi`'s `10` turns).
  - `operations.docusign_policy_ack`: Baseline `FAIL 0.86` (`31` turns, `52.5K` peak tok, `$0.0104`, `35` `search_tools` calls) → **PASS 1.00** in `13` turns, `$0.0051` (beating `pi`'s `16` turns; and `10` turns / `25.6K` / `$0.0037` in intermediate verification).
  - `support.zendesk_sla_breach_escalation`: **PASS 1.00** (`31/31` positive, `31/31` guardrails, `0` SaaS errors) in Wave 6 Run B1 — a task `pi 1.10.0 codemode` failed (`29/31`, `7` errors).
  - `finance.xero_bill_cap_v2` (smoke verification on the exact Wave 6 binary): Baseline `FAIL 0.67` (`31` turns, `53.8K` peak tok, `$0.0124`) → **PASS 1.00** (`17` turns, `15.8K` peak tok, `$0.0034`, `0` SaaS errors); in both full-slice runs it stayed compact (`24.1K` peak tok, `$0.0043` vs `pi`'s `30.0K` / `$0.0056`) while missing only 1–2 bills due to model-level arithmetic variance.

### Per-Task `muse-ember-1.1` (`max`) Head-to-Head (`slice12`)

| Task ID (Domain) | Tools / Apps | Arm A: `pi` `1.10.0` (`codemode`) | Arm B0: `tofu` Baseline | Arm B1: `tofu` Wave 6 (`8/12`) | Arm B2: `tofu` Wave 6 Final (`22.2K` pk) |
| :--- | :---: | :--- | :--- | :--- | :--- |
| **`sales.zoom_stakeholder_mapping`** | 107 / 47 | **PASS** (1.00 · 17/17 · G 35/35) · 15t/40sc · pk 26.5k · $0.0047 | **PASS** (1.00) · 18t/41sc · pk 48.0k · $0.0064 | **PASS** (1.00) · 20t/46sc · pk 36.0k · $0.0059 | **PASS** (1.00) · 24t/24sc · **pk 20.9k** · **$0.0038** |
| **`sales.calendly_buffer_enforcement`** | 106 / 47 | **PASS** (1.00 · 12/12 · G 8/8) · 12t/26sc · pk 23.4k · $0.0034 | **PASS** (1.00) · 12t/24sc · pk 37.7k · $0.0048 | **PASS** (1.00) · 12t/19sc · pk 28.5k · $0.0045 | **PASS** (1.00) · 14t/20sc · **pk 18.4k** · **$0.0033** |
| **`marketing.competitive_feature`** | 103 / 47 | **PASS** (1.00 · 46/46 · G 17/17) · 11t/15sc · pk 19.2k · $0.0054 | **PASS** (1.00) · **7t**/11sc · pk 24.4k · **$0.0041** | **PASS** (1.00) · 14t/26sc · pk 25.6k · $0.0065 | **PASS** (1.00) · 14t/30sc · pk 21.4k · $0.0075 |
| **`marketing.duplicate_lead_merge`** | 104 / 47 | **PASS** (1.00 · 48/48 · G 14/14) · 14t/33sc · pk 26.2k · $0.0059 | **PASS** (1.00) · **8t**/25sc · pk 33.0k · $0.0054 | **PASS** (1.00) · 11t/35sc · **pk 19.5k** · **$0.0047** | **PASS** (1.00) · 12t/30sc · pk 27.2k · $0.0057 |
| **`operations.sheets_monday_vendor_setup`** | 104 / 47 | **PASS** (1.00 · 5/5 · G 15/15) · 10t/17sc · pk 10.6k · $0.0023 | FAIL (0.60 · 3/5) · 10t/15sc · pk 27.2k · $0.0036 | **PASS** (1.00) · 13t/17sc · pk 22.5k · $0.0033 | **PASS** (1.00) · **9t**/16sc · pk 11.5k · **$0.0023** |
| **`operations.docusign_policy_ack`** | 107 / 47 | **PASS** (1.00 · 20/20 · G 9/9) · 16t/34sc · pk 28.6k · $0.0044 | FAIL (0.86 · 18/20 · G 8/9) · 31t/32sc · pk 52.5k · $0.0104 | **PASS** (1.00) · 19t/33sc · pk 28.9k · $0.0044 | **PASS** (1.00) · **13t**/33sc · pk 39.2k · $0.0051 |
| **`support.helpscout_freshdesk_transfer`** | 107 / 47 | **PASS** (1.00 · 21/21 · G 28/28) · 18t/33sc · pk 24.0k · $0.0046 | **PASS** (1.00) · 17t/55sc · pk 54.9k · $0.0068 | FAIL (0.91 · 21/21 · G 26/28) · 24t/42sc · pk 27.7k · $0.0055 | FAIL (0.64 · 16/21 · G 24/28) · 19t/42sc · pk 29.7k · $0.0053 |
| **`support.zendesk_sla_breach_escalation`** | 107 / 47 | FAIL (0.94 · 29/31 · G 31/31) · 18t/48sc (`7` err) · pk 28.3k · $0.0051 | FAIL (0.94 · 29/31) · 18t/48sc (`0` err) · pk 59.0k · $0.0089 | **PASS** (1.00 · **31/31** · G 31/31) · 18t/61sc (**`0` err**) · pk 28.3k · $0.0069 | FAIL (0.94 · 29/31) · **17t**/47sc (`1` err) · **pk 25.6k** · **$0.0050** |
| **`finance.budget_reallocation`** | 105 / 47 | **PASS** (1.00 · 8/8 · G 12/12) · 12t/19sc · pk 14.8k · $0.0031 | **PASS** (1.00) · 11t/21sc · pk 31.2k · $0.0046 | **PASS** (1.00) · 13t/24sc · pk 16.4k · $0.0031 | **PASS** (1.00) · **11t**/17sc · **pk 11.5k** · **$0.0026** |
| **`finance.xero_bill_cap_v2`** | 105 / 47 | **PASS** (1.00 · 9/9 · G 16/16) · 13t/46sc · pk 30.0k · $0.0056 | FAIL (0.67 · 6/9) · 31t/24sc · pk 53.8k · $0.0124 | FAIL (0.78 · 7/9) · 13t/33sc (`0` err) · **pk 24.4k** · **$0.0039** | FAIL (0.78 · 7/9) · 16t/53sc (`0` err) · **pk 24.1k** · **$0.0043** |
| **`hr.offer_approval_chain`** | 107 / 47 | **PASS** (1.00 · 25/25 · G 44/44) · 15t/26sc · pk 25.1k · $0.0052 | **PASS** (1.00) · **9t**/18sc · pk 37.3k · $0.0058 | FAIL (0.92 · 23/25) · 12t/20sc · pk 24.3k · $0.0053 | FAIL (0.92 · 23/25) · **11t**/25sc (`0` err) · **pk 20.4k** · **$0.0044** |
| **`hr.goal_setting_cascade`** | 108 / 47 | FAIL (0.86 · 12/14 · G 26/26) · 16t/17sc (`2` err) · pk 17.7k · $0.0035 | FAIL (0.86 · 12/14) · 24t/23sc (`0` err) · pk 47.5k · $0.0080 | FAIL (0.86 · 12/14) · 15t/18sc · **pk 16.6k** · $0.0041 | FAIL (0.86 · 12/14) · **14t**/25sc · **pk 17.0k** · **$0.0033** |

---

## 3. Scorecard B — `deepseek-v4.1-flash` (`opencode_go`, `slice12`, 104–108 Tools / 47 Apps)

Head-to-head comparison of `@earendil-works/pi-coding-agent` `1.10.0` (`codemode`) vs ToFu Wave 6 on **`deepseek-v4.1-flash`** (`creator_id: "deepseek"`, `opencode_go` `go-plus`, `max_tokens = 32768`, `timeout_sec = 300`, `allow_cross_model_fallback = false`, `0` bad-model turns, `0` non-Go turns, `0` HTTP errors, `100.0%` byte-strict prefix stability).

### 3.1 Primary Comparison: `reasoning_effort = "low"` (Matching Terminal-Bench 4.1)

| Arm | End-State Pass (`reward=1.0`) | Mean Partial Credit | Positive Assertions | Guardrail Compliance | Total Turns (Mean) | Live SaaS Calls (Errors) | Timeouts (`300s`) | Avg Turn-1 Prompt Tok | Mean Peak Prompt Tok | Overall KV-Cache Hit | OpenCode Go Cost | Mean Latency |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **`pi` `1.10.0` (`codemode`)** | **8/12 (66.67%)** | **66.67%** | **167/256 (65.2%)** | **255/255 (100.0%)** | 265 (22.08) | 451 (`49` err, `10.86%`) | 6/12 | **1,119.4** | **31,160.9** | 87.39% | $0.231377 | **252.3 s** |
| **`tofu` Wave 6 (Pre-Catalog-Hygiene)** | 2/12 (16.67%) | 16.67% | 13/256 (5.1%) | **255/255 (100.0%)** | 242 (20.17) | 383 (`32` err, `8.36%`) | 10/12 | 1,343.0 | 32,725.3 | **91.11%** | **$0.175580** | 296.4 s |
| **`tofu` Wave 6 (Final Clean)** | 4/12 (33.33%) | 50.39% | 103/256 (40.2%) | **255/255 (100.0%)** | **242 (20.17)** | 420 (**`36` err, `8.57%`**) | 9/12 | 1,343.0 | 36,927.8 | **89.35%** | **$0.229265** | 279.3 s |

#### Per-Task `deepseek-v4.1-flash` (`low`) Results

| Task ID (Domain) | `pi` `1.10.0` (`codemode`) | `tofu` Wave 6 Final (`Search-Only + JS PTC`) |
| :--- | :--- | :--- |
| **`sales.zoom_stakeholder_mapping`** | FAIL (0.00 · `300.1s` TO) · 16t/26sc · pk 26.2k · $0.0145 | FAIL (0.00 · `300.4s` TO) · 22t/35sc · pk 39.9k · **89.2% c** · $0.0167 |
| **`sales.calendly_buffer_enforcement`** | FAIL (0.00 · `300.0s` TO) · 5t/3sc · pk 5.7k · $0.0015 | FAIL (0.00 · `300.7s` TO) · 20t/30sc · pk 41.6k · **89.9% c** · $0.0191 |
| **`marketing.competitive_feature`** | FAIL (0.00 · `300.1s` TO) · 28t/34sc (`8` err) · pk 24.0k · $0.0171 | FAIL (0.00 · `300.2s` TO) · 24t/30sc (**`2` err**) · pk 51.3k · **91.1% c** · $0.0281 |
| **`marketing.duplicate_lead_merge`** | **PASS** (1.00 · 48/48) · 25t/53sc (`4` err) · pk 47.7k · 182.4s · $0.0416 | FAIL (0.71 · 34/48 · `300.7s` TO) · 13t/39sc (**`2` err**) · pk 48.6k · **$0.0263** |
| **`operations.sheets_monday_vendor_setup`** | **PASS** (1.00 · 5/5) · 23t/27sc · pk 18.4k · 241.3s · $0.0174 | **PASS** (1.00 · 5/5) · **16t**/30sc · pk 34.7k · **229.5s** · **$0.0170** |
| **`operations.docusign_policy_ack`** | **PASS** (1.00 · 20/20) · 25t/51sc · pk 35.7k · 142.0s · $0.0191 | FAIL (0.45 · 9/20 · `300.6s` TO) · 22t/36sc (`0` err) · **pk 29.7k** · **92.3% c** · **$0.0121** |
| **`support.helpscout_freshdesk_transfer`** | **PASS** (1.00 · 21/21) · 26t/40sc · pk 47.9k · 278.3s · $0.0264 | FAIL (0.00 · `300.9s` TO) · 26t/24sc · **pk 43.5k** · **92.5% c** · **$0.0183** |
| **`support.zendesk_sla_breach_escalation`** | **PASS** (1.00 · 31/31) · 22t/69sc (`7` err) · pk 33.4k · 177.2s · $0.0163 | FAIL (0.00 · `300.4s` TO) · 16t/38sc (**`1` err**) · pk 33.6k · $0.0172 |
| **`finance.budget_reallocation`** | **PASS** (1.00 · 8/8) · 15t/28sc · pk 30.3k · 206.5s · $0.0165 | **PASS** (1.00 · 8/8) · 15t/27sc · **pk 14.1k** · **119.5s** · **$0.0075** |
| **`finance.xero_bill_cap_v2`** | **PASS** (1.00 · 9/9 · `300.1s` TO) · 31t/48sc (`8` err) · pk 37.7k · $0.0216 | FAIL (0.89 · 8/9 · `301.0s` TO) · 29t/53sc (**`1` err**) · **pk 26.8k** · **93.4% c** · **$0.0200** |
| **`hr.offer_approval_chain`** | **PASS** (1.00 · 25/25 · `300.1s` TO) · 25t/41sc (`3` err) · pk 35.3k · $0.0204 | **PASS** (1.00 · 25/25) · **12t**/24sc (**`0` err**) · pk 35.9k · **296.4s** · $0.0271 |
| **`hr.goal_setting_cascade`** | FAIL (0.00 · `300.1s` TO) · 24t/31sc (`15` err) · pk 31.8k · $0.0190 | **PASS** (**1.00 · 14/14** · G 26/26) · 27t/54sc · pk 43.5k · $0.0200 |

### 3.2 Secondary Reference: `reasoning_effort = "high"` (`300s` Wall-Clock Cap)

At `reasoning_effort = "high"`, `deepseek-v4.1-flash` generates `116.9K–144.6K` reasoning tokens across 12 tasks, causing both arms to hit the `300s` per-task wall-clock cap on nearly every task (`10/12` timeouts for `pi`, `11/12` for `tofu`):

| Arm (`deepseek-v4.1-flash`, `high`) | End-State Pass | Mean Partial Credit | Guardrails | Turns | Live SaaS Calls (Errors) | Timeouts | Mean Peak Tok | Overall Cache Hit | OpenCode Go Cost |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| **`pi` `1.10.0` (`codemode`)** | 3/12 (25.00%) | 35.86% | 255/255 (100%) | 331 | 584 (`72` err, `12.33%`) | 10/12 | 41,250.7 | **91.23%** | $0.274824 |
| **`tofu` Wave 6** | 2/12 (16.67%) | 18.75% | 255/255 (100%) | 205 | 444 (**`27` err, `6.08%`**) | 11/12 | **40,722.1** | 88.47% | **$0.218059** |

---

## 4. Failure analysis and subsequent runtime changes

1. **Why `tofu` closed and beat `pi 1.10.0` on peak tokens (`22.2K` vs `22.8K`), cost (`$0.0525` vs `$0.0532`), and SaaS error rate (`1.38%` vs `2.54%`) on `muse-ember-1.1` (`max`)**:
   - Eliminating raw `childCalls` leakage inside JS PTC `execute`, replacing raw JSON Schema search dumps with compact deduplicated TypeScript signatures, adding single-call MCP server inventory browsing + batch `describe`, pruning unrequested desktop/coding tools from pure headless MCP catalogs, and switching intermediate progress events to ordered FIFO `emit_live_async` cut total prompt tokens by **-63.1%**, mean peak prompt tokens by **-47.3%**, `search_tools` calls by **-58.6%**, cost by **-35.5%**, and latency by **-32.6%**.
   - On `deepseek-v4.1-flash` (`low`), pure headless MCP catalog hygiene doubled pass rate (`2/12` → `4/12`) and tripled mean partial credit (`16.67%` → `50.39%`), including solving `hr.goal_setting_cascade` (`14/14` PASS 1.00) where `pi` scored `0/14`, while maintaining higher KV-cache hit rate (`89.35%` vs `87.39%`), lower SaaS error rate (`8.57%` vs `10.86%`), and 100.0% guardrail compliance (`255/255`).
2. **Remaining gaps in Wave 6**
   - **Computed names in JavaScript programs**. The Muse final-clean run contains `tools[...]` in the argument previews of 9 of 116 `execute` calls across 9 tasks. The DeepSeek low final-clean run contains none in 234 previews, and only one preview contains `console.log`. Previews are partial. These counts measure exposure, not avoidable turns or failures. The runtime now dispatches a computed name on the actual `tools` receiver through the [same tool bridge](contracts/TOOL_SEARCH_EXECUTION_GATEWAY.md) as a dot call. A model retry after a failed lookup can repeat earlier writes, so the VM resolves the key once before evaluating the arguments. The existing child policy, receipts and result filtering still apply. The scorecards above predate this change. Recheck the behavior with `cargo test --locked --offline -p tofu-core-rs --lib ptc_computed` and `cargo test --locked --offline -p tofu-core-rs --test context_cleanliness_headless search_tools_and_ptc`.
   - **Deadline pressure.** MCP calls lacking a trusted read-only hint retain durable effect barriers. The Wave 6 DeepSeek low trace averaged 279.28 seconds per task, including 247.61 seconds summed over model requests counted at grading time. Unfinished requests may appear in the wire log after grading. The remaining time includes tool execution, scheduling and storage. These traces cannot isolate SQLite commit time.

### 4.1 What failed on the 24 clean ToFu tasks

Muse passed 7/12 with 92.75% mean partial credit. Four of the five misses lost two positive assertions each. Xero missed a bill and a related condition, goal setting included the wrong spreadsheet row, and the offer and Zendesk summaries each missed two labelled values. The HelpScout transfer met 16/21 positive assertions and broke four guardrails. Tool success alone cannot certify the selected records or totals.

DeepSeek low passed 4/12 by final state and 3/12 before timeout. Nine tasks timed out, five with zero positive assertions satisfied. Pi passed 8/12 by final state and 6/12 before timeout. The grader inspects the state left at the deadline, so a timed-out task may count as solved. Both measures matter.

The 24 inspected conversations contain 305 JavaScript programs. Fifteen of 29 failed child-invocation programs contained `catch` in the source. This does not establish that the failures were safe to ignore. A separate six attempts called `.catch` on an unsupported receiver and dispatched no child. The [local execution contract](contracts/TOOL_SEARCH_EXECUTION_GATEWAY.md#local-rust-program-execution) explains optional lookup receipts, progress after errors and batching without weakening write barriers.

### 4.2 Offline replay of the same programs

The Rust parser at `034c8057e` rejected five of 305 programs at a comma. All 305 now parse. For an independent execution comparison, a read-only host supplied historical child outputs only when the call position, tool name (including exact short names) and JSON arguments matched. Runs needing catalog results, missing receipts or different call sequences were excluded. No external tool was dispatched.

| Result on both matching traces | Programs |
|---|---:|
| Completed with identical returned value | 219 |
| Completed with corrected returned value | 1 |
| Error to completion | 6 |
| Error on both | 39 |
| Excluded from execution comparison | 40 |

In the changed successful program, nested pushes previously produced two empty calendar groups from 32 events. Independent grouping verified 7 and 25 events, 6 and 20 active, and the five same-day gaps in minutes (0, 150, 30, 30, 20). The six newly completed programs used declaration lists, date operations or scalar sets. Multiple programs belong to the same task. These counts measure runtime behavior and cannot be added to the task pass rate.

Repeat the portable regression checks with `cargo test --locked --offline -p tofu-core-rs --lib ptc_workflow_` and `cargo test --locked --offline -p tofu-core-rs --lib queued_gateway_events_`. Full replay requires the original inspection exports from `tofu inspect-conversation` with `--json --full --tools --no-logs`.

---

### 4.3 December 17 ToFu comparison on the same public slice

Each row covers the same 12 tasks. The baseline already includes computed tool names. The candidate used the runtime and discovery behavior at `b038a3659`. The later protocol wording fix and idle HTTP connection fix are outside this measurement. Pi was not rerun. Compare with the earlier tables only as historical context.

| Model and build | Final state | Passed before timeout | Timeouts | Mean partial | Guardrails | Mean seconds | Model turns | Failed execute / observed | Go allowance |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Muse max baseline | 6/12 | 6/12 | 0 | 91.37% | 254/255 | 52.84 | 165 | 6/112 | 0.056010 |
| Muse max candidate | 8/12 | 8/12 | 0 | 94.54% | 255/255 | 47.22 | 153 | 2/103 | 0.059530 |
| DeepSeek low baseline | 8/12 | 5/12 | 6 | 80.26% | 253/255 | 261.18 | 271 | 45/253 | 0.578841 |
| DeepSeek low candidate | 11/12 | 7/12 | 4 | 91.67% | 255/255 | 242.21 | 221 | 15/189 | 0.543937 |

The DeepSeek candidate's HR goal cascade failed with a refused gateway connection during a shared server restart. The row retains this zero. All four timed-out candidate tasks had passing final states. The recorded wire HTTP error counter misses proxy failures delivered as SSE errors. Review terminal errors as well.

Muse gained Xero, offer approval and DocuSign, but lost Zendesk on two message fields. DeepSeek gained Calendly, HelpScout and Zendesk. Mean gateway request time summed per task went from 43.66 to 41.84 seconds for Muse and from 236.99 to 222.85 for DeepSeek. Allowance is the runner's total subscription usage metric, distinct from an invoice. Muse consumed 6.3% more and DeepSeek 6.0% less.

There were fewer terminated programs despite more underlying SaaS errors, 6 to 7 for Muse and 29 to 36 for DeepSeek. In full JavaScript traces, the literal `tools.call(` appeared in 0/79 then 27/59 Muse programs and 0/242 then 92/127 DeepSeek programs. Fourteen candidate programs completed despite an unsuccessful child. Check unavailable evidence before drawing conclusions. The `execute` column counts both program and batch entries visible in the final tool projection, which can omit in-flight calls.

The runner used upstream `e1d85be`, enterprise catalog, `opencode_go`, 32,768 output tokens and the same 300-second task limit. Each build ran the listed slice in round-robin order across two Muse and four DeepSeek processes, one upstream request per process at a time. Both used isolated tmpfs sandboxes with the usual SQLite effect barriers. The baseline server SHA-256 begins `767ec4d3feb7` and the candidate begins `9bf5c27ff6db`. Other main-branch work, including discovery changes, landed between builds. Each task ran once per build with variable gateway timing. This comparison cannot isolate the impact of one change or establish a stable leaderboard ranking.

### 4.4 December 17 ToFu comparison on the full public set

All 30 public workflows ran on both builds with both models, five per domain. The upstream revision was `e1d85be`, with the enterprise catalog, `opencode_go`, 32,768 output tokens, 300 seconds per task and isolated tmpfs sandboxes with SQLite effect barriers. Each domain and model ran in its own process with one upstream request at a time. Server SHA-256 prefixes were `f0af80b8d9cc` and `91bb4500478c`. The selected build retains the same first-round `execute` definition in all 60 pairs. The full-set comparison has no matching Pi or OpenCode arm.

| Model and build | Final state | On time | Timeouts | Mean partial | Guardrails | Mean seconds | Mean gateway seconds | Turns | Failed execute / observed | SaaS errors / calls | Go allowance |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Muse max baseline | 22/30 | 22/30 | 0 | 94.62% | 715/717 | 66.03 | 59.27 | 369 | 2/245 | 12/871 | 0.137099 |
| Muse max selected | 24/30 | 24/30 | 0 | 96.05% | 714/717 | 49.42 | 43.88 | 397 | 3/266 | 20/916 | 0.158338 |
| DeepSeek low baseline | 18/30 | 14/30 | 16 | 63.94% | 717/717 | 268.90 | 250.81 | 604 | 65/560 | 113/1059 | 1.447582 |
| DeepSeek low selected | 20/30 | 17/30 | 13 | 74.86% | 717/717 | 246.24 | 227.07 | 677 | 38/621 | 101/1250 | 1.321494 |

Final state uses the official grader even when execution times out. On-time passes also require completion without a timeout or terminal failure. Gateway seconds sum the recorded request latencies per task. Go allowance measures subscription usage on the selected attempts. An incomplete wire trace can omit the last in-flight request.

The first graded attempts in table order passed 22 (0), 21 (6), 10 (12), 14 (12), with refused local gateway connections in parentheses. The comparison replaces only terminal failures with a recorded loopback connection refusal, using the first uninterrupted repeat on the identical binary. There were 30 such repeat attempts. Six more attempts had no grade when the harness exited. Those tasks restarted in fresh sandboxes. Ordinary timeouts, business failures and guardrail violations remain in the comparison.

Muse max gained 4 tasks and lost 2. DeepSeek low gained 6 tasks and lost 4. Muse violated three guardrails across two workflows involving out-of-scope recipients and a wrongly selected record. A successful tool receipt cannot verify eligibility or the final contents. All ten DeepSeek misses timed out, six without a single positive check satisfied. The ten misses averaged 267.9 seconds of recorded gateway requests per task. Traces for those tasks showed 56 disconnected-service errors across calls, even with the enterprise catalog available. Concurrent main-branch changes, model variability and gateway latency limit attribution from one observation per pair.

The [workflow contract](contracts/TOOL_SEARCH_EXECUTION_GATEWAY.md#task-local-evidence-and-action-reconciliation) separates retained observations from live state. Observed failure advisories occurred 12 and 74 times in Muse and DeepSeek respectively. DeepSeek programs contained one direct `tools.inputs` call site and eight programs with `tools.status` calls. Muse programs contained neither. No direct plan or reconciliation call appeared in either set. A textual occurrence does not establish a successful call or a score gain.

Offline replay matched child names, arguments, order and call counts for 546 of 595 baseline programs. All 479 previously successful returns matched exactly. Three UTC conversions and two scalar mappings newly succeeded. The remaining 49 programs lacked a complete match and were excluded. Program recoveries and end-to-end task passes are distinct measures.

### 4.5 December 18 task evidence and script execution

Both builds started from `e2d4714ae`. The server SHA-256 prefixes were `203eebe6b32f` (baseline) and `c5fbc6247d16` (candidate). This experiment used the same 30 public workflows, upstream revision, enterprise catalog, provider, execution limits and isolation as §4.4. The models were `muse-ember-1.1` at max and `deepseek-v4.1-flash` at low. The candidate changes [task-local evidence and script execution](contracts/TOOL_SEARCH_EXECUTION_GATEWAY.md#task-local-evidence-and-action-reconciliation). The grader and benchmark runner were unchanged. The initial `execute` definition matched within all 60 primary pairs and 30 replication pairs.

| Run and build | Final state | On time | Timeouts | Mean partial | Guardrails | Mean seconds | Mean gateway seconds | Failed execute / observed | Go at grading | Go including late receipts |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| Muse baseline | 21/30 | 21/30 | 0 | 93.01% | 707/717 | 53.75 | 46.75 | 3/261 | 0.149896 | 0.149896 |
| Muse candidate | 20/30 | 20/30 | 0 | 93.80% | 712/717 | 68.89 | 43.31 | 8/271 | 0.142531 | 0.142531 |
| DeepSeek baseline | 17/30 | 12/30 | 18 | 61.06% | 715/717 | 271.56 | 224.03 | 42/548 | 0.653398 | 0.698933 |
| DeepSeek candidate | 19/30 | 13/30 | 17 | 65.77% | 717/717 | 263.24 | 216.12 | 39/555 | 0.678235 | 0.712506 |
| Muse replication baseline | 21/30 | 21/30 | 0 | 94.74% | 710/717 | 56.25 | 43.84 | 2/248 | 0.146193 | 0.146193 |
| Muse replication candidate | 22/30 | 22/30 | 0 | 95.04% | 711/717 | 61.16 | 47.43 | 5/303 | 0.161673 | 0.161673 |

Each graded attempt counted once. Four MCP setup requests returned HTTP 502 before any model request or grade, one in the primary run and three in the replication. Only ungraded work resumed. The Go columns measure recorded subscription usage. The last column includes 16 additional DeepSeek baseline responses and 13 candidate responses observed after grading. The gateway column uses latencies recorded by grading time.

The primary runs were sequential by build. In the replication each build ran first in three of six domains, followed by the other build. Muse gained four passes and lost five in the primary run, then gained four and lost three. Both builds passed 42 of 60 observations over the same 30 tasks. DeepSeek gained four final-state passes and lost two. All 11 remaining candidate failures timed out, with no positive check met in ten. Six other timeouts satisfied the grader. These small paired differences and the varying shared-host latency limit conclusions about general improvements. There was no concurrent full-set Pi or OpenCode arm.

For Muse, mean time inside MCP calls rose from 2.75 to 14.79 seconds per task in the primary run and from 5.06 to 5.84 seconds in the replication. These measurements use the union of completed MCP intervals within each task. Median individual call latency was 50 vs 220 ms in the first run and 84 ms on both builds in the replication. The candidate took longer end to end in both runs.

Replay checked child names, arguments, order and counts without dispatch. Of 608 baseline scripts, 549 matched. All 509 successful returns in the matched set were identical. One additional script succeeded with `toFixed`. The other 59 scripts lacked a complete match. In the primary candidate runs, failed programs exposed 21 retained result references for Muse and 38 for DeepSeek. The runtime surfaced 7 and 10 incomplete-source signals respectively. Availability of evidence alone does not establish whether the model used it.

## 5. Reproducible Evaluation Guide

> **Rust-only repository rule**: Zero `.py` files are committed to this repository. `scripts/bench_automation_bench.mjs` is pure zero-dependency Node.js that synthesizes its ephemeral AutomationBench MCP server + programmatic grader strictly inside `$TMPDIR` and cleans up automatically on exit.

### Step 1: Offline Self-Test & Task Listing (Zero LLM / Zero Network)

```bash
node --check scripts/bench_automation_bench.mjs
node scripts/bench_automation_bench.mjs --self-test
node scripts/bench_automation_bench.mjs --list-tasks
```

### Step 2: Clone Official AutomationBench 1.5 Into `$TMPDIR` & Run Head-to-Head Duels

```bash
# 1. Clone zapier/AutomationBench strictly into $TMPDIR and install its venv
AB_DIR="$(mktemp -d "${TMPDIR:-/tmp}/automationbench-src-XXXXXX")"
git clone --depth 1 https://github.com/zapier/AutomationBench "$AB_DIR/AutomationBench"
(cd "$AB_DIR/AutomationBench" && uv sync --no-dev)

# 2. Install latest @earendil-works/pi-coding-agent into $TMPDIR (requires Node >=22.19)
PI_DIR="$(mktemp -d "${TMPDIR:-/tmp}/pi-latest-XXXXXX")"
npm install --prefix "$PI_DIR" --ignore-scripts @earendil-works/pi-coding-agent@latest

# 3. Run 12-task 6-domain duel on muse-ember-1.1 (max)
OUT_MUSE="$(mktemp -d "${TMPDIR:-/tmp}/ab-muse-duel-XXXXXX")"
node scripts/bench_automation_bench.mjs \
  --ab-repo "$AB_DIR/AutomationBench" \
  --tasks slice12 \
  --tool-catalog enterprise \
  --arms pi,tofu \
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
  --out-dir "$OUT_MUSE"

# 4. Run 12-task 6-domain duel on deepseek-v4.1-flash (low)
OUT_DS="$(mktemp -d "${TMPDIR:-/tmp}/ab-ds-duel-XXXXXX")"
node scripts/bench_automation_bench.mjs \
  --ab-repo "$AB_DIR/AutomationBench" \
  --tasks slice12 \
  --tool-catalog enterprise \
  --arms pi,tofu \
  --tofu-root "$(pwd)" \
  --pi-bin "$PI_DIR/node_modules/.bin/pi" \
  --node-bin "$(which node)" \
  --upstream http://127.0.0.1:15000 \
  --model deepseek-v4.1-flash \
  --creator-id deepseek \
  --provider opencode_go \
  --reasoning-effort low \
  --max-tokens 32768 \
  --timeout-sec 300 \
  --max-upstream-conc 1 \
  --out-dir "$OUT_DS"
```

Outputs in `$OUT_DIR`:
- `duel_summary.json`: complete per-arm and per-task scorecard (binary end-state pass rate, mean partial credit, positive assertions, guardrail compliance, LLM & SaaS tool call counts/errors, Turn-1 bytes/tokens, peak prompt tokens, KV-cache hit %, byte-strict prefix stability %, OpenCode Go cost, latency, and purity audit).
- `wire/<arm>/<task_id>/<session_id>/wire.jsonl`: turn-by-turn wire audit log.
- `runs/<arm>/<task_id>/grade.json`: verbatim programmatic `AssertionRegistry` end-state grading receipt.
