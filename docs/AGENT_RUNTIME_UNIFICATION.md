# Agent runtime unification

**Problem.** Subscription login exposed one `method` per subscription. A plan
such as ChatGPT can legitimately be used through Tofu's own model loop (direct
account authorization) or through the vendor's installed CLI (the CLI owns the
login and its own agent loop). Treating the CLI as another OAuth exchange would
either copy credentials Tofu must not own or disguise a whole agent turn as one
model round. Both make context ownership, tool attribution, token accounting
and Stop behavior false.

**Decision.** Separate four concepts and keep one identity for each:

| Concept | Meaning | Owner |
|---|---|---|
| Subscription | The purchased plan (`codex`, `claude`, `antigravity`, a plan-key template) | `packages/tofu-oauth/` |
| Account | One authorized credential or verified host-CLI profile | `packages/tofu-oauth/` and the revisioned routing aggregate |
| Model | The model identity used by routing and registration | `packages/tofu-model-routing/` |
| Runtime | The engine that performs an agent turn (`tofu`, `codex_app_server`, `acp`) | `packages/tofu-agent-runtime/` (Rust) |

`SubscriptionSpec.accesses` publishes every access method with
`supported_runtimes`, `credential_owner` and `availability`. `method` remains
the primary method for older clients; `access_methods` on the subscription
directory exposes all of them. A vendor CLI account is a `local_cli` row with no
`secret_reference` and no `credential_id`; adding it never creates a second
subscription identity.

**Rust ownership (owner decision 2026-11-30).** New backend runtime code is
Rust. lib/agent_runtime was implemented as a behavioral prototype during this
change and then removed; `packages/tofu-agent-runtime` is the production owner.
Python remains the application and task engine; its boundary to this crate is
the local stdio JSON service `tofu-agent-runtime`, not a second Python runtime
implementation.

## Runtime contract

The crate defines `RuntimeBinding`, `RuntimeSession`, `TurnRequest`,
`RuntimeTurnResult`, `RuntimeEvent`, `RuntimeUsage` and `RuntimeProbe` in
`src/contracts.rs`. One operation is an **agent turn**, never a `messages[]`
model call. `RuntimeCapabilities` records only verified behavior:

| Capability | Meaning |
|---|---|
| `context_authority` | `tofu` (Tofu owns effective model context) or `external` (the native session does) |
| `supports_model_round` | The runtime can serve one model-level request (title, embedding, structured output, L2 summary) |
| `supports_system_prompt` | A dedicated system/developer instruction field is honoured |
| `supports_context_injection` | A bounded ToFu projection is accepted when a session opens |
| `supports_native_resume/fork/compaction` | The native protocol exposes that operation |
| `supports_steering`, `supports_mcp`, `supports_approvals`, `supports_usage`, `supports_background_execution` | Verified protocol abilities; `supports_mcp` is true only when the binding supplies `mcp_servers` |

A runtime that can execute an agent turn is not automatically a model-round
endpoint. `routing::require_runtime_for_purpose` refuses `ModelRound`,
`SupportTask` and unauthorized `MultiAgentWorker` use, so logging into Codex CLI
does not silently supply title generation, embeddings, ToFu L2 summaries or
background workers. Unsupported operations return a typed
`RuntimeUnsupported`/`RuntimeError`; nothing is simulated as success.

## Context ownership

Three layers stay explicit; these are ownership layers, not a rename of the
existing L1/L2 compaction algorithms:

* **Durable conversation** — ToFu owns the transcript, Turn history, memory,
  project state, tool records and working facts.
* **Portable handoff** — ToFu owns the selected, bounded summary sent when a
  native session opens (`HandoffSummary`, `ContextHandoffRecord`).
* **Effective model context** — the runtime owns the messages, system prompt,
  native history and any vendor compaction inside its session.

For a `tofu`-authority runtime the existing composer output may be used
unchanged. For an `external`-authority runtime:

* the composed static policy may be passed through a verified instruction field;
* full history is **not** replayed; it is marked withheld and the handoff is
  delivered once;
* a resumed native session receives only the new user turn;
* ToFu's local L2 compactor still owns durable summaries, recall, cross-runtime
  migration and recovery of a lost native session, but it does not overwrite a
  native session's history unless the vendor protocol explicitly supports that
  and the adapter verifies it;
* a Context Receipt distinguishes ToFu's estimate, the delivered projection and
  the runtime's own reported usage. Sending bytes to a CLI stdin is not evidence
  that a model consumed them.

For a fresh CLI session, `tofu-tasks::external_runtime` selects prior user and
assistant text newest first so older messages cannot exhaust the handoff
budget before the latest failure or retry instructions. It emits the selected
text and matching IDs in chronological order and keeps the current prompt separate.

`src/context.rs` owns projection and content-addressed handoff records. A
handoff id covers conversation, runtime instance, native session, generation,
covered Turn ids and the delivered digest, so a stale or edited record fails
verification instead of being trusted.

## Adapters in this change

### Codex app-server (`src/codex.rs`)

Protocol facts come from `codex app-server generate-json-schema` and a live
0.171.0 probe. The adapter starts the installed `codex app-server --listen
stdio://`, calls `initialize`/`initialized`, `model/list`, `thread/start`,
`thread/resume`, `thread/read`, `thread/list`, `thread/fork`, `turn/start`,
`turn/steer`, `turn/interrupt`, `thread/compact/start` and
`thread/unsubscribe`, and maps the v2 notification stream to portable events.
A binding `mcp_servers` object is passed to `thread/start`/`thread/resume` as
`config.mcp_servers`. It never reads, copies or refreshes OAuth token files;
login and renewal stay with the CLI. `resume` first proves the native thread
exists with `thread/read`; a missing thread returns a handoff-triggering
failure instead of a blind `thread/resume`. Approval requests default to deny
and can be forwarded per binding; raw command text is not copied into portable
events.

### Generic ACP (`src/acp.rs`)

Two vendors are verified against live handshakes:

* **Antigravity** (`acp`, executable `agy acp --sandbox`): protocolVersion 1,
  `sessionCapabilities.resume/close`, `_meta.antigravity.systemPrompt.append`.
* **OpenCode** (`opencode_acp`, executable `opencode acp`): protocolVersion 1,
  `sessionCapabilities.resume/close/fork/list/delete`, and its model catalog is
  returned as `configOptions` (`id/category = model`, including grouped option
  arrays `{group, name, options}`) rather than `models.availableModels`.
  OpenCode CLI is surfaced as an access method inside the unified `opencode_go`
  ("OpenCode") subscription alongside Go plan keys and OpenCode Zen API credit,
  never as a duplicate standalone subscription tile, and reconciles into
  `local_cli:opencode` in `tofu.model-routing/v2`.
* **Runtime hardening & compatibility (2026-12-12)**:
  - `tofu-agent-runtime` ACP driver (`src/acp.rs`) sends spec-compliant
    `{"outcome": {"outcome": "cancelled"}}` permission rejections with
    `reject_always` fallback, captures `usage_update` notifications as usage
    fallback (`cachedReadTokens`, `thoughtTokens`, `cost.amount`), and treats
    `max_tokens` / `max_turn_requests` with non-empty output as completed with
    `metadata.stop_reason` rather than discarding output.
  - `tofu-core-rs` (`src/engine/serve/antigravity.rs`, `serve.rs`, `execute_job.rs`)
    eliminates panicking `serde_json::Map` indexing on non-worker configs,
    guards claimed job execution with `catch_unwind` + durable refusal settlement,
    folds explicit conversation `systemPrompt` into OpenCode handoff constraints,
    anchors plain chats on a stable conversation-scoped scratch cwd, and
    preserves `externalRuntime` across queued-turn hydration and draining.

The adapter uses `session/new`, `session/prompt`, `session/cancel`,
`session/resume`, conditional `session/fork`, `session/list`, `session/delete`
and `session/close`, streams `session/update` notifications into portable
events, and forwards permission requests. A binding `mcp_servers` array is
passed to `session/new`/`session/resume`. OpenCode advertises steering and
HTTP MCP in its handshake, but this adapter does not yet own concurrent
steering or a ToFu MCP bridge, so `supports_steering` stays false and
`supports_mcp` is true only for caller-provided MCP servers. Handoff text is
delivered by the stdio service as part of the first user prompt; ACP has no
generic system-prompt field, so `supports_system_prompt` remains vendor
handshake-dependent and false for OpenCode. It does not implement native
compaction or background execution.

### Local stdio service (`src/main.rs`)

`tofu-agent-runtime` reads one JSON request per line and writes one response.
Methods: `probe`, `open`/`open_session`, `run_turn`, `resume`, `fork`,
`list_sessions`, `read_session`, `delete_session`, `compact`, `cancel`,
`request_cancel`, `resolve_approval`, `steer`, `close_session`, `close`,
`shutdown`.
`open` accepts a composed `context` and `handoff`; it builds the projection,
returns it with the content-addressed handoff record and session binding, and
queues the handoff text for the first turn. The first `run_turn` prepends that
text exactly once; a `resume` of the same native session sends only the new
user input. A second `open` is a new native session and legitimately gets a new
handoff.
`run_turn` executes on a worker thread and streams `{"event": ...}` frames
while it runs, so a caller can resolve an approval, cancel, or steer the active
turn before it returns. The final `{"id": ..., "result": ...}` frame carries the
turn result and the committed session binding. `approval_mode = "forward"` on the binding enables approval
forwarding; the default remains immediate deny. It owns sessions for its own
process lifetime. It performs no conversation, routing, storage or
authorization decision; the caller supplies an explicit binding/session. This
is the boundary a future Rust task engine can call without reimplementing the
runtime.

## Tool, memory and multi-agent boundaries

* A runtime's native file/terminal/network tools remain under the vendor
  runtime's own policy and OS isolation. They are not retroactively certified
  by Tofu's tool gateway.
* Portable events carry `origin = runtime_native`; a future ToFu MCP bridge must
  mark its calls `origin = tofu_tool`. Caller-provided `mcp_servers` are passed
  through, but native runtime tools are still not certified by ToFu's tool
  gateway and no ToFu tool effects are claimed.
* ToFu Memory, My Context and project state survive because they are read before
  projection; the runtime's private reasoning/tool history cannot be invented
  into Memory evidence.
* Multi-agent workers need an explicit model-round or background-capable
  runtime. A personal Antigravity subscription path is interactive only.

## Failure, usage and recovery

* `RuntimeUnavailable` is retryable; `RuntimeAuthRequired` marks the vendor
  login as needing re-login; `RuntimeProtocolError` means the peer broke its
  declared protocol; `RuntimeCancelled` claims no result.
* Approval forwarding is opt-in per binding (`approval_mode = "forward"`).
  Codex command/file approvals map allow / allow-for-session / deny / cancel
  to the v2 decision values; ACP permissions expose the vendor's offered
  options and accept an explicit option id. Default `deny` never waits and
  emits no resolvable approval event. Permission-profile upgrades and dynamic
  ToFu tool results still require their own bridge and remain immediate safe
  denials.
* A failed or interrupted turn is returned as a typed status, not converted to
  success. A completed turn commits the native turn id into the session binding;
  a failed turn does not advance `last_committed_turn_id`.
* Usage is reported only when the runtime supplies it. Unknown token counts stay
  absent; subscription usage is never displayed as zero cost.
* Stop cancels the active request locally and sends `turn/interrupt` or
  `session/cancel`. A process that exits or emits an invalid/oversized frame
  fails the transport and is reaped as an owned process group.
  On Linux and macOS, the transport retains the leader's PID through the
  final group signal so descendants cannot hold its pipes open after Stop.
* A lost native session is replaced through a new handoff; the caller records
  `session_replaced` and does not claim exact continuation.

## Alternatives rejected

* **Put the CLI behind the HTTP model dispatcher.** It creates two nested agent
  loops, loses tool attribution and token accounting, and can replay a turn with
  file effects after a retry.
* **Copy the CLI's OAuth token.** It violates vendor terms, duplicates secret
  authority, and cannot refresh or revoke correctly.
* **Replay the full ToFu transcript on every CLI turn.** It pollutes native
  history, spends tokens and invalidates the runtime's prompt cache.
* **Add a Python runtime package as the production owner.** The owner decision
  requires Rust for new backend runtime code; retaining a second implementation
  would create two state authorities.
* **Treat a vendor CLI as a model-round runtime.** A turn-capable runtime is not
  a title/embedding/L2-summary endpoint, and assuming otherwise would spend a
  subscription silently.

## Current gaps (explicit)

Implemented and tested: contracts and capability gates, context projection and
one-shot handoff delivery with session-binding receipts, Codex app-server,
Antigravity ACP (including `session/set_model` and streamed `agent_thought_chunk`
reasoning deltas) and OpenCode ACP stdio adapters, local stdio service with
concurrent Stop/steer/approval resolution and per-turn `purpose` capability
enforcement, typed failure/status mapping, and a capability audit that binds
every true flag to adapter behavior. Interactive personal Antigravity text Turns
accept `externalRuntime: {runtime: "acp", subscription: "antigravity"}` through
ordinary native Turn creation when the live resident advertises the ACP path.
An authenticated personal administrator's request issues
`external_runtime.local_cli.antigravity` as part of the accepted Attempt.
The resident checks the exact conversation, Turn and Attempt grant, the current
host mode and the verified local CLI account before invoking the Rust ACP
adapter. It opens a sandboxed session in managed scratch and uses the retained
bounded text handoff when the conversation has prior context. Streamed text
and reasoning use the existing durable Turn events and settlement. Stop
cancels the active ACP process, and takeover retires a previously entered ACP
Attempt without replaying it. Continuing or regenerating that Attempt requires
a fresh interactive admission. Verified Antigravity model IDs
are served from a reconstructible owner-scoped disk cache written on
`/api/v4/oauth/antigravity/verify` and `/status` (never spawning `agy` on
`GET /api/v4/server-config`). The composer enables the verified personal
administrator's models while the current resident advertises Antigravity text
Turns and its authenticated health reply confirms the same storage authority. If the resident becomes
unavailable or lacks this capability, those models show `no_route` and cannot
be selected in the picker.

Not yet wired in this change:

* Codex app-server still awaits interactive composer admission. OpenCode ACP
  is wired per the design below (Phase 1 chat, Phase 2 delegated workers).
  Flow, Goal Mode, scheduled work and non-text external-runtime input remain
  outside this native path.
* Durable runtime-session binding persistence across process restarts must be
  implemented by the Rust conversation/storage owner; `tofu-agent-runtime`
  retains warm sessions in process and rebuilds lost sessions from a bounded
  one-shot `HandoffSummary`.
* ToFu MCP tool bridge depends on the Rust tool-authorization owner. Until that
  owner exists, this crate only passes caller-configured MCP servers through and
  does not claim ToFu tool authorization.
* Concurrent steering is implemented for Codex; ACP steering remains false.
  Frontend runtime selector, native-compaction UI and cross-runtime migration UI
  are not implemented.
* Approval forwarding covers Codex command/file approval and ACP permission
  options. Permission-profile upgrades and dynamic tool-call results still need
  dedicated bridges.
* No live Codex or Antigravity model turn was executed in tests. Real probes
  cover initialize, model catalog, Antigravity handshake and (OpenCode) session
  create/list/delete. A manual live OpenCode ACP probe (2026-12-09) completed
  one prompt on a free model (`opencode/muse-ember-1.1-free`, reported cost
  0 USD); account entitlement and vendor policy remain adapter acceptance
  criteria until a scripted-peer turn test lands with the wiring below.
* Claude Code is not adapted yet; no installed CLI or verified protocol was
  available in this change.

## Design: OpenCode free models through ACP (chat, lead, workers)

**Problem.** OpenCode's free models are served only to the OpenCode client:
signed-out installs run with a literal `apiKey: "public"` and only zero-cost
models enabled, the server enforces a free-usage quota (`FreeUsageLimitError`),
and other harnesses receive HTTP 403 even with a Console key. Tofu must not
call the inference endpoints directly on the free models' behalf (not even by
imitating OpenCode request headers), and must not register them as ordinary
model-routing Offerings, because then model identity, prices and consent
would be asserted by Tofu instead of the serving client. The supported route
is the one already used for Antigravity: the installed vendor CLI owns its
login, catalog, quota and native tools, and Tofu delegates whole agent turns
over ACP.

**Decision.** Generalize the Antigravity external-runtime path into a
registry-driven ACP path, then admit OpenCode (`opencode_acp`) for three
purposes in phases: interactive chat (Phase 1), delegated project workers
(Phase 2), and project leads (Phase 3). One selection shape everywhere:

```jsonc
// conversation / worker config
{ "externalRuntime": { "runtime": "opencode_acp", "subscription": "opencode" },
  "model": "opencode/muse-ember-1.1-free" }   // ACP configOptions value, verbatim
```

The existing Antigravity shape (`runtime: "acp"`) remains valid and means
exactly what it means today.

### Registry and selection

- `packages/tofu-oauth/` stays the single catalogue of subscription
  vocabulary. Add one row: subscription `opencode`, driver `opencode_acp`,
  executable `opencode`, transport ACP, credential owner `local_cli`,
  resident capability `opencode_text_turn`, allowed purposes
  `[interactive_chat, delegated_worker, lead_turn]`. Antigravity's row gains
  the same purpose list (currently effectively interactive chat only).
- `normalize_external_runtime` (front host) and the engine's `selected()`
  stop comparing against one literal JSON object and instead parse
  `{runtime, subscription}` against the registry. Unknown pairs stay invalid.
- The identity contract (`contracts/conversation_execution_identity_v1.json`)
  gains capability action `external_runtime.local_cli.opencode` alongside the
  Antigravity action. Admission generalizes from
  `has_external_runtime_antigravity_admission` to a parameterized check
  (action + optional account fingerprint). OpenCode needs no account
  fingerprint — Tofu never reads the CLI's credential store; free models work
  signed-out and Go models simply appear in the vendor catalog only when the
  CLI holds a Go credential. The capability is still bound to
  `(conversationId, turnId, attemptId)` and the attended principal.

### Catalog (server-config projection)

Mirror the Antigravity catalog, do not invent a second one:

- `GET /api/v4/oauth/opencode` runs the same cancellable `AcpRuntime` probe
  (initialize → `session/new` in a temp workspace) and returns the vendor
  `configOptions` model list; results cache to
  `runtime-catalog-cache/opencode_u{owner}.json` on probe/verify, exactly
  like `antigravity_u{owner}.json`. `GET /api/v4/server-config` never spawns
  `opencode`; it projects the cache plus resident availability
  (`opencode_text_turn` advertised, signed-in health confirmed), as it does
  for Antigravity.
- Catalog entry shape matches `ExternalRuntimeCatalogEntry`:
  `{runtime:"opencode_acp", subscription:"opencode", label:"OpenCode (CLI)",
  connected:<cli resolvable>, availability, models:[{id,name,free}]}`.
  `connected` for free models means only "CLI found"; Go models appear only
  when the vendor catalog lists them.
- `free:true` is supply evidence, joined from the vendor models endpoint
  (`GET https://opencode.ai/inference/v1/models`, `cost.text.input.price==0`)
  at probe time. Prefix or `-free` suffix heuristics are not labeling
  authority — signed-in Console catalogs also contain paid `opencode/*`
  models. Unknown cost ⇒ not labeled free. Among external CLIs, only
  OpenCode models carrying this authoritative marker may enter free supply:
  installation, health, cached catalogs, model-name suffixes, zero prices,
  or an existing vendor CLI quota (for example Antigravity's personal quota)
  never classify another CLI model as free. Antigravity, Command Code, Kiro,
  Copilot, Gemini, Codex, Claude, Qwen, and custom ACP stay explicit
  authorized non-free paths.
- The picker already renders runtime models generically; each OpenCode model
  row carries `external_runtime:{runtime:"opencode_acp",subscription:"opencode"}`
  and the full ACP model id (e.g. `opencode/big-pickle`).

### Purpose admission replaces the interactive-only boolean

`check_external_runtime_interactive_only` becomes a purpose check driven by
the registry row, evaluated at turn submit and again in the engine:

| Purpose | Who | ACP admission |
|---|---|---|
| `interactive_chat` | user turn, main lane | Phase 1. Same exclusions as Antigravity today (no quotes/references/attachments beyond what the adapter maps, no protected selections). |
| `delegated_worker` | `delegate_project_work` workers | Phase 2. Derived from the parent lead turn's capability; bound to assignment id + worker attempt. Watchdog/L2 roles still cannot delegate. |
| `lead_turn` | project-mode coordinator main lane | Phase 3, two sub-modes below. |
| `model_round` / support (title, embedding, L2 summary) | engine internals | Always refused — ACP declares `supports_model_round:false`. |
| scheduled / automation | unattended | Refused until a standing-delegation record exists (principle 4); never implied by a chat selection. |

`ExecutionPurpose::MultiAgentWorker` in `tofu-agent-runtime::routing` also
refuses ACP today (`supports_background_execution:false`). Delegated workers
are synchronous from the lead's perspective (the ACP `session/prompt` blocks
inside the worker attempt), so Phase 2 admits them under a new
`DelegatedWorker` purpose requiring `AgentTurn` support plus cancellation —
not background execution. True background/swarm execution stays refused.

### Execution generalization

- `engine/serve/antigravity.rs` becomes the generic external-runtime executor
  (driver dispatch only): Antigravity → driver `acp`, executable resolved by
  the existing `agy` lookup, model via `session/set_model`; OpenCode → driver
  `opencode_acp`, executable `opencode` (PATH, then `~/.local/bin` /
  `~/.opencode/bin` — extend `resolve_executable` search dirs), model via
  `session/set_config_option` (already implemented in the ACP adapter).
  Verification differs per subscription: Antigravity re-verifies the account
  fingerprint; OpenCode verifies only CLI presence and catalog membership of
  the requested model id.
- Phase 1 keeps today's session pattern (fresh ACP session per turn, bounded
  handoff prepended, one-shot replay) for both vendors. Phase 2 adds durable
  binding persistence (`conversation → external_session_id, generation`) in
  the conversation/storage owner and resumes native sessions, so long
  conversations and worker follow-ups stop re-paying handoff tokens against
  the free quota.
- Event projection forwards `ToolCall` and `Plan` runtime events into the
  Turn as runtime-native tool rows (title/status only; never raw args,
  output, or command text, per the adapter boundary). Today the Antigravity
  executor drops them; OpenCode sessions are tool-heavy, so this is required
  for a usable lead/worker transcript. Cancellation already flows through
  `observe_cancellation` → `session/cancel`.
- Usage reporting: capture ACP `usage_update` and prompt-result usage into
  turn metadata (tokens; vendor-reported cost amount/currency — `0 USD` for
  free models). The UI may display "Free — reported by OpenCode" but Tofu
  never invents a price. `supports_usage` flips only with a capability-audit
  evidence entry.

### Project mode: three execution modes

- **Mode A — Tofu lead, ACP workers (Phase 2, the default ask).**
  `delegate_project_work` gains optional `runtime: "opencode_acp"` plus the
  existing `model` argument validated against the cached runtime catalog.
  The worker config carries the selection shape above instead of a native
  `model`; the worktree/scratch workspace, assignment record, settlement and
  lead wake-up are unchanged (worker settlement already consumes terminal
  content generically). Constraints that must hold before admission:
  `read_only` workers are refused on ACP until the read-only mapping to
  OpenCode permissions is verified (native edit tools must not write), and
  ACP workers may not spawn further Tofu delegations (their native subagent
  tool, if any, is outside Tofu accounting — approval policy for workers is
  `deny` on permission escalation).
- **Mode B — ACP lead, native orchestration (Phase 3a).** The conversation
  selection applies to the coordinator main lane. Tofu sends one bounded
  project brief (objective, paths, acceptance) as the first prompt; all
  decomposition happens inside OpenCode with its native tools. No Tofu
  assignment records are created and the UI labels the turn
  runtime-native. This is honest delegation, not simulated Tofu dispatch.
- **Mode C — ACP lead with Tofu tools via MCP (Phase 3b).** A localhost MCP
  endpoint owned by the tool-authorization owner exposes
  `delegate_project_work`, worker polling and inspection, scoped by the
  same capability envelope; the binding passes it via `mcpServers` at
  `session/new`. Only then does an ACP lead drive real Tofu dispatch DAGs.
  Mode C is blocked on the MCP tool bridge noted above and is not claimed
  before it exists.

### Errors and quota

New typed kinds in `map_external_runtime_error`, vendor-neutral detail text:
`opencode_cli_missing` (exists in the adapter), `free_limit_exceeded`
(vendor `FreeUsageLimitError`/429 — terminal for the attempt, hint: switch
model, wait for reset, or subscribe to Go; never silently fall back to a
paid route, which would change the cost authority the user selected), and
`runtime_auth_required` for Go models absent from the catalog. No automatic
retry on quota errors.

### Alternatives rejected

- **Direct inference provider with `apiKey:"public"`** — impersonates the
  OpenCode client, contradicts the documented OpenCode-only gate (403 for
  other harnesses), and breaks when the server tightens client checks.
- **Registering free models as Tofu Offerings** — asserts prices/contexts
  Tofu cannot honour, and admission would fail for stealth models with no
  official creator facts anyway.
- **One-shot `opencode run` subprocess per turn** — duplicates the ACP
  driver and loses session resume, cancellation, catalog and event mapping
  that already exist.

### Landing phases and acceptance

1. **Phase 1 — chat.** Registry row + selection parser generalization;
   identity-contract action; catalog probe/cache/projection; turn-submit
   admission for `opencode` interactive chat; executor driver dispatch;
   tool-event forwarding; free-limit error kind. Tests: selection/admission
   units, catalog free-label join, scripted ACP peer (`opencode_acp` driver,
   asserts `set_config_option` model), picker projection test. Antigravity
   behavior unchanged (existing suites are the regression gate).
2. **Phase 2 — workers.** `delegated_worker` purpose; delegate arguments and
   worker-config carriage; parent-bound capability derivation; assignment
   record runtime fields; durable session binding + resume. Tests: fake-ACP
   worker turn settles and wakes the lead; read-only/scheduled/support
   refusals; quota error surfaces in assignment outcome.
3. **Phase 3 — leads.** Mode B purpose admission for the coordinator lane
   with runtime-native labeling; then Mode C behind the MCP bridge
   capability. Tests: project-mode ACP lead completes a worktree-scoped
   assignment; Mode C lead creates a real Tofu assignment via MCP tool.

**Implementation status (2026-12-09).** Phase 1 and Phase 2 have landed:
the `tofu-oauth` registry row (`opencode_acp`/`opencode`, CLI discovery
including `~/.opencode/bin`), the `external_runtime.local_cli.opencode`
identity action, generalized selection parsing and admission, the
`GET /api/v4/oauth/opencode` catalog probe with vendor-cost free labeling
and owner-scoped disk cache, server-config projection with the same
browser warming pattern as Antigravity, executor driver dispatch with
tool-event forwarding and vendor-reported usage, quota error kinds
(`free_limit_exceeded`, `go_limit_exceeded`, `budget_limit_exceeded`),
`delegate_project_work` `runtime:"opencode_acp"` gated by the parent
conversation's `workerRuntime` setting, ACP worker settlement waking the
lead through the existing assignment path, and `approval_mode:"allow"`
bound only to delegated worker attempts. A scripted-peer ACP test proves
catalog parsing, `set_config_option` selection and a completed turn; the
opt-in real-CLI probe covers the live handshake. Remaining from the design:
durable native-session resume across restarts (Phase 2 item), read-only ACP
workers, scheduled admission, and all of Phase 3. There is no dedicated
settings UI entry for setting `workerRuntime` yet — it is a conversation
settings key (`contracts/conversation_settings_v1.json`) until a picker or
settings control owns it.

**Zero-config discovery and one-click install (2026-12-09).** Detection is
automatic: the server probes for the `opencode` binary on PATH,
`~/.local/bin` and `~/.opencode/bin` with no Tofu configuration, and the
model picker warms the catalog once when the resident advertises
`opencode_text_turn`. When the CLI is missing, Settings → Subscription
Login → OpenCode (`oauthDetailOpencode`, backed by the `opencode` local_cli
spec) auto-installs on open and offers a retry button on failure. The
installer (`POST /api/v4/oauth/opencode/install`, composition-owned in
`tofu-server`) resolves the latest official GitHub release per host
platform (Linux tar.gz in-process; macOS zip via system `unzip`; Windows
unsupported because ACP execution is unix-gated), verifies the asset
against the release `SHA256SUMS`, and publishes `~/.opencode/bin/opencode`
atomically under an exclusive lock — never executing a downloaded script.
After install the card re-probes and publishes the fresh catalog to the
picker via `tofu:ext-models`, so no restart or manual config is needed.

**Generation coherence hardening (2026-12-10).** The incident that motivated
this design had three layers of skew: uncommitted code (invisible to
generation builds, which materialize the committed revision), a server-only
restart that kept the old engine, and live-checkout frontend assets served
beside older binaries. Fixes landed: ordinary project chats are admitted
for ACP turns with named blockers instead of one opaque refusal; the
server logs a startup capability handshake against the resident engine,
and `server-config` carries a `runtime` block
(`generation`, `sourceRevision`, `antigravityReady`, `opencodeReady`) so
surfaces can distinguish a missing CLI from an outdated engine; picker and
settings-card stale-engine states render an explicit "runtime outdated"
notice with an update action; and the update panel's restart button reads
"Update runtime & restart" whenever a prepared generation's revision
differs from the running commit. Manager restart remains one approval →
prepare → atomic switch of server+engine+storage; builds run in the
background prewarm/monitor while the current generation keeps serving.

**Multi-CLI coordination and runtime hardening (2026-12-12).**
- **Pure transition planner (`packages/tofu-agent-runtime/src/transition.rs`)**:
  `decide_session_transition` classifies live session switches (`reuse`,
  `switch_model_in_session`, `restart_and_resume`, `create_with_handoff`,
  `reject`) without I/O, enforcing owner and instance isolation.
- **Incremental delta handoff (`packages/tofu-agent-runtime/src/context.rs`)**:
  returning to a previously bound native runtime (`Codex -> Claude -> Codex`)
  uses `HandoffStrategy::DeltaSinceLastSeen` and `project_delta_handoff` to
  deliver only turns after `last_committed_turn_id`, preserving command output
  tails (`tail_command_evidence`) where verdicts appear.
- **Owner-scoped daemon pooling (`packages/tofu-agent-runtime/src/pool.rs`)**:
  `RuntimeSessionPool` multiplexes conversations of the same
  `(owner_id, runtime_instance_id, environment_id)` onto one resident daemon
  (`codex app-server`), detaching individual sessions via `thread/unsubscribe`
  and retiring instances cleanly on settings/credential changes.
- **Claude Code CLI adapter (`packages/tofu-agent-runtime/src/claude.rs`)**:
  first-party `claude_code` driver over `claude -p --output-format stream-json`,
  stripping ambient API keys, supporting `--resume`/`--fork-session`, MCP
  config injection, usage accounting, and typed rate-limit/auth errors.
- **Process-tree scope isolation (`packages/tofu-agent-runtime/src/scope.rs`)**:
  wraps Linux child agents in transient `systemd-run --user --scope` units with
  `oom_score_adj=300` (and `OOMPolicy=continue` for shared daemons) when a user
  bus is present, reaping `setsid` descendants and classifying `Result=oom-kill`,
  with transparent fallback to POSIX `process_group(0)`.

**Unified External CLI Registry, Generic ACP & Multi-Level Failover (2026-12-21).**
- **Problem.** External CLI dispatch previously duplicated incompatible
  hardcoded `(driver, subscription)` tables across `acp.rs`, `antigravity.rs`,
  `coordination_runtime.rs`, `swarm_native.rs`, `settings_resolution.rs`, and
  `tofu-tasks/src/external_runtime.rs`: `acp.rs` accepted only `acp` and
  `opencode_acp`, Antigravity (`acp`) was missing from `delegate_project_work`,
  `spawn_agents`, `resource_brief`, and `plan_supply`, ACP sessions never
  resumed across turns in `ExternalSessionCoordinator`, Swarm external CLIs
  lacked `SupplyHealthAuthority` tracking and native failover, and
  `map_external_runtime_error_for` misattributed `codex`/`claude` failures to
  Antigravity. Command Code's `$1/mo` Go plan allowance is CLI-only (cannot pay
  the Provider API), yet its native ACP server (`cmd acp`) had no adapter wiring.
- **Decision.**
  - Added single-authority `packages/tofu-agent-runtime/src/registry.rs`
    (`ExternalRuntimeSpec`, `ExternalProtocol`, `AcpModelSelectMethod`,
    `resolve_pair`, `discover_installed_clis`) covering `acp` (Antigravity `agy`),
    `opencode_acp` (`opencode`), `codex_app_server` (`codex`), `claude_code`
    (`claude`), `command_code_acp` (`cmd acp`), `qwen_acp` (`qwen --acp`),
    `kiro_acp` (`kiro-cli acp`), `copilot_acp` (`copilot --acp --stdio`),
    `gemini_acp` (`gemini --acp`), and extensible `acp_custom`.
  - Generalized `AcpRuntime` (`src/acp.rs`) over `registry::find_spec_by_driver`,
    added `AcpModelSelectMethod::Auto` (protocol-driven detection of
    `configOptions` vs `availableModels`), optional `acp_args` override, and
    `resume_session_until` so `ExternalSessionCoordinator` resumes native ACP
    sessions across turns before falling back to `open_session_until` with full
    handoff.
  - Wired all registered CLIs into `delegate_project_work`, `spawn_agents`
    (with health recording and automatic native failover on clean worktrees),
    `ExternalSessionCoordinator` (universal `externalFallbackModels` rotation
    and `SupplyHealthLedger` tracking), `normalize_external_runtime`,
    `resource_brief`, KV-stable `resource_context`, and Resource Hub snapshots,
    and added secondary `FreeFirst` charter auto-routing from OpenCode Free into
    verified Antigravity CLI pools before native fallback. Added `local_cli`
    access methods for `claude` (`claude_code`) and `command_code`
    (`command_code_acp`) in `tofu-oauth/src/subscriptions.rs` and
    `oauth_subscription_specs.json`, and fixed vendor-specific error mapping in
    `tofu-tasks/src/external_runtime.rs`.
- **Alternatives rejected.** Writing separate adapter crates per ACP vendor
  CLI (violates Standing Principle 4 — ACP v1 is one protocol) or scraping
  interactive-TUI-only ad-supported CLIs such as `freebuff` via PTY hacks
  (fragile, violates vendor terms, and lacks structured protocol guarantees).

**Mode C Authorized Loopback MCP Tool Bridge & Unified External CLI Hub (2026-12-21).**
- **Problem.** External CLIs previously could not run as bound Project
  Coordinators/Leads (`turn_submit.rs` and `antigravity.rs` refused
  `_coordinatorReportScope`) because external runtimes lacked access to
  ToFu-owned coordination, supply, supervision, and swarm tools. In addition,
  only `antigravity` and `opencode` had probe endpoints, disk-cache projection
  into `GET /api/v4/server-config`, `model_routing.rs` `local_cli` readiness
  checks, capability grant actions, and Settings UI cards.
- **Decision.**
  - Added per-vendor admin capability grants for all 9 local CLIs in
    `contracts/conversation_execution_identity_v1.json` and
    `packages/tofu-conversation-sync/src/execution_identity.rs`
    (`external_runtime_action_for`), and generalized `turn_submit.rs` and
    `model_routing.rs` to admit all registered CLIs and bound Mode C
    Coordinator turns.
  - Added Mode C ephemeral loopback MCP tool bridge
    (`packages/tofu-core-rs/src/engine/serve/external_mcp_bridge.rs`) bound to
    `127.0.0.1:0` with a per-attempt 256-bit constant-time Bearer token,
    strictly allowlisted against the Turn's authorized `ProductionToolPort`
    (`delegate_project_work`, `review_project_work`, `cancel_project_work`,
    `update_task_progress`, `report_to_user`, `update_coordinator_board`,
    `resource_brief`/`resource_query`/`resource_storage`/`resource_execute`,
    `project_memory`, conversation supervision, and `spawn_agents`). Wired
    driver-specific `mcp_servers` injection for ACP, Codex, and Claude in
    `packages/tofu-core-rs/src/engine/serve/antigravity.rs`, projecting live
    bridge calls with `origin: "tofu_tool"` into the Turn's durable event
    stream while preserving automatic `FallbackToNative` on CLI failure.
  - Added `GET /api/v4/oauth/external-clis` (zero-spawn inventory + cached
    models + official install commands from `registry.rs`) and
    `POST /api/v4/oauth/external-clis/probe` (single-flight bounded probe ->
    atomic `runtime-catalog-cache/<sub_id>_u1.json` -> `model-routing/v2`
    reconciliation), registered in
    `packages/tofu-api-contracts/src/route_registry/providers_and_billing.rs`,
    and projected all installed/cached CLIs into `GET /api/v4/server-config`
    without spawning CLIs on read paths.
  - Added reusable `frontend/src/features/settings/external-cli-card.ts`
    (`mountExternalCliCard` and `mountLocalClisHub`) mounted on Command Code,
    Codex, Claude, and the overview Local Coding CLIs hub (`qwen`, `kiro`,
    `copilot`, `gemini`).
- **Alternatives rejected.** Reimplementing coordination/supply tools inside
  external CLI plugins or spawning CLIs on `GET /api/v4/server-config`
  (duplicates authority and regresses read latency) or executing unverified
  remote install scripts from the server (security risk; Settings only
  displays copyable official install commands and docs links).

**Structured ACP JSON-RPC Error Classification, Reset Propagation & Diagnostics (2026-12-22).**
- **Problem.** `JsonLineProcess::read_loop` (`packages/tofu-agent-runtime/src/process.rs`)
  ignored `error.data` (`errorName`, `status`, `retryAfterMs`, `details`) and
  relied on three brittle message substrings (`"go usage limit"`, etc.). When
  `opencode acp` returned `ACPServiceFailureError` with
  `data: { errorName: "provider.go-limit", status: 429, retryAfterMs: 404229000 }`
  and `"OpenCode Go monthly usage limit reached"`, it fell through to generic
  `RuntimeError::Rpc { code: -32603 }` → opaque `external_runtime_unavailable`
  (`"OpenCode 运行时调用失败（runtime_rpc_error）"`). Downstream,
  `runtime_error_for` dropped `hint`, `retryable`, and `retryAfterMs`;
  `classify_supply_signal` and `classify_supply_failure` did not recognize
  `go_limit_exceeded`/`free_limit_exceeded`/`budget_limit_exceeded` or
  `*_login_required` codes (misclassifying quota exhaustion as transient
  transport errors without the exact reset horizon); `adapters.rs` discarded
  `hint`/`retryAfterSeconds`/`resetsAt` from terminal `done.error`; and failed
  external runtime attempts emitted no diagnostic line to `server-console.log`.
- **Decision.**
  - Extended `RuntimeError::Unavailable` with optional non-secret
    `retry_after_ms: Option<u64>` (`RuntimeError::unavailable_with_retry`) and
    updated `RuntimeError::retryable()` to distinguish terminal quota/policy/model
    kinds from transient failures without forwarding raw vendor text.
  - Upgraded `classify_rpc_error_value` in `process.rs` to inspect structured
    `error.data` (`errorName`, `type`, `status`, `retryAfterMs`, `details`) before
    text fallback, covering OpenCode ACP `provider.*` error names, `output-limit`,
    `permission.rejected`, `CatalogNotReady`, `ServerUnavailable`, and
    `ACPInvalidModelError` (`-32602`), while preserving `-32000` (`AUTH_REQUIRED`)
    handling in `AcpRuntime` (`open_session` and `run_turn`) and mapping empty
    `stopReason: "refusal"` to `content_filter`.
  - Expanded `map_external_runtime_error_with_retry` (`tofu-tasks`) to format
    reset countdowns, map typed rate-limit/quota/timeout/network/upstream/policy/
    model errors, and emit `retryable` + `retryAfterSeconds`.
  - Added typed external-runtime quota/auth/model/bad-request codes to
    `classify_supply_signal` (`tofu-model-routing`) and `classify_supply_failure`
    (`tofu-resource-fabric`), forwarded `retry_after_ms` through
    `record_external_runtime_failure` (synthesizing standard `retry-after`
    seconds for `SupplyHealthAuthority` + passing exact ms to `SupplyHealthLedger`),
    preserved `hint`, explicit `retryable`, `retryAfterSeconds`, and `resetsAt`
    through `antigravity.rs` → `done.error` → `adapters.rs` → `settlement.error`,
    and logged secret-free structured diagnostics on external runtime failures.
- **Alternatives rejected.** Forwarding raw child JSON-RPC `error.message` or
  `error.data` directly to Turn settlement (violates the adapter diagnostics
  boundary and leaks org URLs or provider internals) or hardcoding synthetic
  cooldown durations instead of propagating upstream `retryAfterMs` (violates
  Standing Principle 5).

## Verification

```sh
cargo test -p tofu-agent-runtime
cargo test -p tofu-agent-runtime --test capability_audit
cargo test -p tofu-agent-runtime --test stdio_handoff
cargo test -p tofu-agent-runtime --test stdio_steer
cargo test -p tofu-agent-runtime --test real_cli_probe -- --ignored
cargo clippy -p tofu-agent-runtime --all-targets -- -D warnings
cargo fmt --check -p tofu-agent-runtime
```

Python subscription semantics:

> Historical Python verification command (retired 2026-12-04).
> Use the owning crate's `cargo test` command from `PACKAGE_MAP.md`.


## Capability audit

the owning crate's test suite asserts the exact true-flag set for Codex,
Antigravity ACP and OpenCode ACP and refuses any true flag without an evidence
entry. The evidence tests are:

| Flag | Codex | ACP |
|---|---|---|
| system prompt | the owning crate's test suite | the owning crate's test suite (Antigravity only) |
| context injection | the owning crate's test suite | the owning crate's test suite |
| native resume | the owning crate's test suite (`thread/read` first) | the owning crate's test suite |
| native fork | the owning crate's test suite | the owning crate's test suite |
| native compaction | the owning crate's test suite | false |
| steering | the owning crate's test suite | false |
| MCP | the owning crate's test suite | the owning crate's test suite |
| approvals | the owning crate's test suite | the owning crate's test suite |
| usage | the owning crate's test suite | false |

Python files under `tests/fixtures/` are test-only scripted protocol peers. They
are the deliberate exception allowed by the repository rule for fixtures; they
are not backend runtime code.
