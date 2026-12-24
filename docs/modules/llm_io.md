# LLM I/O and dispatch

> **Cutover note (2026-12-07):** this map now names the Rust owners. The Python
> LLM stack was deleted on 2026-12-04; its implementation history is in Git and
> in [`../RUST_REWRITE_EVIDENCE.md`](../RUST_REWRITE_EVIDENCE.md).

This domain owns provider wire encoding, streaming, request repair, reasoning
replay, dispatch policy and route selection. It does not own conversation
state, durable Turns or the browser renderer.

## Current owners

| Concern | Owner |
|---|---|
| Chat / Anthropic / Responses request and stream wire | `packages/tofu-core-rs/src/` |
| SSE framing, translation, accumulation and stream watchdog | `packages/tofu-core-rs/src/` |
| Error classification and learned request repair | `packages/tofu-core-rs/src/` |
| Reasoning / encrypted-state compilation and replay | `packages/tofu-core-rs/src/`, `packages/tofu-core-rs/src/engine/provider_adapters.rs` |
| Dispatch planning, slot scoring, retry and quota | `packages/tofu-model-routing/src/`, `packages/tofu-model-routing/src/resilience/` |
| Unified supply resilience & failover broker | `contracts/supply_resilience_v1.schema.json`, `packages/tofu-model-routing/src/resilience/`, `packages/tofu-core-rs/src/engine/supply_broker.rs` |
| Model routing, candidate compiler and route snapshot | `packages/tofu-model-routing/src/` |
| Provider credentials, subscriptions and OAuth accounts | `packages/tofu-oauth/src/`, `packages/tofu-front-rs/host/src/routes/*` |
| Resident provider round composition | `packages/tofu-core-rs/src/engine/provider_wire.rs`, `provider_routing.rs`, `stream/` |
| Model registry data and media facts | `lib/model_info/`, retained `lib/model_info/` data |
| Outbound HTTP policy | `packages/tofu-storage-client/` only for storage; provider transport uses the shared network authority |

The wire contract is `contracts/api_v1.yaml`,
`contracts/model_routing_v2.schema.json`, and
`contracts/supply_resilience_v1.schema.json`. Generated Rust/TypeScript types are
outputs; edit the contract first and run `make contracts`.

## Request flow

1. Routing selects an exact model/provider candidate from the maintained
   catalog and the owner's grants. An unknown or retired identity refuses; it
   never falls back to a similar name.
2. The request builder canonicalizes messages, tool declarations, reasoning
   settings and provider-specific options once. The same canonical request is
   used for dispatch, replay evidence and cost accounting.
3. The provider adapter encodes the protocol body and headers. Credentials are
   resolved at the transport boundary; model-visible text never carries a
   secret.
4. The stream is parsed into typed events. SSE framing, partial UTF-8, tool-call
   deltas and reasoning blocks are accumulated by the protocol owner.
5. Completion produces either text, tool calls, a typed refusal or a classified
   error. Failover/retry uses the dispatch policy; a stream that has delivered
   user-visible bytes is not silently replayed as a fresh request.
6. The engine consumes the typed result and settles the round. Usage and cost
   projections come from the successful response, not from an estimate.

## Protocol adapters

Chat Completions, Anthropic Messages and OpenAI Responses are separate wire
encodings behind one dispatch boundary. Shared behavior (tool-call ids,
reasoning, cache markers, finish reasons, error classes) is normalized in
`tofu-llm`; provider-only fields stay in that adapter. A new protocol starts
with a contract and a recorded fixture, not a branch inside the agent loop.

## Tool-call ID wire contracts

- A tool call has one stable id from the provider response through the round,
  the effect intent, the canonical result and the replay record.
- A provider that omits or reuses ids is repaired before admission; the
  repaired id is recorded and reused on replay.
- Parallel calls preserve provider order in the response and admission order in
  execution. A result is matched by id, never by array position.
- A tool call from an earlier round cannot be re-executed by a later replay;
  it is restored from its receipt.

## Encrypted reasoning: one replay decision

An encrypted reasoning/thinking block is replayed only when the same provider,
model, route and policy witness produced it. A route or model change drops the
opaque block and keeps the readable summary when the protocol allows it. A
failed or missing encrypted state is a typed refusal, not a silent downgrade.
The replay decision is recorded per round so a later reader can tell which
blocks were reused, stripped or regenerated.

## Declared inference profiles

Model capabilities (context, output, reasoning efforts, tools, vision, media)
come from the maintained catalog, not from a prompt-time guess. A profile is
declared once and projected to the browser and the request builder. A missing
fact stays unknown or refuses registration; it is never filled with an
invented default. See [`../MODEL_REGISTRATION.md`](../MODEL_REGISTRATION.md).

## SSE framing and stream-activity watchdog

SSE parsing is incremental, byte-bounded and protocol-specific. The stream
watchdog observes activity, not total wall time: a silent stream yields after
the configured deadline, while a slow but progressing stream is not killed.
Cancellation closes the upstream body and releases the slot. A retry after
cancellation starts a new request identity.

<a id="native-physical-writes-and-stdio-framing"></a>
## Native physical writes and transport framing

The provider transport owns TLS, proxy selection, HTTP/2 framing and physical
write deadlines. A write budget, when configured, bounds post-connect writes
and flushes; it does not replace connect, header, stream-idle, caller Stop or
task deadlines. A transport error is classified before retry so a TLS/proxy
failure is not reported as a model refusal.

<a id="waitable-quota-in-an-admitted-python-invocation"></a>
## Waitable quota in an admitted invocation

A quota/subscription wait is an explicit admitted state with a reason and
deadline. The request keeps its owner, model and account binding while it
waits. Stop and cancellation retire the wait; a later retry is a new attempt.
Quota refusal never rotates to a different provider or owner.

## Dispatch policy

- Candidate order comes from route selection, not from a blind provider list.
- Slot scoring accounts for account health, quota windows, latency and
  affinity, but never admits a request the owner did not authorize.
- Retry budgets are fixed contract values; no retry loop is added around a
  stream that already delivered visible bytes.
- A provider-wide failure is classified once and shared by waiters; it does
  not create a per-request probe storm.
- The chosen route, candidate fallbacks, retry reasons and final usage are
  recorded in the task's request trace.

## Health and traceability

Provider health is a typed observation with a timestamp and source. A stale
health fact cannot authorize a route; a route snapshot is revalidated at
admission. The Request Inspector reads the same canonical request and stream
events the engine used; it does not reconstruct a second request.

## Unified Supply Resilience & Harness Failover (`tofu.supply-resilience/v1`)

**Problem.** HTTP 429s, subscription/OAuth rolling quota exhaustion, SSE-embedded
rate-limit errors (with `status_code = 0` or float/future `resets_at` fields),
context-length overflows, and cross-process health silos previously caused
conversations, swarms, compaction jobs, and external CLI workers to fail
directly even when healthy backup accounts, sibling providers, or paid overflow
models existed.

**Decision.**
- **Contract & unified classifier**: `contracts/supply_resilience_v1.schema.json`
  (generated to `packages/tofu-contracts/src/generated_supply_resilience.rs` and
  `frontend/src/api/supply-resilience.generated.ts`) declares `SupplyScope`,
  `FailureClass`, `OutageHorizon`, `FailoverLadder`, `ScopeHealthRecord`,
  `SupplyObservation`, and `SupplyHealthLedgerV2`.
  `packages/tofu-model-routing/src/resilience/classify.rs` maps HTTP, SSE,
  transport, and CLI errors into exact blast-radius scopes (`Deployment`,
  `ProviderModel`, `Credential`, `Connection`, `ExternalRuntime`) and horizons
  (`ImmediateRepair`, `TransientBackoff` over the shared `[5, 15, 30, 60, 120]s`
  ladder, `KnownResetAt` from authoritative upstream headers/bodies/OAuth
  windows, or `UntilConfigChange` tied to owner `routing_revision`).
- **Single `SupplyHealthAuthority` & cross-process sync**:
  `packages/tofu-model-routing/src/resilience/authority.rs` provides RAII
  single-flight `ProbeLease` recovery (no probe storms), multi-scope
  evaluation, Condvar-preemptible waits, and `routing_revision` auto-heal.
  `tofu-front-host` and `tofu-engine` synchronize live observations (OAuth plan
  quota readings, routing config commits, `/v1/*` failures, and operator resets)
  over private control RPCs `supply_health_ingest` and `supply_health_snapshot`
  (`contracts/command_control_v1.json`).
- **Zero-hyperparameter planner & universal `SupplyBroker`**:
  `packages/tofu-model-routing/src/resilience/planner.rs` and
  `packages/tofu-core-rs/src/engine/supply_broker.rs` apply a 5-level failover
  ladder (default `CrossSupplyTier`: same-deployment → sibling credential/account
  → sibling provider → quality-preserving cross-model → paid overflow / native
  handoff) across all 6 execution paths (main Turns including bootstrap route
  rescue, context-overflow larger-model rescue, and mid-stream prefix-preserving
  continuation; external CLIs for all subscriptions; native Swarm; compaction
  summarizer; `/v1/*` compat; and API/headless).
- **Observable `supply_wait` & durable background auto-resume**:
  short waits emit `supply_wait` (projected into `livePhase` without clearing
  streamed text) and wake immediately on config change, probe recovery, or
  operator reset. When an autonomous/background/Goal/Worker Turn hits a
  fleet-wide authoritative `KnownResetAt` exhaustion, `execute_job.rs` schedules
  a deferred recovery successor via `worker_job.defer` (clamped to TofuDB's 24h
  protocol step) so zero worker threads block while waiting for quota reset.

- **Non-session & bypassed LLM callers + Swarm external runtime bridge**:
  `packages/tofu-core-rs/src/engine/supply_broker.rs` exposes
  `FailoverProviderPort::stream_with_model` and `invoke_text_with_failover` for
  unbilled non-interactive pipelines (`research_document.rs`), while metered
  single-attempt paths (`metered_text.rs`, paid `manual_compaction.rs`,
  `research_protocol_draft.rs`, `timer_model_check.rs`, `personal_timer.rs`,
  `knowledge_enrichment.rs`) wire `ProviderCircuitBreaker` + `OAuthTokenManager`
  without weakening single-attempt direct-billing holds; free/unbilled
  `manual_compaction.rs` resolves verified sibling targets for automatic failover,
  and `headless_text.rs` records `SupplyHealthAuthority` verdicts + cross-process
  `supply_health_ingest` observations with one cancel-preemptible retry on
  protocol-bounded `RateLimitBurst` / `TransportOrUpstream`.
  `packages/tofu-core-rs/src/engine/serve/external_runtime.rs` unifies external
  CLI/ACP health tracking and dynamic native fallback across both direct/worker
  Turns (`antigravity.rs`) and Swarm external sub-agents (`swarm_native.rs`),
  which automatically fall back to `FailoverProviderPort` native execution when
  an external CLI fails or is cooling.
  `packages/tofu-core-rs/src/engine/tool_output_budget.rs` enforces redaction
  before UTF-8-safe head/tail truncation across verification feedback and
  delegated worker summaries.

**Alternatives considered.** Per-path ad-hoc retry loops with numeric score
weights or retry caps (rejected: violates Standing Principles 4 and 5 and
creates split-brain cooldowns); blindly replaying partial visible text on
mid-stream 429 (rejected: duplicates output; mid-stream continuation preserves
the emitted prefix and instructs the fallback model to continue seamlessly).

### Target-aware reasoning adaptation & capability-safe failover (2026-12-22)

**Problem.** Cross-model failover (including mid-turn quota failover and
startup route failover) and direct dispatches carrying composer/caller reasoning
settings (`thinkingDepth: "xhigh"`, `effort: "low"`, `thinkingDepth: "persistent"`)
failed pre-flight with `ReasoningContractError: unsupported_reasoning: destination reasoning support is not declared`
(or `unsupported_effort: destination effort ladder is undocumented`) whenever a
destination model declared `reasoning.support: "unsupported"` / `"unknown"`,
lacked a profile, declared an undocumented or narrower effort ladder, or used a
non-persistent protocol. Three interlocking defects caused the outage:
(1) `ResilientStreamingProvider::prepare_for_target` filtered `self.reasoning`
by checking `r.get("mode")` and `r.get("strict")` on raw request maps that never
carry compiled `Intent` fields (making the guard a dead no-op) while still
forwarding reasoning intents to `"unsupported"` targets;
(2) `session.rs` availability failover selected fallback models without checking
context-window fit or preferring reasoning-capable destinations (and
`model_supports_vision` treated text-only `qwen2.5-*` / `llama-3.*` as
vision-capable when capability lists were absent); and
(3) `FallbackState` and `FailoverProviderPort` aborted immediately on zero-byte
pre-flight per-destination contract incompatibilities (`ProviderOutcome::Internal`)
instead of advancing to the next healthy fallback model.

**Decision.**
- **Single destination reasoning adapter (`reasoning::adapt_request_for_profile`)**:
  `packages/tofu-core-rs/src/reasoning.rs` exposes `adapt_request_for_profile`
  beside `capture_intent` / `resolve_control`, leaving the strict `compile()`
  contract (and `catalog_golden.json` / `wire_golden.json`) untouched.
  `ResilientStreamingProvider::prepare_for_target` adapts every dispatch target's
  reasoning payload against its declared `inference_profile` and wire protocol:
  stripping reasoning controls (while preserving sampling extras and explicit
  `off` + `disabled_temperature` on `"unsupported"` profiles) when reasoning is
  unsupported/undeclared/non-builtin, promoting unrepresentable or undocumented
  exact `effort` to preset clamping (`thinking_depth`), clamping `budget_tokens`
  to declared bounds, guarding Responses wire-format compatibility, and
  degrading unsupported `"persistent"` onto `"max"` preset clamping.
- **Pre-flight route incompatibility failover**: `provider_wire::is_route_contract_incompatibility`
  identifies zero-byte per-destination contract rejections so `FallbackState`
  and `FailoverProviderPort` advance across remaining healthy models without
  masking genuine runtime/replay internal errors.
- **Zero-hyperparameter capability/context/reasoning failover ordering**:
  `bootstrap_turn.rs` / `supply_broker.rs` propagate declared reasoning support
  and offering capabilities; `model_supports_vision` recognizes text-only
  `qwen2.5-*` / `qwen2-5-*` / `llama-3.*` families while keeping `-vl`/`omni`
  multimodal; and `session.rs::select_best_fallback_candidate` orders healthy
  capability-compatible candidates lexicographically by
  `(fits_context, non_deprioritized_provider, largest_window_if_overflow, preserves_reasoning, compiled_rank)`.

**Alternatives considered.** Weakening `reasoning::compile` globally (rejected:
violates strict golden wire contracts and `/v1/*` exact-effort semantics);
adding numeric score weights or fixed context/quality thresholds to failover
ranking (rejected: violates Standing Principle 5).

## Invariants

- One canonical request per attempt; replay uses the recorded bytes.
- Provider credentials never enter model-visible text or logs.
- A stream completion is not a durable Turn settlement; the engine owns that
  transition.
- An unknown model, route or capability refuses registration/dispatch.
- A retry never changes the owner, the conversation or the durable attempt
  identity.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-llm/Cargo.toml
cargo test --locked --offline --manifest-path packages/tofu-llm-dispatch/Cargo.toml
cargo test --locked --offline --manifest-path packages/tofu-model-routing/Cargo.toml
make test-engine
make test-contracts
```

Recorded provider/tool wire fixtures live beside their modules and under
`packages/tofu-core-rs/tests/`. Re-record an intended wire change; never teach
a normalizer a special case to keep a stale fixture green.
