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
  returned as `configOptions` (`id/category = model`) rather than
  `models.availableModels`.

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

* Non-Antigravity external runtimes (Codex app-server, OpenCode ACP) still
  await interactive composer admission. Flow, Goal Mode, scheduled work,
  child Workers and non-text Antigravity input are outside this native path.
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
* No live signed-in Codex/Antigravity/OpenCode model turn was executed in tests.
  Real probes cover initialize, model catalog, Antigravity handshake and
  (OpenCode) session create/list/delete only; account entitlement and vendor
  policy remain adapter acceptance criteria.
* Claude Code is not adapted yet; no installed CLI or verified protocol was
  available in this change.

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
