# Context compaction policy
This guide owns the detailed compaction policy referenced by the
[context-engineering domain map](modules/context_engineering.md).
Automatic compaction bounds the request view without rewriting durable Turns. Working-state summaries retain known repository/root attribution for paths as rootname-relative or original absolute paths. A new task worktree is not evidence that every historical path moved. Unknown attribution stays unresolved; fresh environment mappings govern execution.
Manual compaction of an idle ordinary conversation writes a persistent summary boundary through the conversation command service, guarded against intervening Turns; a protected (coordinator or coordinated-project) conversation, and any conversation whose task is running, schedules a working-view compaction instead and keeps every canonical Turn. They share summarization and token-budget primitives, never persistence semantics.

The native working-view integration tests exercise both storage authorities.
Retry cases leave room for the production tool catalog. Explicit-compaction
cases size the old assistant history from the same retention budget used by
the resident. Window-pressure and schema-floor cases keep their own smaller
model windows.

### Unified Rust context ledger (foundation)

**Problem:** the legacy paths split large tool output at two independent
boundaries (Python `tool_result_artifacts` / `tofu-compaction` and the Rust
`ArtifactOffloadPort`), while the read path keeps a separate rolling-summary
policy. Two degradation rules and two cache layouts cannot share one byte-stable
view.

**Decision:** converge on one append-only ledger owned by `packages/tofu-db`
with four layers: system prompt, append-only archive (eras/episodes), an
anchored rule board, and the live stream (L1 skeletons plus the L0 verbatim
tail). The pure foundation now lives in
`packages/tofu-compaction/src/context_ledger/{span_ledger,l1_skeleton,reconcile_watermarks,context_compiler}.rs`;
`packages/tofu-core-rs/src/engine/seal_codec.rs` owns archive prompt assembly
and strict validation. The L1 dehydrator keeps UTF-8 boundaries, legal JSON
arguments, diagnostic windows and the exact Anthropic/Gemini reasoning
signatures. The write-time reconciler freezes tombstones once and caps the
compiled view at four cache breakpoints.

**Status (2026-12-04):** the unified ledger is now the authoritative context
path for the native engine and the SQL/native authorities.

- **Contracts:** eight owner-scoped operations are registered in
  `contracts/storage_operations_v1.json` and `contracts/tofudb_ir_v1.json`:
  `turn.ledger.append_group`, `turn.ledger.compile_view`,
  `turn.compaction.load_slice`, `turn.compaction.seal_episode`,
  `turn.compaction.seal_era`, `turn.rule_board.mutate`,
  `turn.ledger.recall_span` and `turn.frame.fold`.
- **SQL sidecar:** the eight operations now run through the shared
  `tofu-compaction::context_ledger` pure-Rust engine on both native TofuDB
  (`packages/tofu-db/src/turn/ledger_ops.rs`) and the SQL authority
  (`packages/tofu-sql-authority/src/ops/turns/ledger.rs`, supporting both
  SQLite and PostgreSQL via `storage_records` + `storage_compaction_archives`
  with binary key collation and zero schema-version bump).
  `NATIVE_ONLY_STORAGE_OPERATIONS` is now empty, giving 100% catalog parity
  across TofuDB, SQLite, and PostgreSQL.
- **Storage:** the pure context-ledger core (`span_ledger`, `l1_skeleton`,
  `reconcile_watermarks`, `context_compiler`, `fallback_seal`, and
  `ops::LedgerOp::execute_on(&mut impl LedgerStore)`) lives once in
  `packages/tofu-compaction/src/context_ledger/` and is shared by both
  `packages/tofu-db/src/turn/ledger_ops.rs` (versioned documents + inline
  span-metadata projection) and `packages/tofu-sql-authority/src/ops/turns/ledger.rs`
  (owner-prefixed `storage_records` + `storage_compaction_archives` mirrors).
  The append
  transaction derives lineage/L1 fields, writes the ledger's own inverted
  index, binds passive recall, reconciles watermarks and persists any
  synchronous deterministic archive before commit. Compilation is a pure read
  with no reverse scan; `select_query_bounds` separates `Normal` from
  `ColdHandoff`. Seals are CAS-fenced and degrade to
  `fallback_deterministic: true`. The conversation-search projection is a
  separate authority, so the append marks its existing dirty row in the same
  transaction (`search_dirty::mark`) for asynchronous reindexing; real-time
  passive recall reads the ledger's own same-transaction term index, never a
  half-committed cross-store row.
- **Engine:** `packages/tofu-core-rs/src/engine/ports.rs` exposes
  `ContextLedgerPort` / `CompactionWorkerPort`; `session.rs` appends each
  committed round, compiles the next request view and settles cold resume.
  `provider_wire.rs` passes Anthropic/Gemini reasoning signatures, never puts a
  breakpoint on an empty text block, and caps the global Anthropic
  `cache_control` count at four. Large tool outputs pass through two distinct
  bounds: ingress offload via `ArtifactOffloadPort` (`>64 KiB` saved to a
  session scratch file inspected with `read_file`, while storage-backed
  offloaders also keep their owner-scoped `tool_archive_records` row for
  `working_fact_tool_sources` quote verification and pure scratch offloaders
  write once; `read_tool_artifact` remains only as a hidden compatibility shim)
  and L0→L1 ledger dehydration (`>768 B` compacting into a head/tail stub
  inspectable via `recall_span`).
  The resident binds the ledger only for append-only Attempts;
  `regenerate` and `checkpoint_resume` rewrite or rewind the canonical Turn
  projection, so those Attempts rebuild the prompt from canonical Turns. The
  `turn.attempt.create` transaction commits that rewrite together with
  `turn::ledger_ops::reset_frame`, which retires the frame's spans, span
  metadata, term postings, episodes, eras, sub-frame receipts and archive
  mirrors and restores fresh head/meta/rule-board defaults. A crash therefore
  cannot leave a rewritten Turn beside pre-rewrite ledger spans, and the next
  ledger-bound Attempt takes the empty-ledger backfill from canonical Turns.
  Similarly, `POST /api/v4/conversations/{conv_id}/clear-session` appends a
  canonical `kind = "session_boundary"` Turn on `main` via `turn.append_settled`,
  which atomically runs `reset_frame` for frame 0 inside the same storage
  transaction (on both TofuDB and SQL authority) and forces connected SSE
  clients to re-anchor on the floor-sliced `/sync` snapshot; subsequent engine
  attempts stop history traversal at that boundary Turn and backfill only
  post-boundary context into the fresh ledger frame.
- **Host:** `packages/tofu-server/src/execution_host/compaction_worker.rs` owns the
  two-thread single-flight worker: it seals the server's `actual_seq_end`
  right edge, retries a validated `ProviderCompactionSummarizer` summary twice,
  then seals deterministically; a stale CAS is dropped. The production
  `NativeEnginePortsFactory` binds that summarizer to the task's already
  resolved provider route, so no second route authority is created.
  `StorageLedgerPort` is the engine's storage adapter.
- **Migration and sub-frames:** `turn.frame.fold(op="settle_cold_resume")`
  imports a legacy `working_facts_v1` document into the frame's `RuleBoard`
  once and anchors it; the Swarm spawn/complete/result tools call
  `turn.frame.fold(op="enter"/"fold")` so a sub-agent owns its own frame and
  folds into one parent receipt.

The legacy `continuity` / `handoff` / `receipt` schemas are deprecated for new
writes; an old snapshot is read as `EpisodeBlock #0` with
`covered_seq_range = (0, 0)`. Existing Python-only policy notes below describe
historical mechanisms and do not run in the current tree.

#### Unified ledger hardening (2026-12-07)

**Problem:** End-to-end audit of the unified ledger revealed structural defects
across prefix-cache stability, read/write amplification, multi-backend safety,
and session correctness:
1. Async `turn.compaction.seal_episode` / `turn.compaction.seal_era` mutated
   `projected_sealed_seq` / `projected_era_*` directly instead of staging in
   `latest_*`, invalidating the prompt prefix cache mid-turn; `session.rs` also
   dropped `cache_breakpoint` on `"system"` and ran `settle_cold_resume` on
   every ordinary turn with a frame-only idempotency key (breaking both L0
   cache continuity and second crash recoveries).
2. `provider_wire.rs` only applied compiler breakpoints on `Protocol::Anthropic`
   (leaving OpenAI-compatible cache-honoring routes such as GLM-5/Qwen/DeepSeek
   with zero breakpoints), ignored `extended_cache_ttl` on stable prefix layers,
   unconditionally stripped `tools` markers even under Anthropic's 4-block cap,
   and triggered `canonical::build_body`'s sidecar refusal when replaying
   OpenAI/DeepSeek `reasoning_content` or decoding `redacted_thinking`.
3. `CompileView`, `LoadSlice(EpisodeSpans)`, and `mirror_episode_archive` read
   full `SPAN_NAMESPACE` blobs even for L1/Tombstone/MicroReceipt spans;
   conversation purge used the wrong physical namespace/composite key (leaking
   all ledger rows); `has_subframe_receipt` scanned every `SpanMeta` row;
   `EPISODE_TERM_NAMESPACE` was write-only dead state; `tokenize` starved CJK
   bigrams under 24 ASCII words without stopword filtering; passive recall
   scanned ascending (missing recent hits past 200 older rows); `TurnLedger`
   was excluded from `compile_parallel_transaction`; and `append_spans` marked
   `CONVERSATION_SEARCH_DIRTY_NAMESPACE` on every tool round even though search
   indexes turns/archives, not raw ledger spans.
4. `NativeEnginePortsFactory` attached the TofuDB-only ledger on SQLite (crashing
   with `database_unsupported`), spawned two OS threads per task with a blocking
   `Drop`, discarded follow-up `soft_seal_ticket`/`era_rollup_ticket` chains,
   did not pass `frame_id` to `ProductionToolPort`, ignored system/tool overhead
   and shipped policy presets, ran L2/L3 JSON sealing on the main reasoning
   model with thinking enabled and unmetered usage, and `tofu-engine serve`
   left `ledger: None`. Meanwhile `session.rs` dropped mid-turn steers,
   intent-stall nudges, multimodal attachments, and historical turns on ledger
   bootstrap, and folded `SubFrameReceipt` out of chronological order during
   tool execution.

**Decision:**
- **Dual-pointer prefix-cache stability:** `SealEpisode` and `SealEra` advance
  only `latest_*`; `projected_*` adopts staged archives atomically on
  high-water sweeps, the 85% hard watermark, or genuine cold-resume recovery
  (`cold_resume: true`, idempotency key scoped by `attempt_id`). `session.rs`
  preserves `system` `cache_breakpoint`; `route.rs` and `provider_wire.rs` emit
  breakpoints for all `honors_cache_markers` routes (hoisting OpenAI `role: tool`
  markers to the preceding non-tool message), honor `extended_cache_ttl` (`ttl:
  "1h"` on stable prefix layers, `"ephemeral"` on the rolling tail), retain
  `tools` `cache_control` under Anthropic's 4-block limit (trimming `tools`
  first only when `total > 4` and `system` already covers `tools + system`),
  and route engine calls through `canonical::build_body_for_engine` with
  `redacted_thinking` allowed in `stream_decode`.
- **L1 compilation and storage hygiene.** `SpanMeta` embeds a `SpanL1Preview`
  when it fits within `MAX_ENTITY_INLINE_VALUE_BYTES / 2`. `CompileView` and
  `LoadSlice(EpisodeSpans)` scan each contiguous run of required raw spans
  once, skipping intervening tool logs covered by inline receipts. A lone
  required span uses a point read. Missing previews and current-turn reasoning
  signatures still trigger full reads when needed. Episode seals read active
  span metadata once per transaction. Validation starts after the last staged
  seal, reconciliation includes all groups after the projected boundary, and
  the archive mirror uses only the covered rows, including their inline
  previews when available. Synchronous seals reuse the same rows.
  Reconciliation borrows the sequence-ordered groups and their lineage keys.
  Advancing a seal moves the start of the active slice without copying span
  headers or paths. Cold resume uses the pre-resume projection boundary so
  staged groups still participate in tombstone selection.
  Era rollups and incremental archive snapshots read each episode interval
  in one ordered scan scoped to the frame. A single episode uses a point
  read. Slices skip gaps, while an era seal rejects the first missing or
  unsealed episode before decoding later rows. Conversation purge uses
  `ledger_ops::record_prefix_range` across all `CONVERSATION_SCOPED_NAMESPACES`
  (including the new O(1) `SUBFRAME_RECEIPT_NAMESPACE` point index). Dead
  `EPISODE_TERM_NAMESPACE` writes and per-append `CONVERSATION_SEARCH_DIRTY`
  marks are removed. The passive recall index reads span text, tool names and
  L1 arguments as separate borrowed fields. It filters stopwords and shares
  unused slots between ASCII identifiers and non-ASCII bigrams. Once both
  shares are full, later text cannot change the selected terms and is skipped.
  Passive recall accepts only groups strictly before the L0 boundary.
  While L0 still starts at the first group, recall skips term lookups and
  raw span reads, even for forced stubs. New spans remain indexed for
  newest-first recall via `entity_scan_reverse` once the boundary advances.
  `SOFT_SEAL_MIN_GROUPS` is gated on
  `unsealed_tokens >= FALLBACK_EPISODE_ESTIMATE_TOKENS`; and
  `TransactionIrStep::TurnLedger` executes on the optimistic parallel lane.
- **Single-authority runtime & process-wide pool:** `StorageLedgerPort` and
  `ResidentCompactionWorker` live once in
  `packages/tofu-core-rs/src/engine/ledger_runtime.rs` (re-exported by
  `tofu-server/src/execution_host/compaction_worker`) and are wired into both
  `NativeEnginePortsFactory` and `tofu-engine serve` for every storage backend
  (TofuDB, SQLite, and PostgreSQL). One lazily initialized 2-thread
  pool per process serves all tasks via non-blocking `ScopedCompactionHandle`s,
  chains follow-up `soft_seal_ticket`/`era_rollup_ticket` responses, routes
  summarization to the owner's declared `"cheap"` model tier (or fallback route)
  with `reasoning: None` and usage metering, selects the four shipped presets
  via `LedgerStorageConfig::select`, passes `with_frame_id`, advertises
  `recall_span`/`rule_board` to DAG workers, preserves steers/nudges/media/history
  across ledger compilation, and defers `SubFrameReceipt` folds until after the
  tool batch appends.

**Alternatives rejected:** adding a separate read-time cache layer or tuning
knobs (violates write/read separation and Design Principle 5), keeping two
independent compaction workers in `tofu-server/src/execution_host/` and `tofu-core-rs`
(violates Design Principle 4), or duplicating the 3,500-line context-ledger state
machine inside `tofu-sql-authority` instead of extracting a shared
`tofu-compaction::context_ledger` core parameterized over `LedgerStore`.

#### Ledger-internal compaction markers, synthetic archive ids & unmeasured counts (2026-12-21)

**Problem:** `ledger_sync_fallback` and `context_overflow_ledger` emitted `compaction` / `compaction_done` facts with missing required contract fields, and their ad-hoc ids (`ledger-sync:...`, `ledger-overflow:...`) were exposed by Turn/activity UI as openable snapshot archives even though no persisted archive exists (clicking requested `/compactions/{archiveId}` and 404ed). `snapshotKind: pre_compaction_transcript` claimed a stored snapshot that was never written, and the sync-fallback path reported unmeasured zero counts under `tokenCountKind: estimated` with `reductionPct: 0.0` and `status: completed`.

**Decision:**
- Both ledger-internal paths emit `archiveId` with the single synthetic prefix `ledger-synthetic:` (`ledger-synthetic:<convId>:sync:<token>` / `ledger-synthetic:<convId>:overflow:<round>:<attempt>`). These are event correlation keys only: they are never listed by the compaction archive endpoints, and the contract/type docs define them as non-openable. Legacy `ledger-sync:` / `ledger-overflow:` and the historical failure bridges (`summary-failed:`, `summary-declined:`, `summary-aborted:`, `summary-cancelled:`, `summary-rejected:`, `failed:`) remain filtered.
- `snapshotKind` is truthful: persisted archives use `pre_compaction_transcript`; ledger-internal markers use `none` because no transcript snapshot is stored.
- The sync-fallback marker has no measured before/after counts: all four count fields remain schema-required `0`, but `tokenCountKind` is `synthetic_zero` (never `estimated`), `reductionPct` `0.0` is documented as an unmeasured placeholder, and receipt `status` is `fallback` instead of `completed`. Overflow-ledger healing still measures the compiled working view, so it keeps `tokenCountKind: estimated` and its real counts/reduction; only its archive id/snapshot kind are synthetic.
- Shared Rust classification lives in `tofu-contracts::compaction_archive` and is applied by activity-timeline normalization, Turn compaction normalization, and `tofu-sql-authority` read normalization; the frontend uses `isSyntheticCompactionArchiveId` in its activity, inline, and Turn-context-rail renderers and never renders an `open-compaction` action (or unmeasured zero token flow) for a synthetic marker. Interactive/consumers cannot request a 404 snapshot.

**Alternatives rejected:** persisting a real archive snapshot for ledger sync fallback (duplicates the unified ledger and invents compaction semantics for a sync seal); keeping per-path ad-hoc prefixes (reintroduces unclassified ids); rendering `0 → 0` as estimated savings (misleading zero metrics); accepting a narrow frontend-only fix (stored projections and other clients would still expose the dead archive id).

#### Gemini `thought_signature` preservation & schema-preserving L1 tool-argument compaction (2026-12-23)

**Problem:** After cold-resume (`settle_cold_resume`) or multi-turn L1 degradation, `context_compiler` and `SpanMeta::to_inline_span_record` dropped `reasoning_blocks` on all `L1Stub` assistant spans with `seq_no <= last_user_wire_seq`, and `checkpoint::message_json` omitted `reasoning_blocks` even though `recovery::parse_checkpoint_messages` already parsed them. Without the real `thought_signature`, `canonical::inject_gemini_thought_signatures` fell back to `"skip_thought_signature_validator"`, which caused `gemini-4-neon` over OpenAI-compat routes to suppress internal thinking to 0 tokens on every resumed round until older turns were archived. Compounding this, `l1_skeleton::compact_tool_arguments_json` fabricated non-schema pseudo-keys (`_l1_omitted_bytes`, `_recall_hint`, `_l1_truncated_raw_args`) whenever compacted tool arguments exceeded 1536 bytes, causing few-shot mimicry where models copied those fake keys into subsequent `edit_file` calls.

**Decision:**
- **Signature-only retention across L1/ColdHandoff/checkpoints:** `span_ledger::strip_to_tool_call_signature` extracts opaque Gemini tool-call continuation signatures (`provider_hint` of `"gemini"` or `"tool-call-extra:*"`) with `text: None` so bulky thinking prose stays stripped while real signatures survive `L1Stub`, `ColdHandoff`, and `settle_cold_resume`. `SpanL1Preview` embeds compact `tool_call_signatures` inline (preserving zero-blob-read L1 compilation) while `SpanMeta::has_tool_call_signatures` falls back to loading full span blobs for oversized or legacy persisted assistant tool-call spans. `checkpoint::message_json` persists non-empty `reasoning_blocks`, and `provider_wire::reasoning_from_finished_message` tags native `Protocol::Gemini` signatures with `"gemini"` and retains per-call `tool-call-extra:<id>` even when a lone extra rides on a non-first call.
- **Schema-preserving L1 tool-argument compaction:** `l1_skeleton::compact_tool_arguments_json` never invents synthetic parameter names (`_l1_omitted_bytes`, `_recall_hint`, `_l1_truncated_raw_args`). When recursive compaction exceeds 1536 bytes, strict compaction retains preserved location keys plus as many original schema keys as fit with compact type-preserving value placeholders carrying `recall_span` provenance; malformed non-JSON historical args collapse to `{}`. `tool_repair::parse_and_repair_tool_arguments_for_finish` refuses any call that echoes legacy L1 stub keys or standalone omission placeholders before tool entry.

**Alternatives rejected:** keeping full thinking prose on all historical L1 spans (bloats context and invalidates L1 token savings); special-casing `gemini-4-neon` in `settle_cold_resume` to skip L1 settling (breaks crash recovery and KV prefix discipline); letting legacy `_l1_omitted_bytes` failures fall through to generic missing-required errors (leaves models repeating the same stub keys).

#### Input-cliff budget alignment, health-aware cheap compaction & restart-resume tool hygiene (2026-12-24)

**Problem:** Forensic audit of long `gpt-6.3-astra` sessions revealed four compounding efficiency and correctness defects:
1. `LedgerStorageConfig::select_with_pricing_cliff` clamped the total context window to the input-only pricing cliff (`272,000` tokens) *before* subtracting `max_output_tokens` (`128,000`), crushing `b_hist_tokens` to ~127K and the L0 high watermark to ~76K—triggering premature mid-turn compactions that broke KV prefix caching every ~40K tokens even though `AdmissionBudget::resolve_with_pricing_cliff` already intersects `window - max_output_tokens` with the input cliff independently.
2. `resolve_cheap_compaction_routes_vs_main` required an explicit `"cheap"` capability tag and treated subscription `$0` `actual_pricing` as `main_weighted_floor = 0.0`, skipping strictly cheaper verified models (and ignoring `ProviderCircuitBreaker` open circuits); when fallback landed on the main reasoning model (`gpt-6.3-astra`), `LazyCompactionSummarizer` and `LazyScheduledCompactionProvider` left `reasoning: None` (inheriting always-on default/high reasoning) and uncapped fallback `max_tokens`.
3. Planned restart-resume (`dispatch_or_reconcile_restart_successor` / `dispatch_supply_recovery_successor`) persisted engine-mutated `attempt_config` carrying synthesized `"tools"` and `"_tool_wire_catalog"`, causing resumed attempts to misclassify themselves as `caller_supplied_tools = true`, drop `executable_catalog`, and fall back to unfiltered `all_tool_specifications()` (hiding dynamic deliverable tools while exposing Coordinator/Worker tools to ordinary chats).
4. Workspace-bound `InteractiveWeb` chats deferred `spawn_agents` behind `search_tools` (and split `spawn_agents`/`manage_agents` out of the `"swarm"` namespace) and suppressed deliverable tools (`inspect_image`, `publish_response_asset`, `paper_figure`) whenever a project workspace was attached.

**Decision:**
- **Input-cliff budget intersection (`packages/tofu-core-rs/src/engine/ledger_runtime.rs`)**: `LedgerStorageConfig::select_with_pricing_cliff` computes `physical_input_window = window.saturating_sub(max_output_tokens.min(window / 2))` first and then intersects `min(physical_input_window, pricing_cliff)`, raising `gpt-6.3-astra` `b_hist_tokens` from ~127K to ~255K while remaining strictly below the 272K 2× input pricing cliff.
- **Health-aware cheap compaction & minimal reasoning (`packages/tofu-core-rs/src/engine/provider_routing.rs`, `packages/tofu-core-rs/src/engine/serve/bootstrap_turn.rs`, `packages/tofu-core-rs/src/engine/serve/execute_job.rs`)**: `resolve_cheap_compaction_routes_vs_main_with_health` resolves `main_weighted_floor` from positive `actual_pricing` or `list_pricing`/`lookup_model_pricing` (so `$0` subscription overrides still know the main model's market tier), prioritizes explicit `"cheap"` offerings (`rank 0`), falls back to strictly cheaper verified healthy offerings (`rank 1`) while skipping `CircuitState::Open` endpoints, rewrites `request.model` when scheduled compaction selects a cheaper model, caps fallback `max_tokens` at the existing 2048 summary limit, and passes `compaction_reasoning_for_targets` (`thinking_enabled: false` when `can_disable == true`, `thinking_depth: "low"` when always-on).
- **Restart-resume config hygiene & role-safe fallback (`packages/tofu-core-rs/src/engine/serve/execute_job.rs`, `packages/tofu-core-rs/src/engine/serve/bootstrap_turn.rs`, `packages/tofu-core-rs/src/engine/tools/mod.rs`)**: Capture pristine `successor_source_config` before inserting engine-synthesized tool catalogs, strip engine tool-surface keys in `sanitize_successor_config` (self-healing previously persisted restart configs while preserving genuine caller-supplied `"tools"`), and filter `effective_search_catalog()` fallback by `SessionRole` so Coordinator/Router/Worker tools never leak into `SessionRole::Unspecified`.
- **InteractiveWeb sub-agent & deliverable visibility (`packages/tofu-core-rs/src/engine/tools/surface.rs`)**: Keep `spawn_agents` eager in Round-0 admitted coding chats, group `spawn_agents`/`manage_agents`/`get_agent_result` under namespace `"swarm"`, and keep deliverable tools deferred-discoverable in `InteractiveWeb` workspaces (plus deferred `inspect_image` in headless workspaces) with zero Round-0 byte growth for deliverables.

**Alternatives rejected:** raising compaction watermarks via arbitrary tuning constants (violates Design Principle 5); removing `thinkingDepth: "max"` from user turns (explicitly out of policy—only background compaction minimizes reasoning); eagerly injecting deliverable schemas into Round-0 coding prompts (bloats Round-0 wire bytes unnecessarily when deferred discovery suffices).

#### Subscription pricing normalization, multi-candidate cheap failover & always-on reasoning headroom (2026-12-25)

**Problem:** 24-hour live telemetry on `gpt-6.3-astra` revealed four remaining compaction failover and truncation failures:
1. Paid subscription offerings (e.g. `gpt-6.3-astra@oauth_codex`) record `actual_pricing: {input: 0, output: 0}`. In `resolve_cheap_compaction_routes_vs_main_with_health`, `weighted_price` returned `$0` for candidates while `main_weighted_floor` skipped `$0` to recover market pricing (`$12.80/M`), and the candidate loop did not exclude `main_model_id`—causing `gpt-6.3-astra@oauth_codex` (highest AA score, `$0 < $12.80`) to rank #1 and compact itself (`$0.20-$0.30`, `70-103s` per episode).
2. Compaction summarizers (`packages/tofu-core-rs/src/engine/serve/bootstrap_turn.rs`, `packages/tofu-core-rs/src/engine/serve/execute_job.rs`, `packages/tofu-server/src/execution_host/storage/compaction_summarizer.rs`) resolved only one cheap model, placed `self.model` (`gpt-6.3-astra`) ahead of other healthy cheaper fallbacks, derived reasoning statically from `targets[0]` (or left `reasoning: None` in `compaction_summarizer.rs`), and retried dead local endpoints (`max_retries_per_endpoint: 1`).
3. Always-on reasoning flash endpoints (`can_disable == false`, e.g. `deepseek-v4.1-flash@opencode_go`) count thinking tokens and visible JSON output against the same `max_tokens` ceiling; clamping `route.max_output_tokens` to `2048` truncated 88% of `deepseek-v4.1-flash@opencode_go` episode seals mid-JSON, wasting double retries before deterministic fallback.
4. Multi-source sibling failover on HTTP `401`/`403`/`404`/geo-block in `packages/tofu-core-rs/src/engine/provider_wire/resilient_provider.rs` only skipped the failing endpoint within a single call without recording a circuit-breaker failure, so chronically forbidden siblings (`bailian_token_plan` HTTP 403) were re-probed on every compaction call.

**Decision:**
- **Subscription pricing normalization & self-exclusion (`packages/tofu-core-rs/src/engine/provider_routing.rs`)**: `weighted_price` prefers positive `actual_pricing`, explicit free tiers (`free_tier`/`service_tier == "free"`), then positive `list_pricing` / `lookup_model_pricing`, falling back to `$0` only when no positive market tier exists. Candidate discovery explicitly excludes `main_model_id` (and suffix aliases), and new `resolve_cheap_compaction_candidates_vs_main_with_health` returns all healthy strictly-cheaper models in Pareto-value order (deduplicated by `model_id` with distinct healthy routes merged).
- **Per-target minimal compaction reasoning & always-on output headroom (`packages/tofu-core-rs/src/engine/ledger_runtime.rs`)**: `compaction_minimal_reasoning()` emits `{"thinking_depth": "off"}`, which `ResilientStreamingProvider::prepare_for_target` adapts independently per concrete endpoint via `reasoning::adapt_request_for_profile` (disabling thinking on toggleable models, resolving `off -> lowest` on always-on models, degrading cleanly on undocumented/unprofiled routes). `compaction_target_max_tokens` preserves `route.max_output_tokens` on always-on reasoning targets (`support == "supported" && can_disable != true`) while keeping the 2,048 bound on non-reasoning and thinking-disabled targets.
- **Cheap-first multi-candidate failover & zero-retry dead-endpoint advancement (`bootstrap_turn.rs`, `execute_job.rs`, `compaction_summarizer.rs`, `resilient_provider.rs`)**: All three compaction summarizer builders walk every ranked healthy cheap model first (keeping `self.model` strictly last unless no strictly cheaper model exists and `self.model` itself is healthy), set `max_retries_per_endpoint: 0` so dead endpoints record circuit failure and advance immediately, and `resilient_provider.rs` records circuit-breaker failures when failing over across sibling endpoints on `401`/`403`/`404`/geo-block.

**Alternatives rejected:** adding an arbitrary higher hardcoded `max_tokens` knob such as `4096` or `8192` for always-on reasoning compaction (violates Design Principle 5; preserving the model's declared `max_output_tokens` removes the harmful cap without introducing a tuning constant); adding a hardcoded list of paid subscription provider IDs to `weighted_price` (brittle and redundant when positive `list_pricing` / `lookup_model_pricing` classifies every priced model uniformly).

#### KV-cache-optimal sweep decoupling, summarizer cap/profile enforcement, write-amplification removal & PTC/rule_board hygiene (2026-12-26)

**Problem:** Production telemetry across 63,675 `chat_turn` and 8,889 `compaction` calls (2026-12-22–26) plus storage profiling of `tofu-db` revealed five structural gaps weakening cost, latency, and storage efficiency:
1. **Compaction summarizer truncation & ignored `max_tokens` caps:**
   - All three compaction route builders (`packages/tofu-core-rs/src/engine/serve/bootstrap_turn.rs`, `packages/tofu-core-rs/src/engine/serve/execute_job.rs`, `packages/tofu-server/src/execution_host/storage/compaction_summarizer.rs`) passed `compaction_target_max_tokens(...)` into `WireEndpointTarget::from_resolved(route, cap)`, which uses `resolved.max_output_tokens.unwrap_or(default_max_tokens)` and silently ignored `cap` whenever `max_output_tokens` was declared.
   - `packages/tofu-model-routing/src/auto_discovery.rs` gated curated offering `inference_profile` assignment behind `if !is_ready` and never backfilled missing provider-specific offering profiles onto existing offerings, while `packages/tofu-front-rs/host/src/routes/providers_ext/templates.rs` omitted `inference_profile` / `max_output_tokens` during template instantiation. Consequently, `deepseek-v4.1-flash-1214@opencode_go` (bound to wire `deepseek-v4.1-flash`) inherited official DeepSeek's `can_disable: true, wire_format: "thinking_type"` instead of `opencode_go`'s always-on `reasoning_effort` profile, clamping `max_tokens` to `2048` and truncating 81% of Episode JSONs mid-stream.
2. **Coupled L0 cooling & Layer-2/3 archive adoption busted KV prefixes on every sweep:**
   - `reconcile_watermarks_on_commit` (`packages/tofu-compaction/src/context_ledger/reconcile_watermarks.rs`) ran `sweep = initial_l0 > b_l0_high || (initial_l1 > b_l1_cap && has_staged)` as a single branch, mutating Layer 2 (`projected_*`), Layer 3 (`anchored_rules_snapshot`), and retroactive `< old_l0_start` tombstones on every L0 high-water sweep even when L1 remained well under `b_l1_cap`. On high cache-discount models (e.g. `gpt-6.3-astra` at 20× cache discount), rewriting Layer 2 every ~22 rounds invalidated ~80K cached tokens (dropping cache hit rate to ~12%) and caused a net negative cost per sweep.
3. **Storage write amplification across ledger terms, archive mirrors, and ingress offloads:**
   - `append_spans` (`packages/tofu-compaction/src/context_ledger/ops.rs`) unconditionally wrote up to 24 `SPAN_TERM_NAMESPACE` rows per span even when `policy.enable_passive_recall == false` (`POLICY_SUBAGENT_SWARM`, ~88% of production rounds).
   - `mirror_episode_archive` duplicated up to 256 L1 messages into `COMPACTION_ARCHIVE_MESSAGES_NAMESPACE` on every Episode seal (bloating a single Coordinator to 91.5 MB of redundant archive mirrors—2× its canonical turns) while both `packages/tofu-db/src/turn/ledger_ops.rs` and `packages/tofu-sql-authority/src/ops/turns/ledger.rs` hardcoded `tokens_before: 0, msgs_before: 0, msgs_after: 0`.
   - `maybe_offload_large_tool_result` (`packages/tofu-core-rs/src/engine/context.rs`) called both `offload_to_scratch_file` and `offload_tool_result` unconditionally, causing `ScratchArtifactOffloader` to write the exact same `>64 KiB` scratch file to disk twice.
4. **PTC `execute` blind spots in L1 lineage and deterministic fallback digests:**
   - `derive_lineage_key` returned `LineageKey::None` for all `execute` / `execute_tools` calls, and `fallback_seal::extract_tool_call_brief` recorded bare `execute` without inspecting `calls[]` or `code` `tools.*` invocations, while non-meta `<disclosed_tools>` and `[Mid-reply context injection (nonhuman...` wrappers polluted fallback Episode/Era digests.
5. **`recall_span` PTC parse failures & `rule_board` CJK truncation / stub poisoning:**
   - `recall_span`'s tool schema did not state that it returns plain-text paginated output (not JSON), prompting PTC scripts to call `JSON.parse()` and fail.
   - `turn.rule_board.mutate`, `migrate_working_facts_into_rules`, and `tool_rule_board_with_workspace` clipped values at 256 bytes (~85 Chinese characters, chopping standing rules mid-sentence despite `tofu-memory`'s `MAX_RULE_VALUE_CHARS = 512`) and did not refuse values containing compacted L1 stub markers.

**Decision:**
- **Exact compaction `max_tokens` & curated offering profile reconciliation:** Added `WireEndpointTarget::from_resolved_for_compaction` (`packages/tofu-core-rs/src/engine/provider_wire/circuit_breaker.rs`) so all three compaction summarizer builders enforce `compaction_target_max_tokens` verbatim. Removed the `!is_ready` guard in `auto_discovery.rs`, reconciled curated provider `inference_profile` overrides onto existing offerings by both `(creator_id, model_id)` and deployment `wire_model_id` (upgrading missing or model-default-only offering profiles while preserving custom user edits), cleared stale `disabled_effort` when an offering overrides `can_disable` to `false` in `packages/tofu-model-routing/src/inference.rs`, and copied `inference_profile` / `max_output_tokens` during provider template instantiation (`templates.rs`).
- **Decoupled KV-cache-optimal L0 cooling (`packages/tofu-compaction/src/context_ledger/reconcile_watermarks.rs`):** Separated Step 2 into (2a) **L0 cooling** (`initial_l0 > b_l0_high`), which shrinks L0 to `b_l0_low` and freezes tombstones strictly inside the newly-cooled band `[old_l0_start, saved_l0_start_group)` via `freeze_tombstones_in_range`—keeping Layer 1 (System), Layer 2 (Archive), Layer 3 (Rules), and all pre-existing L1 (`< old_l0_start`) byte-immutable and KV-cache hot—and (2b) **batched archive adoption** (`(post_cool_l1 > b_l1_cap && has_staged) || archive_over_cap`), which atomically adopts staged episodes/eras, anchors `rule_board`, evicts excess eras (whenever `active_eras > MAX_ACTIVE_ERAS` or `era_tokens > b_archive_cap`), and freezes full-L1 tombstones in one prefix rebuild. Zero new tuning hyperparameters are introduced.
- **Storage write-amplification removal (`ops.rs`, `mod.rs`, `tofu-db/src/turn/ledger_ops.rs`, `tofu-sql-authority/src/ops/turns/ledger.rs`, `tofu-core-rs/src/engine/context.rs`):**
  - Gate `index_span_terms` on `policy.enable_passive_recall && policy.passive_recall_max_bytes > 0`.
  - Align `mirror_episode_archive` with automatic compaction's 2026-12-08 lean-archive contract: emit `messages_json: []` (zero `SPAN_NAMESPACE` reads) and propagate truthful `tokens_before`, `msgs_before`, and `msgs_after: 1` across `LegacyArchiveMirror`, `tofu-db`, and `tofu-sql-authority` (maintaining 100% TofuDB/SQLite/PostgreSQL parity).
  - In `maybe_offload_large_tool_result`, add `ArtifactOffloadPort::needs_durable_archive_when_scratch_saved` (default `true` for `StorageArtifactOffloader` to preserve tamper-proof `working_fact_tool_sources` quote verification; `false` on `ScratchArtifactOffloader` to eliminate double scratch-file writes).
- **PTC `execute` visibility (`l1_skeleton.rs`, `fallback_seal.rs`):** Unwrap single-call `execute` / `execute_tools` `calls[]` in `derive_lineage_key`; expand `calls[]` (up to 3 distinct inner briefs) and `code`/`program` `tools.(invoke|call|plan|result)(...)` names in `extract_tool_call_brief`; skip non-meta `<disclosed_tools>` / `[Mid-reply context injection (nonhuman` boilerplate user spans in deterministic Episode synthesis.
- **`recall_span` & `rule_board` contracts (`l1_skeleton.rs`, `ops.rs`, `storage_tools.rs`, `tool_specifications.json`):** Document `recall_span`'s plain-text paginated return format in its tool schema; add shared `contains_ledger_stub_artifact` refusal to `turn.rule_board.mutate`, `migrate_working_facts_into_rules`, and `tool_rule_board_with_workspace`; align the `rule_board` value bound to `RULE_BOARD_MAX_VALUE_CHARS = 512` characters (matching `tofu-memory`'s `MAX_RULE_VALUE_CHARS`).

**Alternatives rejected:** adding an arbitrary cooldown counter or cache-hit-ratio knob to delay archive adoption (violates Design Principle 5; decoupling L0 high-water cooling from L1-cap archive adoption achieves prefix-batching purely from existing watermarks); duplicating a second dated-alias recipe entry in `opencode_go.json` for `deepseek-v4.1-flash-1214` (fragile per-alias maintenance and risks duplicate wire deployments; reconciling curated offering profiles by deployment `wire_model_id` fixes every dated alias systematically); keeping 256-message copies in `mirror_episode_archive` for search (canonical Turns already own conversation search, and automatic compaction already uses `messages: []`).

#### Compaction snapshot retirement and Cold-Horizon span reclamation (2026-12-08)

**Problem:** Automatic working-view compaction previously copied the entire
pre-compaction message array into `COMPACTION_ARCHIVE_MESSAGES_NAMESPACE` even
though canonical Turns and the context ledger already own full history, and
retired/superseded compaction archives kept their `post_messages` snapshots
indefinitely (e.g. 44 archives consuming 62.44 MB on a single long-lived
Coordinator). Likewise, once old L3 eras slid past the Cold Horizon
(`FrameMeta::evicted_seq_upto`), their heavy `ToolResult` and `Assistant` raw
blobs in `SPAN_NAMESPACE` stayed allocated forever even though `SpanMeta`
already embeds an inline `SpanL1Preview`.

**Decision:**
- **Auto-compaction omits redundant raw transcript copies:** `engine/context.rs`
  and `engine/storage_v2/binding.rs` pass an empty `messages: []` array with
  explicit `msgs_before` and `tokens_before` counts for automatic compaction
  archives; manual compaction (`manual_compaction.rs`) keeps its explicit
  pre-compaction snapshot contract.
- **Automatic retired-checkpoint reclamation:** `compaction_archive::update_summary`
  reclaims `COMPACTION_ARCHIVE_MESSAGES_NAMESPACE` (to `[]`, `payload_size = 2`)
  and deletes `COMPACTION_ARCHIVE_POST_MESSAGES_NAMESPACE` whenever a receipt
  transitions to `status: "retired"`, while preserving summaries, receipts, and
  counts verbatim.
- **Cold-Horizon raw blob reclamation:** `FrameMeta::reclaimed_blob_seq_upto`
  tracks O(Δ) deletion of `SPAN_NAMESPACE` raw blobs for `ToolResult` and
  `Assistant` spans with inline `l1_preview` once their `seq_no <= evicted_seq_upto`
  (preserving `User` prompts, `SubFrameReceipt`, `SpanMeta`, Episodes, and Eras).
  `turn.ledger.recall_span` transparently falls back to `SpanMeta::to_recalled_l1_span_record`
  with `"reclaimed_cold_horizon": true` when recalling a reclaimed cold range.
- **Historical backfill:** `tofu-db slim-storage` (`AuthorityDatabase::slim_conversation_storage`)
  reclaims legacy archive snapshots and already-evicted cold-horizon span blobs
  idempotently while keeping the latest active completed archive's `post_messages`.

**Alternatives rejected:** adding a retention-days/max-archive-count knob
(violates Design Principle 5); deleting compaction summaries or receipts (breaks
compaction auditability and UI timelines); reclaiming `User` spans (user intent
remains verbatim across all horizons).


**Alternatives rejected:** keep two offload thresholds (cache and diagnostic
behavior diverge), compile from a moving summary at read time (write/read
separation lost), or let the background summarizer mutate the rule board
(user-authored standing rules would be rewritten by a model).

#### Ledger rewind on canonical Turn rewrite (2026-12-08)

**Problem:** `regenerate` and `checkpoint_resume` rebuild the prompt from
canonical Turns and therefore skip the ledger for that Attempt, but the ledger
stayed append-only: its frame still held the pre-rewrite spans. The next
ordinary (ledger-bound) Turn found a non-empty frame and appended only the new
trailing user message, so the provider request replayed the replaced input,
the discarded reply, stale search postings and frozen rules. There was no
rewind path, and a crash between the canonical rewrite and any later cleanup
would have preserved the stale frame silently.

**Decision:** the host `turn.attempt.create` transaction that commits a
`regenerate`/`checkpoint_resume` projection rewrite calls
`turn::ledger_ops::reset_frame` before commit. Reset retires the frame-prefix
ranges of `turn.ledger.span.v1`, `span_meta.v1`, `span_term.v1`, `episode.v1`,
`era.v1`, `episode_term.v1` (legacy) and `subframe_receipt.v1`, overwrites
`frame_head.v1`/`frame_meta.v1` with fresh defaults (a child frame keeps its
`parent_frame` link), deletes the `rule_board.v1` document, and deletes the frame's
`ledger-ep-*` compatibility archive mirrors. It is idempotent, and because the
canonical rewrite, ledger retirement and turn/attempt documents commit in one
authority transaction, either both survive a crash or neither does. The frame
is then logically empty, so the next ledger-bound Attempt uses the existing
`ledger_empty` backfill from canonical Turns. Compile, recall and passive
search stay pure reads with no epoch/tombstone filter: retired rows are
unreadable and their seq numbers can be reused safely. Child frames are
independent transcripts and are not cleared; only the parent's receipt span and
receipt index disappear, so a later fold can record a new receipt.

**Alternatives rejected:** resetting in the resident before the rewrite
Attempt runs (leaves a crash window where the committed canonical rewrite
survives without the reset, and the resident's rewrite Attempt is precisely the
one that does not touch the ledger); appending tombstone spans or a frame epoch
(all readers would need a new filter and old rows would still consume space);
retaining the rule board or archive mirrors (derived from the discarded epoch,
would resurface through the layered view or search); recursively clearing child
frames (they are independently addressable evidence, not part of the parent's
compiled view).

#### Complete L1 lineage tombstoning, `max_bytes` slice guard & backfill recovery (2026-12-13)

**Problem:** Three gaps weakened L1 superseding and epoch hygiene:
1. `packages/tofu-compaction/src/context_ledger/l1_skeleton.rs` omitted `"max_bytes"` / `"maxBytes"` from `SLICE_KEYS`, allowing bounded byte-preview reads to tombstone full-file reads; `derive_lineage_key` also returned `LineageKey::None` for VCS/status polling tools (`git_status`, `git_diff`, `todo_list`, `topology_board`, `get_project_workers`, `get_conversation_status`, `get_agent_result`, `poll`) and did not align `edit_file` / `write_file` onto `file:{path}`, leaving pre-edit reads un-tombstoned.
2. During empty-ledger bootstrap backfill from canonical history in `packages/tofu-core-rs/src/engine/session.rs`, `ledger_span` only checked current-attempt tool records, emitting empty `tool_name` (and omitting `tool_arguments_json`) for historical `Role::Tool` spans.
3. Fresh-unchanged `read_file` deduplication requires exact invalidation whenever compaction removes prior file bodies from the active prompt context.

**Decision:**
- `SLICE_KEYS` now includes `"max_bytes"` and `"maxBytes"`; `derive_lineage_key` assigns deterministic canonical keys for `git_status`, full `git_diff`, `todo_list`, `topology_board`, `get_project_workers`, `get_conversation_status`, `get_agent_result`, and `poll`, and maps single-path `edit_file` / `write_file` onto `LineageKey::FileFullRead(path)` so subsequent edits immediately tombstone stale pre-edit reads.
- `session.rs::ledger_span` falls back to scanning prior `Role::Assistant` `tool_calls` in `self.history` when `tool_call_meta` lacks the historical `tool_call_id`, populating both `tool_name` and `tool_arguments_json` for lineage derivation during backfill.
- `session.rs` invokes `ToolPort::on_context_compacted()` on every compaction event (pre-round budget enforcement, overflow healing, and synchronous ledger fallback), advancing `ProductionToolPort`'s `compaction_epoch` so subsequent `read_file` calls deliver fresh content rather than referencing compacted calls.

**Alternatives rejected:** Matching historical tool calls by heuristic text scanning or time-based dedup TTLs (non-deterministic and violates AGENTS.md Principle 5).

#### Failed tool evidence in deterministic episode seals

A prefix of a long tool receipt mostly identifies the invocation. Including
its sequence in the deduplication key lets retries consume every open thread,
while clipping plain results before comparison can hide conflicting outcomes.

Both the emergency seal and a failed asynchronous summary use
[the same synthesizer](../packages/tofu-compaction/src/context_ledger/fallback_seal.rs).
The [L1 writer](../packages/tofu-compaction/src/context_ledger/l1_skeleton.rs)
reads the head and tail from opposite ends of the log. It divides overlapping
windows for failed tools and keeps terminal line suffixes within the existing
byte limits. A single forward pass merges diagnostic windows in source order.
Tracebacks that share a frame share its conclusion, avoiding a suffix scan per
header. The pass stops when a diagnostic line is clipped or exactly fills
the byte budget, including its newline. The tail remains independent.
Gap markers count toward the same byte budget and are omitted when no part
of the next numbered line fits.
The reader also accepts earlier receipts without a tail. Both seal paths reuse
inline L1 text and tool arguments from the covered span metadata. They scan
raw records only for gaps in preview coverage, including legacy rows without
metadata. Even then, synthesis uses only stored L1 evidence and never expands
an omitted range from the raw log.

The first matching diagnostic and the conclusion share the existing 220-byte
UTF-8 excerpt. Each of the eight available open threads keeps the first
sequence that reported its evidence. Equality compares the tool name,
diagnostic and conclusion before clipping, preserving case-sensitive identifiers
and excluding generated receipt metadata. The sequence remains available for
explicit recall. See `fallback_seal_*` and the emergency archive snapshot test in
[context_ledger_behavior.rs](../packages/tofu-compaction/tests/context_ledger_behavior.rs).

#### Structured closed-taxonomy receipts, continuity deduplication & single-authority presentation (2026-12-16)

**Problem:** Compaction receipts and ledger archive mirrors left UI surfaces to infer causes from raw English diagnostic sentences, cryptic snake_case codes, or missing legacy status/strategy fields (`resultStatus: "legacy"`). Meanwhile, `fallback_seal`, L1 stubs, history carriers, and handoff envelopes had minor boilerplate duplication edge cases, and multiple UI views formatted triggers and statuses independently.

**Decision:**
- **Closed-taxonomy structured receipts (`packages/tofu-compaction/src/receipt.rs`, `summary_policy.rs`, `wave2_compact.rs`, `context_ledger/ops.rs`):** Every compaction receipt, skip, fallback, recovery, failure, and ledger `mirror_episode_archive` record emits canonical structured fields (`reasonCode` from `CANONICAL_REASON_CODES`, `layer`, `phase`, `tokenBreakdown`, `itemCounts`, plus `ledgerEpisode` anchors for ledger seals) while preserving full backward compatibility with legacy keys and accepting top-level `summary_route` / `context_budget.hardCeiling` inputs cleanly.
- **Algorithmic continuity hygiene (zero new tuning knobs — Principle 5):** `fallback_seal.rs` skips meta boilerplate envelopes, extracts multi-file path arrays and broader source extensions, and deduplicates consecutive identical tool briefs, unresolved threads, and era milestones; `l1_skeleton.rs` avoids overlapping head/tail slices on short or 1–2 line payloads; `history.rs` deduplicates identical user content while preserving the opening request; `handoff.rs` strips nested `<compaction_handoff>` envelopes.
- **Single-authority localized UI presentation (`frontend/src/features/compaction-snapshot.ts`):** One pure canonical mapper translates 100% of closed-taxonomy reason codes, triggers, statuses, strategies, layers, phases, route reasons, and roles across all 7 locales (`frontend/src/i18n/locales/*.json`), with graceful localized fallback for unknown future backend codes and collapsible technical receipts. Shared by the Context Snapshot & Compaction History drawer (`frontend/src/runtime/sections/compaction-viewer.js`), inline compaction block (`frontend/src/conversation/ui/renderers/compaction-block.ts`), context meter popover (`frontend/src/features/conversation-bar/context-meter.ts`), and turn context rail (`frontend/src/conversation/ui/turn-context-rail/`).

**Alternatives rejected:** Parsing raw English log strings per UI component (duplicates logic and violates Design Principle 4), hiding diagnostic codes completely (reduces engineer debuggability; collapsible `<details>` preserves full raw metadata), or adding truncation/budget tuning knobs (violates Design Principle 5).


### Manual admission ownership

**Problem:** a host repository lookup inside the reusable compaction engine can
check a different authority from the selected transcript store, breaking embedded
hosts and applying another store's policy to a destructive operation.

**Decision:** `ConversationStore.manual_compaction_rejection` reads owned policy.
The manual engine passes its captured store, explicit owner and loaded projection
before archive or model work. Only `None` admits preparation; a nonempty reason
refuses it, missing support returns `turn_protocol_unsupported`, and malformed
decisions or failed reads stop without rewriting history. The default adapter
uses `packages/tofu-turn-lifecycle/` with its own client and rechecks
before `turn.compact`. A successful preflight never authorizes a later commit by
itself. Alternative stores implement this port and their own commit-time policy.

**Alternatives rejected:** importing application repositories into core,
silently falling back to host storage when the port is absent, or granting from
an earlier admission result. These break authority selection or lose intervening
protection. Executable specifications are the manual engine, core boundary and
coordinator lifecycle tests.

The Rust HTTP route compacts an ordinary idle conversation with a settled
plain-text transcript and the owner's saved model. Remote HTTPS requests
use the shared native outbound route policy and its credential handling.
Keyless loopback models also support local HTTP. Prices for input, output,
cache reads and cache writes come from the same routing revision used by the
single provider exchange. Paid requests require the
authenticated account's wallet and active billing. The authority reserves a
budget before sending, admits one paid exchange per source revision, and
settles the frozen price and usage before publishing the compaction. If
usage is incomplete, the hold and original transcript are preserved.
The API stores one response record per paid source revision before creating
the invoice. It contains the quoted measured usage, the accepted redacted
summary when available, and the original publication indices and timestamp.
A retry with the same authenticated wallet and unchanged source snapshot
uses that record to recover the same invoice and Turn command even after
the provider route has been removed. A request with only an admission
keeps the hold unresolved and cannot make another provider call.
Once publication succeeds, the record keeps only its identity and source
digest. The canonical original and compacted transcripts live in the
archive, so recovery never stores an additional transcript.
The authority archives the original transcript before summarization and applies
the summary, post-compaction snapshot and completed receipt together after
rechecking conversation revision and project protection. Unverified prices
and transcripts with replay or media receive a typed refusal.
For an empty ordinary conversation, the HTTP route returns `nothing_to_compact`
from the owned message count, including the flattened count on older storage
documents. This decision is available to the front-only deployment.

When an owned resident Attempt receives a context budget through trusted
dispatch, an accepted automatic window summary can become its durable working
view. The first complete plain-text reply publishes that view with the terminal
Turn. A restarted resident uses the saved prefix and the uncovered Turns only
when the storage authority verifies the main-lane history proof and the
continuation belongs to the same model. The canonical transcript remains
available for reads. A public Turn cannot set its own context capacity.

### Coordinator context lifecycle

**Problem:** coordinator (Router) conversations live for months, but manual
`turn.compact` deletes old canonical Turns and folds their projections. Dispatch
grants refer to the exact original human Turn and assistant Turn/Attempt, and
report attention refers to canonical report Turns, so the rewrite stayed refused
(409) and the owner of a long-lived Router could not compact on request at all.
Rebinding a new conversation or rewriting these rows is not a working-context
reset.

**Decision:** a protected conversation's compaction is a **scheduled
working-view compaction**; canonical Turns, Attempts, grants, reports, bindings
and budgets are never rewritten.

- Protection is the store's own policy read
  (`ConversationStore.manual_compaction_rejection`): owned coordinator creation
  identities, current bindings (including unavailable targets) and canonical
  report provenance (`coordinator_context_compaction_unsupported`), and every
  conversation still in an owned project with a nonzero binding epoch
  (`project_context_compaction_unsupported`; no partial history page proves
  absent source references). Current creation IDs stay protected across
  unbinding/project moves. Ownership failures and unknown storage/binding reads
  never authorize anything.
- `POST /api/v4/conversations/{id}/compact` serves those refusals by recording
  one durable owner-scoped marker
  (`ConversationStore.schedule_working_view_compaction`; generic record
  namespace `conversation.working_view_compaction.v1`, keyed by owner and
  conversation digest, value repeating both identities and verified on every
  read) and returns `{ok, scheduled: true, alreadyScheduled, requestId,
  requestedAt, protection}`. A repeated request while one is pending returns the
  same `requestId` (CAS create; a concurrent loser reads the winner). Scheduling
  touches no Turn, so it is accepted while a task runs. A store without the port
  refuses with `turn_protocol_unsupported`. Protection that begins during a
  destructive preparation still fails the commit-time recheck
  (`DefaultConversationStore.compact_turn_transcript`) and lands on the marker.
- The conversation's next model call applies it: the first
  `run_compaction_pipeline` of a root, checkpoint-publishing task (never a child
  invocation, transient runtime, Flow or Goal run) reads the marker once (again
  after a [wake hint](#busy-time-scheduling-and-cancellation)) and runs
  the existing forced manual L2 path (`trigger=manual`, no economic gate, the
  manual preservation budget). The carrier records `scheduledRequestId`, which a
  later summary folding it inherits; the existing L2 receipt and compaction
  archive mark the point in the transcript.
- Ordinary checkpoint publication adopts the summarized view. After terminal
  persistence `settle_scheduled_compaction` retires exactly that `requestId`
  (version-checked delete) only when the stored checkpoint
  (`_modelReplayPublishStatus == stored`) carries its carrier. A declined or
  failed summary, nothing foldable, a refused publication or a failed delete
  keeps the marker; the next publishing task retries, and a view that already
  carries the request only retries the delete.
- Ordinary never-coordinated conversations keep the destructive idle-only manual
  command. While their task runs, the same request schedules this marker
  (`protection: null`) instead; see
  [busy-time scheduling](#busy-time-scheduling-and-cancellation).
- The context meter's compaction action shows the scheduled state from the reply
  (`frontend/src/features/conversation-bar/scheduled-compaction.ts`) until the
  run that applies it settles; it reloads nothing, because nothing was
  rewritten. The acknowledgment is page memory: the server marker stays the
  authority, and a repeated request reports `alreadyScheduled`.

**Alternatives rejected:** keeping the 409 (a months-long Router cannot bound its
context on request); a same-conversation fresh/reset API (continuation
publication is monotonic at the settled Turn frontier, and a reset discards
working state); deleting then replacing a checkpoint, fabricating a summary Turn,
replacing the coordinator binding or adding a parallel transcript store (each
rewrites or duplicates evidence that grants and reports reference); summarizing
immediately in the route (the working view belongs to the next model call; an
out-of-band summary races the running task's publication and needs a second
adoption path); retiring the marker when the summary is generated (a refused
publication would silently drop the request).

A legacy arbitrary coordinator ID moved out of its original project without
report provenance has no complete reverse-reference index and is classified as
ordinary; this is an unresolved identification gap.

Executable specifications: the owning crate's test suite
(real SQLite and native authorities: scheduling leaves every canonical snapshot
unchanged, idempotent and owner-scoped markers),
the owning crate's test suite (pipeline
application, inheritance, publication and retirement) and the manual engine and
route tests.

### Busy-time scheduling and cancellation

**Problem:** long-lived Router conversations are busy most of the time, and
manual compaction refused every conversation with a running task (409
`task_active`), so the owner could not bound context on request. Rewriting
canonical Turns under a running Turn would race its events and publication.

**Decision:** while a task runs, the manual request schedules the working-view
compaction above for every conversation; the destructive rewrite stays
idle-only.

The native HTTP route schedules an ordinary conversation when the idle
compaction preflight finds unfinished Turns or an active worker. It writes the
same owner-scoped marker and returns `protection: null`. Until that marker is
cleared, repeated requests return its existing identity even if the worker
becomes idle.

The storage authorities support a private worker claim on a scheduled marker.
The claim transaction verifies the exact marker value and version, the
current running main-lane Turn and its live worker fence before adding
the claim. Cancellation and recreation can reuse a version number, so the
marker value participates in this check.

- `schedule_busy_compaction` records the same durable marker, and only after
  that commit `hint_scheduled_compaction` sets a volatile wake hint on this
  owner's live tasks of the conversation that can apply it
  (`applies_scheduled_compaction`: root, checkpoint-publishing, not transient,
  forced compaction not disabled). The reply adds `appliesAt`:
  `next_model_call` when such a task was woken (its next
  `run_compaction_pipeline` re-reads the marker and compacts that running
  Turn's request-local working view through the forced L2 path, which keeps
  tool-call/result pairs and anchors like automatic intra-turn compaction and
  touches no canonical Turn or event; if it makes no further model call the
  next reply applies it), otherwise `next_reply`. Protected conversations
  report `appliesAt` the same way.
- Retirement is unchanged: ordinary checkpoint publication adopts the view and
  `settle_scheduled_compaction` deletes exactly that `requestId`. A later idle
  persistent compaction also fulfils (deletes) a pending marker.
- `DELETE /api/v4/conversations/{id}/compact/scheduled/{requestId}` withdraws
  exactly that request (version-checked marker delete), then wakes live tasks
  to re-read it, and returns `{ok, cancelled, applying}`. A task claims a
  request atomically with the hints (`claim_scheduled_compaction` refuses while
  a hint is pending, so the pipeline re-reads first): a cancel committed before
  the claim is never applied. `applying` reports that a running reply had
  already claimed it; that working view stays compacted and no later model
  call repeats it.
- The hint only accelerates. The marker stays the authority, a lost hint
  degrades to the next reply, and each task attempts a `requestId` at most
  once.
- The context meter stays usable while a task runs: without a request its
  action reads "Compact at the next model call"; with one, a status line names
  when it applies and the action becomes "Cancel scheduled compaction"
  (`frontend/src/features/conversation-bar/context-meter.ts`).

The native HTTP handler can withdraw a queued marker while the conversation
has an active Worker job. Both native stores compare the observed marker value
and storage version in the delete transaction, so recreating the marker at
version 1 cannot let an earlier cancellation remove the replacement. A Worker
job alone supplies no compaction claim. When a marker carries a claim from a
live worker on the current running Attempt, cancellation returns
`applying: true` and preserves the marker. Once that worker has finished,
another cancellation checks the same marker again.

The resident can apply a pending request before the first model exchange of
a new ordinary text reply with an eligible canonical history. The owner's
authorized model selection must resolve to one keyless numeric loopback Chat
Completions deployment without a fallback, with a known context window and
output cap and explicit zero USD rates for input, output and both cache units
on the selected Offering. The summary uses that deployment once without tool
declarations. The existing manual preservation budget keeps recent Turns and
the historical user carrier preserves the opening request as evidence.

The same resident also checks a pending marker before a whole-round retry
when an incomplete text stream was discarded, or before a same-round retry
for an OpenAI Chat empty stop with an explicit completion frame. A complete
empty stop uses the existing bounded retry policy. A stream without its
completion stays on the discarded-stream path. The compaction check keeps
the current Attempt and excludes injected steering, Tool calls, thinking
and working-fact input from the discarded exchange. The Worker rechecks the exact
catalog revision before claiming the marker so an earlier zero quote cannot
authorize a summary after a pricing update. When the resident has already
entered a compatible whole-round retry, its private control can attach the
pending marker to that exact owned Attempt and report `next_model_call`.
The resident verifies the marker and quote before acknowledging and rechecks
authority during the existing claim. While a provider stream is still open,
or when there is no matching eligible retry, the response reports
`next_reply`.

The stored terminal working view carries the request ID. Only then can the
resident retire the same version and value of the marker. If retirement
fails, a later reply carrying that durable view can retry the deletion
without another summary. A declined summary or a window filled by tool
schemas keeps the marker and preserves ordinary reply admission. Paid or
unpriced routes require a separate metered authorization for an extra
exchange. Later model rounds after tool calls and other history forms remain
separate migration work.

**Alternatives rejected:** keeping the 409 (the owner of a busy Router can
never compact); stopping or waiting for the running reply (loses or delays work
the owner did not ask to stop); rewriting canonical Turns under a running Turn
(races its events and publication and could fold the Turn being written);
summarizing in the route (needs a second adoption path, as above); re-reading
the marker before every model call (one storage read per round for a rare
request, where the post-commit hint costs nothing without one).

Executable specifications: the owning crate's test suite
(wake, claim and cancel ordering), the owning crate's test suite and the context-meter and
scheduled-compaction Vitest specifications.

### Summary coverage and recall

**Problem:** an L2 carrier did not say which history it replaced or how to read
it again, so after months of successive compactions a Router could not tell
which Turns a summary stands for or recall their exact text.

**Decision:** the visible carrier names its covered Turn range before the
summary: `Covered history: Turns <first> through <last>[ and its reply]. Their
exact text stays in the durable transcript: get_conversation(conversation_id="<this
conversation>", before=<N>) ends at the last covered Turn; a smaller before pages
to older Turns.` The same facts are private metadata
(`_compactionHandoff.coverage`, contract `compaction_handoff_v1`). The first Turn
is inherited from a folded prior carrier; live rows without `_turnId` belong to
the reply Turn of the nearest preceding identified input (`throughReply`). `N`
is get_conversation's 1-based exclusive cursor: the last covered main-lane
ordinal plus 2, plus 1 for its reply. It is exact while ordinals equal positions
and otherwise an upper bound that never hides covered history; an unreadable
ordinal omits only the cursor. Child invocations, transient runtimes and
unidentified rows carry no coverage. The line precedes the summary, so
prior-receipt carry-forward (which starts at the first summary heading) never
copies a stale range. Reading the current conversation is the recall tool's
contract (lib/conv_ref/).

**Alternatives rejected:** metadata only (providers never see private fields);
copying covered text into the carrier (defeats compaction); timestamps as the
cursor (get_conversation pages by message number). Specs:
the owning crate's test suite.

### Auxiliary summaries under dispatch grants

**Problem:** a project Worker (and any consult or files grant) that reached its
window raised `Project consultation cannot purchase auxiliary compaction
summaries` and aborted, although the [no-spending-ceiling
decision](PROJECT_COORDINATION.md#no-spending-ceiling-2026-10-decision) gives
Workers the same ceiling-free grants as Coordinator continuations.

**Decision:** automatic L2 remains a request-view operation, and every dispatch
profile summarizes under **its own grant's existing physical ExecutionBudget**
through the ordinary `model_budget_admit` transport port, exactly like a
continuation. `summary_model_admission` revalidates the bound grant
(`validate_task(require_account=True)`: grant, birth execution, current Attempt
and account identity) before preparation and again at physical admission, and
refuses a swapped carrier. The account's observers record each occurrence on that
grant, so finite legacy or consult grants keep their recorded ceilings and
unknown-usage fences. Missing, swapped or withdrawn accounts, revoked grants and
unknown authority stop the task with the typed dispatch cause. No new source
account, tokens, model requests or deadline are issued; original human-task
summaries reuse their already attached account, and summary receipts/cost
telemetry remain separate from authorization accounting. A Coordinator Turn whose
synthetic input (a continuation brief retried by hand, a report relay, a channel
event) opened no request account summarizes on the canonical task account its
own model rounds create on first use. A missing account that the task bound at
start is a typed `ModelAdmissionRefused`, so the Turn fails with that reason;
a bare `AbortedError` would settle it as a silent user Stop at the compaction
row. **No profile stays
prohibited:** consult grants expose no tools, but a summary reads only the task's
own working messages through the same accounted port, so it adds neither data
nor tool authority, and their finite ceilings already bound it.

**Alternatives rejected:** keeping the Worker/consult prohibition (a long Worker
aborts at its window); a separate summary allowance (a second ledger beside the
grant); charging the delegating Coordinator's request (a Worker would spend
another grant's account); refusing summaries for a Coordinator Turn without a
request account (every such Turn over its window stopped before its first model
round); opening a request account for synthetic input (it authorizes no work).

Executable specifications: the owning crate's test suite
(real isolated semantic storage, exact source/Attempt/report/grant/budget snapshots)
and the owning crate's test suite plus
the owning crate's test suite (real grant/account observers
with simulated provider transport, exhaustion and unknown usage).

### Continuation checkpoints

**Steered turns — Problem:** routers receive frequent steers (human mid-turn
messages, timer and channel deliveries all enter with `inject_mode='steer'`), and
publication refused every Turn carrying `_userSteerInjects`, so a busy
conversation rarely checkpointed and each next request rebuilt every Turn. That
rebuild cannot even restore what the model consumed: the Turn projection keeps
only a 1,200-character display preview of each steer, never its carrier.
**Decision:** a steered Turn publishes its verified model view, consumed steer
carriers included. The round drain marks the task (`_inboxDeliveryUnverified`)
whenever it appends an inbox carrier, and only the verified provider-return flush
(`flush_deferred_peer_and_steer`, shared by the Python and native loops) clears
the mark. Publication refuses `unverified_inbox_delivery` while it is set,
because such a carrier's payload is salvaged to the durable queue (steer) or
redelivered from its durable row (peer, background, swarm). Steers that missed
the final step keep the existing queue path and enter the next Turn exactly once.
**Rejected:** keeping the refusal (unbounded rebuilds, consumed steers lost on
every rebuild); stripping unconsumed carriers from the published view (the final
answer was generated with them in view, so the stored view would be one the model
never saw); rebuilding steers from the Turn sidecar (lossy preview, a second
transcript authority).

**Missing-checkpoint `continue` must not dispatch — Problem:** an unattended
restart or supply-recovery successor selected `continue` whenever storage
advertised it, even when the source Attempt had no completed checkpoint (for
example, a wedged Round-1 attempt force-settled by `planned_restart` before any
checkpoint was written, a best-effort save refused after a dropped delta batch,
or an interrupted first write). Worse, `retire_dead_source_attempt` assumed
produced native attempts always had a checkpoint (`offer_checkpoint_resume =
true`), `locate_source_checkpoint_archive` trusted explicit archive IDs without
verifying completion or attempt ownership and parsed a non-existent nested
`receipt` on `compaction_archive.list` rows, and `execute_conversation_attempt`
forced unattended `regenerate` successors through `load_adopted_checkpoint`
because storage preserves `_resumeSource` on unattended `regenerate`. The
resident worker then settled `failed/checkpoint_not_found` with empty
`resumeOptions`, discarding the Turn's recovery path. **Decision:**
(1) `retire_dead_source_attempt` verifies completed checkpoint presence
unconditionally (both `ckpt-{attempt}` and any task-scoped custom archive ID)
before advertising `continue` / `checkpoint_resume`; (2) `LiveProjection`
interrupted settlement falls back to its tracked `checkpoint_committed` flag
when `checkpointCommitted` is omitted; (3) `locate_source_checkpoint_archive`
verifies explicit archive IDs are completed and owned by `(turn_id,
source_attempt_id)` and scans the real `compaction_archive.list` envelope by
`trigger`, `id`, and `taskId`; (4) `select_restart_resume_operation` never
selects `continue` without a located completed checkpoint (falling back to
`regenerate` when offered or unproduced, never overriding `answer_guidance`, and
standing down on produced legacy `continue`-only settlements); (5)
`execute_conversation_attempt` never adopts a checkpoint for `regenerate` or
`generate` (attended and unattended alike); and (6) `settle_attempt_refusal`
always advertises `regenerate` on checkpoint refusals and logs every refusal
settlement. **Rejected:** settling only after dispatch and relying on the error
envelope (deterministic recurrence on every restart); trusting advertised
`resumeOptions` without verifying the archive (projection presence does not
imply checkpoint presence); stripping `_resumeSource` from unattended
`regenerate` in storage (existing storage regression specs require
`_resumeSource` lineage on unattended `regenerate`). Specs:
`locate_fallback_scan_reads_completed_checkpoint_list_envelope`,
`locate_rejects_stale_grandparent_explicit_checkpoint_id`,
`produced_source_without_checkpoint_selects_regenerate_not_continue`,
`legacy_produced_continue_only_without_checkpoint_stands_down`,
`retire_dead_produced_native_attempt_gates_continue_on_actual_checkpoint`,
`unattended_regenerate_never_adopts_checkpoint_even_with_resume_source`,
`checkpoint_refusal_settlement_always_offers_regenerate`.

**Multi-Turn runs keep their refusal** (`multi_turn_run`):
Flow and Goal phases settle as later visible Turns while settlement witnesses only
the root Turn, so a root-frontier checkpoint would replay every phase again as the
uncovered suffix. Routers never run visible multi-Turn flows: dispatch grants
force `autopilot`/`activeFlow` off, and swarm auto-continue Turns already publish.
The compaction resume witness (`compaction_resume_witness`) applies the same
consumed/unverified rule. Specs: the owning crate's test suite.

**Clean finishes on a tool round — Problem:** an idle Coordinator wait
(`finish_after_idle_coordinator_wait`, live 2026-11-18) and an accepted
background task end the Turn completed right after the tool results, with no
model round; the working view ends on a `tool` row, so publication refused
(`missing_final_model_message`). Every idle end lost its checkpoint: the next
wake restored an older one plus a cold rebuild of every uncovered Turn and
force-compacted again (knowledge lead: 1.0–1.6 M tokens on each wake, although
the previous attempt had ended at 24k). **Decision:** when `_toolLoopCleanFinish`
is set and the trailing tool batch answers every call, the published view is
closed by one assistant row carrying the Turn's final content — the same row a
cold rebuild appends after that Turn's tool rounds — so the next attempt
resumes the compacted view. An incomplete batch still refuses. The live
messages are not changed. **Rejected:** an extra model round to obtain a
real final message (the cost the idle end removes); setting the loop's
terminal assistant message as explicit delivery does (adds a second round-end
event for the same round); publishing the view ending on the tool row (every
restore validates an assistant terminal). Spec:
the owning crate's test suite.

**Interrupted Turns resume their exact working view — Problem:** Continue after a
Stop or process restart rebuilt the model view from Turn transcripts. Cold
transcripts carry no context carriers, so the composer found none and
re-committed every block: the user saw a full context record (session context,
memories, date, skills, rules, vault, environment) at the resume point, folder
rules the model had already read were dropped, the history differed from the
interrupted request from its second message (forcing a full prompt-cache
rewrite), and turn-scoped evidence such as memories was re-selected. Measured on
conversation `mw57xah3ycbxt1` (2026-11-08) by diffing the two archived provider
requests: identical system prompt and replayed rounds; the interrupted history
held 19 context sections, the rebuilt one none; 7 of the 10 recorded blocks were
byte-identical re-sends. Only an accepted compaction ever checkpointed a
suspended view, and model replay refused every config carrying resume data.
**Decision:** every root Turn whose verdict is not `completed` checkpoints its
working view through the existing archive owner
(`preserve_suspended_working_view`), rewound to its last protocol-valid
boundary: an unfinished trailing tool batch and its partial results are dropped,
and the witness counts only rounds settled before it, so unfinished calls
return solely as the receipts Continue replays after the view. The checkpoint
stores the view once (no source transcript), stays `pending` until written, and
retires (empties) every checkpoint it supersedes, plus the one a completed
resumed Turn restored, so a conversation keeps at most one live view; retired
rows follow the existing archive retention. Continue restores it
(`restore_resume_view`) before memory prefetch and composition, so the composer
reuses every unchanged carrier and appends real changes at the resume point.
Standing-alone checkpoints need no compaction summary or handoff; compaction
receipts still require their accepted summary. The policy, history, background,
execution and tool-prefix witnesses and media checks are unchanged. When no
checkpoint validates (hard kill, unconsumed inbox carrier, view over the 8 MiB
continuation bound), model replay now restores the same storage-validated
completed prefix a new Turn would (`restore_prefix`; never a checkpoint whose
terminal is the resumed Turn) before the canonical round replay. Growth,
measured from 2026-11-07 20:57 to 2026-11-08 10:30 on the production host: 67
non-completed root settlements (60 Turns in about 45 conversations); first-round
prompts p50 430k, p90 645k, max 844k tokens, about 3–5 MB of view each. Without
retirement that would add roughly 250 MB a day; with it the live bytes are at
most one view per conversation. Restore and retirement read the newest
candidates through `newest_compaction_archives` (`_archive`):
`compaction_archive.list` returns a conversation's archives **oldest first** on
both authorities, so asking it for eight (as both did until 2026-11-18) read the
oldest eight; once a lead held more than eight archives every drain checkpoint
was saved but never found (`no_witness`), nothing it superseded was retired, and
the first resumed Turn force-compacted from a cold rebuild (tofu lead 1.09 M,
knowledge lead 1.62 M tokens at 08:33). **A Turn that restarts the server through
`execute_tools` — Problem:** the live view holds only the gateway container
call, but the Turn rows also hold the gateway's delegated child receipt
(`source: execute_calls`, its own `gw_…` call id). The uncompacted boundary
check required every settled row's call id to be held by the view, and the
replay scanner never recognized the model-projected container as covering
the child, so the save returned without a word. On 2026-11-18 the tofu lead
called `restart_server` that way at 11:14; its attempt saved no checkpoint,
the completed-prefix restore also refused (`history_changed`), and the
resumed attempt rebuilt all 141 Turns (3,227 messages) and force-compacted
3,662,959 tokens. **Decision:** the boundary check counts only model actions
(a delegated execution receipt never had a call of its own), container
coverage reads the model projection (`docs/contracts/TOOL_EXECUTION_POLICY.md`,
"Delegated receipt replay"), and every refusal logs `[CompactionResume] …
checkpoint not saved: <reason>`. **Rejected:** keeping receipts in the view
(the model never saw them as calls), a separate drain-time save path for
self-restarts (the same boundary rule must govern every interruption).
Specs: `test_suspended_working_view::test_turn_that_restarted_the_server_through_execute_tools_resumes_its_view`,
`test_refused_checkpoint_names_its_reason`, the owning crate's test suite.
**Which Turn broke a history proof.** A proof is one digest, so the same
incident's fallback restore refused `history_changed` with no way to name the
Turn that moved. Each checkpoint now also carries `historyHeaders`: the
`[turnId, parentTurnId, status, currentAttemptId, modelContextRevision]` its
proof covers. A covered restore chains them from the previous checkpoint and
its `publisherHeader`, whose own revision settlement mints after publication
and which is recorded as null. A refusal logs `[ModelReplay] …
restore=history_changed first_changed_index=N turn=… checkpoint=… current=…`.
It logs `first_changed=unrecorded` for a checkpoint older than this record,
and `first_changed=none` when only the unrecorded publisher revision can differ.
The record is diagnostic: if it would make the checkpoint invalid or
over-budget, the checkpoint is published without it. Spec:
the owning crate's test suite. **Rejected:** a per-Turn
proof chain in storage (a protocol change on both authorities, for a
diagnosis). The helper lists up to the storage
limit (1000, also prune's `keep` bound) and takes the tail; reversing the storage
order was rejected because the archive route and diagnostics read it ascending.
**Rejected:** a new Turn-private carrier store
(a second model-view authority beside the archive owner, and a projection field
the browser would download); reconstructing carriers from display notes (notes
are display-only and clipped); re-running all turn-start providers and hiding
the notes (the wire would still drift and memories would be re-selected);
updating one checkpoint in place (it falls out of the newest-candidate window
that restore scans); a retention knob or TTL (design principle 5). Specs:
the owning crate's test suite (including SQLite and native
restart), the owning crate's test suite.

**Policy drift — Problem:** any witnessed policy drift discarded the checkpoint and
rebuilt every Turn, and even a route switch rebuilt whenever the checkpoint held
reasoning or native Responses/Anthropic items, which every reasoning model
produces. A months-long conversation lost its bounded context on each model or
effort change. **Decision:** the checkpoint's field map names the drifted fields
(`policy_witness_drift`). Drift confined to route and effort fields
(`PORTABLE_DRIFT_FIELDS`: model, provider, preset, `modelRef`, preferred
provider, routing, `thinkingDepth`, `thinkingEnabled`, `defaultThinkingDepth`)
restores the portable projection (`restored_portable`): provider continuation
state (reasoning text and signatures, `reasoning_details`, opaque Responses
items, native Anthropic blocks) is stripped, Composer carriers are recomposed for
the destination, tool calls/results and Tofu carriers (steers, inbox and mailbox
receipts, handoffs) keep their exact bytes, and only the uncovered suffix is
rebuilt. Every other witnessed field is authority-bearing and still refuses
(`policy_changed`): permissions, project scope, tool authority and capability
toggles, experiment flags, instructions, principal, goal mode and the interaction
mode. Plan and Delegate now witness `interactionMode`; Standard keeps the absent
value, so existing digests are unchanged. Text-block content is portable text.
Unknown private state still refuses (`nonportable_checkpoint`), legacy
checkpoints without a field map keep the route-free digest comparison, and the
tool latch and goal state remain same-policy only. **Rejected:** refusing on reasoning (no reasoning-model
checkpoint survives a route change, and a cold rebuild never replays foreign
reasoning either); an allowlist of authority fields (a new witnessed field would
silently become portable; default deny instead); keeping full signed views on
every effort change (signatures and caches are route-bound; only the same-model
Opus effort witness keeps them). Specs:
the owning crate's test suite.

**Media across effort drift — Problem:** on 2026-11-18 the tofu lead drained
itself for a restart and stored its checkpoint, but the restart continuation
Turn ran without thinking (effort `medium` → none, a portable drift), and the
portable projection refused the checkpoint: a project message had delivered two
attached figures as `image_url` blocks (`lead_attachments.model_blocks`).
The refusal logged nothing, and the Turn force-compacted 3.89 M tokens
(61 s). **Decision:** media blocks (`image_url`) and their retained-source
records (`_modelImageSources`, `_modelImagesPinnedFor/Owner`) stay portable when
the checkpoint's field map proves the model is unchanged (drift excludes `model`
and `modelRef`): that model already accepted those exact bytes, which were
projected for its vision support and budgets, and only route-bound reasoning is
stripped. The usual `tofu-media` and attachment rechecks still run. A model
change or a legacy checkpoint without a field map still refuses media. Every
refusal logs `restore=nonportable_checkpoint drift={field: [checkpoint,
request]} first_nonportable={index, role, reason}`. Drift values are
route/effort settings only. The reason names block types, private field names or
`no_final_assistant_text`, never content. **Rejected:** dropping the images to
restore text (silently loses evidence the model acted on); stabilising effort at
the continuation producer (a real effort change is still drift, and media must
survive it either way); keeping media across a model change (another model may
lack vision or project the attachment under different budgets). Specs:
`test_drained_lead_checkpoint_with_media_restores_after_restart_effort_drift`
and its neighbours in the owning crate's test suite.

**Dispatch Turns inherit the conversation's effort — Problem:** on 2026-11-18 the
Global Router's Coordinator conversation was configured `thinkingDepth=medium`,
but its Turns alternated effort: continuations of requests delegated on 11-16 and
11-17 (attempts `116a1630` after the restart, `d170c284`) ran with no effort, while
owner Turns, project-message wakes (`ac641a95`, built from the conversation
settings by `dispatch_scheduled_turn`) and continuations of the 11-18 request
(`40582ace`) ran `medium`. A dispatch-born Turn (`TrustedDispatch.capture`:
Coordinator continuations and timed wakes, Worker follow-ups, restart resumes of
a dispatch Turn) took its thinking from the grant, which froze the effort of the
attempt that issued the request (`policy.config.thinkingDepth`,
`request_selection` `thinkingEnabled`). Each switch logged `restore=portable
drift=thinkingDepth,thinkingEnabled`, stripped the signed reasoning and cut the
provider cache read to 23,290 of a 296,430-token prefix. **Decision:** `capture`
resolves thinking from the recipient conversation's settings on every new
attempt (`session_model.apply_session_policy`, the owner of a dispatch Turn's
model view, beside the session model override), by the composer's own rule
(`resolve_conv_config`); only a conversation with no configured depth keeps the
grant's. Thinking is not grant authority, so `_restored_identity` no longer fences
it against the grant. An accepted attempt keeps the effort it was accepted with;
an owner's change applies from the next attempt. **Rejected:** treating effort
drift as cache-neutral (the provider re-renders the prefix and signed thinking
is bound to its request controls); re-issuing grants when the owner changes
effort (grants are immutable authority, and the effort is not authority).
Specs: `test_dispatch_turns_inherit_the_conversations_configured_effort` and its
neighbours in the owning crate's test suite.

**Equivalent witness spellings — Problem:** producers spell one effective policy
differently. The browser composer states an empty system prompt, `append` mode,
`{}` or `{disabled: []}` blocks and `chatMode: chat`; scheduler-built turns
(`build_task_config`: Global Router forwards, relays, channel events) omit those
keys, and every Coordinator continuation of a forwarded request inherits the
omission from its frozen grant. Grants issued before `toolSearch: auto` was
retired also keep that spelling, which the normalizer reads as `local`. The raw
field maps drifted on every alternation between the owner's direct turns and
those continuations (2026-11-05: `drift=chatMode,systemPrompt,systemPromptBlocks,
systemPromptMode,tools`, 2,068 messages rebuilt and recompacted each time).
**Decision:** when the digests differ, `policy_witness_drift` compares both field
maps as their consumers resolve them (`_effective_policy_fields`): a falsy prompt
is `''`, a falsy mode is `append`, blocks are their disabled set, legacy chat
aliases normalize, an unlabelled config whose everyday flags already equal the
chat defaults is `chat`, and an absent or mapping tool preference is its
normalized tool block plus any unknown keys. A caller's tool-schema list, every
boolean and every other field compare exactly, so absent never equals false. No
effective drift restores like an identical policy (signed prefix and tool
latch). Digests are unchanged, so no checkpoint is invalidated, and a legacy
checkpoint without a field map keeps the digest comparison. **Rejected:**
stating defaults at every producer (cannot reach grants already frozen without
them, and the browser itself sends both block spellings); re-normalizing grants
at admission (the dispatch fence compares grant tools exactly); removing these
fields from the witness (a custom prompt, `replace` mode, a disabled block, a chat
expansion that changes a flag or another tool preference must still refuse).
Real differences keep refusing. A role-inert flag is the exception:
`pin_coordinator_request_policy` pins `schedulerEnabled` to `False` before the
witness is pinned, beside the role's tool settings, because no scheduler tool
name is in `COORDINATOR_TOOLS`, `ROUTER_TOOLS` or `WATCHDOG_TOOLS` and
`prepare_coordinator_tool_surface` plus `coordinator_call_rejection` admit only
the role ceiling — the flag cannot change what a Coordinator, Router or Watchdog
turn does, although `build_task_config` stamps it on every scheduler-built turn.
`desktopEnabled` is pinned to `False` the same way: `resolve_conv_config`
resolves it to `True` on every attended owner turn while scheduled turns and
continuations carry `False`, no desktop tool name is in any role ceiling, and
`await_device` is offered to a Coordinator or Router beside
`delegate_project_work` whatever the flag says.
Without that pin, alternating scheduled and owner turns logged
`restore=policy_changed drift=schedulerEnabled fallback=full_history` and
rebuilt 1,505–3,784 messages per alternation (measured on the Global Router,
2026-11-08). Dispatch continuations already carry the shared worker policy's
`False`; an ordinary conversation keeps the flag verbatim, and it is not in
`PORTABLE_DRIFT_FIELDS`, because an ordinary conversation can enable scheduler
tools and must still refuse a drifted checkpoint. Specs:
`test_model_continuation_policy` (equivalent spellings / distinguished
values) and `test_coordinator_replay_policy::test_forwarded_request_continuations_keep_the_prefix_beside_direct_owner_turns`,
`test_scheduler_built_coordinator_turn_shares_the_prefix_of_its_owner_turns`.

**Settled reasoning on restore — Problem:** a checkpoint keeps its publishing
Turn's rounds exactly as sent live, without the settled-Turn mark that a cold
rebuild derives from `_turnStatus`. The next Turn restored that signed Claude
reasoning as active, so when the dispatcher picked Chat Completions or Responses
after restoration, request preparation refused with
`mandatory_continuity_unrepresentable` before dispatch. A failed Turn never
publishes, so every later Turn restored the same checkpoint and failed too.
**Decision:** `restore_prefix` marks each restored assistant row that carries
signed reasoning as a completed Turn (`_reasoning_continuity: completed_turn`),
the same authority as the cold rebuild: restore covers only settled Turns, since
a resume restores only a storage-validated prefix ending before its target and
never its own Turn's publication. Another protocol then omits that
historical thinking as a counted loss, while Anthropic replays every block
unchanged. The stored checkpoint is not modified. **Rejected:** stamping the mark
at publication (existing checkpoints would stay broken, and a failing
conversation never publishes again); a portable restore whenever the protocol
might change (the destination is unknown at restore time, and same-protocol
replay would lose its signatures and cache).

**Failed-Turn protocol switch:** a retained failed Turn is not completed and
must never receive a fabricated completed label. Its Messages thinking signature
cannot be executed by Responses, so `conversion.message_losses` treats only
that source-private thinking/redaction as a reported cross-protocol reasoning
omission, independent of Turn status. The source remains intact for native
replay. Visible native text, canonical tool calls and exact results survive;
unknown native execution, server tools and opaque compaction still refuse.
This is task/tool continuity, not cryptographic reasoning continuity between
providers. Chat's exact signed gateway representation remains a separate
contract. Summary/compaction is not an escape hatch for unrepresentable live
execution state. Specs: the owning crate's test suite
and the owning crate's test suite.

L1 receives an API-form working projection and replaces only cold tool/image bulk; it performs no conversation read, projection update or change notification.
**Cloud idle L1 (owner decision 2026-11-05).** After six hours without model
activity, the next request to a cloud provider may lift L1's sent-prefix fence
once and apply its ordinary deterministic transforms. Unknown provider TTLs
do not disable this policy. Six hours is the owner's product policy, not a
claim that every provider cache has expired: Claude documents 5-minute/1-hour
lifetimes, while DeepSeek documents hours to days. Local/self-hosted inference
(including SGLang/vLLM) is excluded by the bound route's serving identity;
ordinary budget recovery and manual compaction remain unchanged.
The existing completed-context checkpoint carries the last model activity;
uncovered assistant Turns and legacy checkpoints use their owned Turn update
times as conservative activity bounds. Publication and admitted request
preparation also provide conservative upper bounds. New human messages and
sidebar edits do not restart this clock. Live activity takes precedence, and
the same activity boundary cannot trigger repeated idle passes. Missing or
invalid activity evidence cannot establish six hours of inactivity.
This request-local pass makes no probe/summary call, starts no idle worker,
adds no model notice, and preserves summary, intent, active skills and unread
tool batches. Existing durable history and checkpoint validation stay intact.
Alternatives rejected: requiring a documented TTL leaves unknown cloud routes
untrimmed forever; treating a zero cache read as future coldness can create a
rewrite loop; a background transcript rewrite adds another persistence owner.
References: [Claude caching](https://platform.claude.com/docs/en/build-with-claude/prompt-caching),
[DeepSeek caching](https://api-docs.deepseek.com/guides/kv_cache/).
**Continuation preservation.** Problem: once outside the hot tail, a legacy
`context_compact` tool result could become an ordinary short placeholder, and
the optional assistant-content pass could clip an accepted manual summary.
Decision: those transforms preserve the newest recognized continuation using
the shared handoff identity owner, including its complete legacy tool batch.
This protection also applies when L2 lifts the cache fence for its detached L1
candidate. The next L2 reads the prior summary in full and replaces it only on
successful adoption. Superseded summaries and unmarked summary-looking tool
text remain eligible for ordinary compaction. Alternatives rejected: protecting
by tool name or text alone accepts orphaned/quoted content; protecting every
past summary retains redundant state indefinitely. Specs:
the owning crate's test suite, `test_compaction_handoff`.
Completed ordinary chat turns publish this bounded view through the owner-scoped durable continuation repository. The next turn validates it and transforms only uncovered Turns; restarts/cache eviction do not resurrect summarized history. Missing/invalid checkpoints rebuild unchanged Turns and pass fresh admission.
**Continuation boundary:** display updates previously invalidated summaries, while shared eligibility wrongly blocked completed Continue publication. Decision: semantic proof v2 preserves typed content/tool/Attempt/policy/media fences; Continue proves its input baseline, retains fresh suffixes, and publishes only verified complete model content. Rejected: weaker witnesses, history deletion or higher thresholds. Old proofs rebuild once with explicit reasons. Details: `contracts/model_context_v1.schema.json` and [storage operations](STORAGE_OPERATIONS.md#model-context-semantic-version).
**History length:** a lane keeps publishing and restoring checkpoints for any number of Turns. Both authorities stream the v2 proof digest over every header and materialize only the uncovered suffix; proof counts are plain counters and only legacy per-Turn witness lists keep a count bound. Rejected: raising the former 10,000-Turn ceiling. Details: [long-horizon context reads](TOFUDB_CONTEXT_READ.md#streamed-proof-walks-without-a-turn-ceiling).
Ordinary `excludeLast` excludes the empty output target, not continuation itself: validate that boundary. Actual resume payloads and nonempty resume targets cannot blindly restore a completed prefix; fresh execution boundaries and changed historical witnesses also refuse restoration.

**Ingress-policy continuity — Problem:** Continue/resume could exit prefix admission before pinning its policy, then publish a checkpoint hashed from runtime-normalized configuration. An unchanged next request rejected that checkpoint and rebuilt already-folded history. **Decision:** pin strict, portable and supported effort witnesses with the input history baseline before resume exclusions; successful, verified completion publishes those original witnesses. Real policy/project/permission changes still reject reuse. A validated-prefix refusal that requires a full-history reread preserves and logs its original reason (for example `policy_changed`), not the internal `replay_disabled` fallback status. **Rejected:** increasing compaction thresholds, equating absent policy with false, or bypassing owner/history/media fences. Specs: the owning crate's test suite, `test_model_context_read`.
L1 indexes diagnostic/pairing/newest-unconsumed positions once per pass; input-bounded references expire on return. Reverse selection, occurrence IDs and consumption stay intact. Previews inspect at most 121 characters for two-line/120-character output.
`tool_compacted` stays durable-before-visible without tool-row mutations; DEBUG success logs and content-free aggregates report emitted/failed counts and monotonic durations.
Pipeline timings distinguish L1, L2 (checks/provider/persistence), recomposition (including analytics) and advanced work. `done` means normal return, not adoption. L1 total includes indexing/counting beyond event time; timing creates no authority.
Summary formatting counts once; centre-first `O(n log n)` elision uses constant-time length deltas, preserves human text and reports irreducible overflow honestly.
### Shared child invocation ownership
`compaction/_ownership::compaction_owner_key` is the working-state identity boundary. Root/direct callers retain their existing conversation keys. A child identified by `is_child_invocation(task)` uses `invocation:{user_id}:{task_id}`; its parent `convId` remains an authorization link, never its compaction cache or accounting bucket. Explicit legacy `conv_id` arguments cannot override child identity. Missing child task identity fails closed.
L1/advanced prefix reads, L2 admission/cooldowns, reactive invalidation, summary affinity and usage, archive creation/retention and prior-receipt lookup share this key. Real compaction and canonical call-level usage/receipts remain enabled. Children do not re-pin the parent's durable objective from generated summaries.
No new ledger, store or worker is introduced. Child success and fatal/cancel handlers drain summary costs through `_settlement` before terminal delivery; the drain is idempotent and retains call-level costs. Provider token/cache writes and final cache cleanup use the same owner key; teardown releases only the owning child's cache and cooldown entries (see the lifecycle contract below).
Storage remains the existing `ConversationStore` authority. A task-scoped key is **not** a durable conversation ID: child invocation integration must supply an owner-authorized task archive scope through that repository boundary, not create a synthetic conversation or fall back to the parent's archives. The default conversation-only adapter alone is insufficient for child receipt durability.
the owning crate's test suite specifies sibling/root isolation, canonical costs, cooldowns and create/read/prune scope parity with isolated fakes. Final recovery reuses that scope; metadata failure never falls back to parent archives. These specs cover usage settlement, not real Sidecar scope or provider cache cleanup.
### Assistant phase and task continuity
The default operating prompt interprets action requests as scoped execution, preserves authorization from the conversation, and carries the original task through status questions and compaction. It asks for essential missing input or new authorization after completing independent authorized preparation. Explanation-only requests, tool permissions and destructive-action boundaries remain explicit. The prompt is still composer-owned and cache-stable.
Single-agent Responses assistant messages retain each original `commentary` / `final_answer` phase and message boundary in the existing `_responses_items` sidecar, shared by live, tool-round and durable history reconstruction. Adjacent assistant rows carrying native state are not merged. Every Responses route can replay these messages; model-specific opaque-item feature gates are unchanged.
Replay requires matching current canonical prose, so redaction, hooks and compaction cannot resurrect stale captured text. User messages never gain a phase. Native multi-agent messages retain their separate attribution policy.
This reconstructible sidecar adds no store or worker. Capture is bounded to 64 messages, 64 content parts per message and 256 KiB of UTF-8 text per response; overflow or unsupported message shapes omit phase replay while retaining the ordinary transcript text. Existing continuation/Turn storage bounds and lifecycles still apply. Regression and budget evidence lives in the owning crate's test suite; terminal handling is specified in [TURN_SETTLEMENT.md](contracts/TURN_SETTLEMENT.md).
### Authoritative checklist restoration
`context_composer/checklist` owns the model projection of the task's accepted
checklist state. It is required execution data, not optional todo guidance: it
remains available in append/replace prompt modes and when optional guidance or
a tool surface is disabled, without granting permission to call a tool.
Initial composition, final dispatch admission (before both measurements), and
reactive retry body preparation use that same projection. A summary, failed
compaction attempt, or deterministic byte recovery cannot leave the next
attempt with only a prose plan and no accepted snapshot.
The dedicated, stable `active_checklist` block carries the accepted flat list,
its exact content/status and optional explanation, including an explicitly
empty accepted snapshot so older history cannot resurrect cleared work. There
are no model-facing item IDs, revisions, ancestor paths or replan operations.
It has no lossy block-local truncation and cannot compete with optional file
reminders. Final request counting includes the complete envelope; irreducible
overflow uses the existing typed refusal rather than dispatching a partial
snapshot. New writes are bounded to 24 items × 512-character steps plus a
2,048-character explanation; legacy checkpoint migration may preserve up to
144 rows. This projection preserves context, not a completion-enforcement gate.
A complete current recovery carrier or paired direct/gateway accepted todo result (including load/lookup) proves visibility without opaque markers; later incomplete/failed receipts cannot invalidate it.
Only stale owned recovery sections are withdrawn, and only by a projection that rewrites them anyway: L2, reactive, head-truncation and source-plan candidates, plus L1/advanced compaction beyond the previous request's protected sent prefix (all of it when they ignore that prefix). Messages a provider request already carried stay byte-identical; a superseded carrier there remains history, like an older todo receipt, and the newest evidence still decides restoration. Live composition, round appends and dispatch admission only append. Dialogue/results/audit history stay intact. New carriers are standalone; mixed legacy cleanup is copy-on-write.
L1/advanced/L2/reactive compaction carries state before budget/adoption checks; rejected candidates cannot mutate live messages/task/notes. Truncation counts and protects required state, or leaves overflow for refusal.
**Problem:** update-driven recovery duplicates visible progress. **Decision:** restore only missing state, at most one current carrier; preserve accepted items verbatim and label the separate explanation field's origin.
**Rejected:** per-round throttles and append-only recovery still duplicate state; hiding cards hides bad input. Specs: the owning crate's test suite.
**Problem (2026-11-06):** live reconciliation (L1 every round, composition, round appends, dispatch admission) removed a superseded carrier from history the provider had already cached. On the Coordinator (`coordinator-1a39…`, R47 to R48) that rewrote api-form message 613 of 644: the next request read 13,920 tokens and wrote 608,412 ($3.15 instead of about $0.26). **Decision:** withdrawal belongs to prefix rewrites only (above); the protected count is the cache-tracking sent prefix L1 and advanced compaction already honor. **Alternatives rejected:** a tail retraction notice (adds tokens and contradicts nothing the newer receipt does not already supersede); keeping in-place withdrawal for small carriers (any in-place byte inside the cached prefix re-bills everything after it). Specs: `test_todo_update_after_recovery_keeps_every_sent_byte`, `test_prefix_rewrites_still_withdraw_the_stale_carrier`.

At a task boundary, a policy-compatible completed model checkpoint supplies
an L1 protection floor until the live request history catches up. Ordinary L1
can still compact the new suffix. Explicit rewrites and the existing cloud
idle policy can reopen the prefix.

**Problem:** repeated composition reparses unchanged gateway receipts, while
message/list identity cannot prove that a receipt survived clipping or call
rebinding. **Decision:** each projection pairs the actual assistant/tool history
and consumes each declared occurrence once. Only receipt interpretation is
memoized, by exact immutable text chunks and direct/gateway kind, within the
current round, message list and normalized accepted checklist values. Failed
scans publish nothing; compaction candidates bypass the memo. Each successful
scan replaces its cache with only still-paired receipts, so retained entries
scale with admitted history and release with the task. Text chunks are borrowed,
not copied into another joined payload. No cache entry authorizes a tool.
**Alternatives rejected:** identity-only prefixes miss in-place edits; frozen
whole-history prefixes add overhead to ordinary reads. Pairing remains O(messages).

Measurement: Python 3.12, synthetic 128/2,048/8,192-message histories with 4 KiB
read receipts and identical public checklist projections. Warm gateway histories
improved by 8.9–9.8×; the 8,192-message case went from 31.20 to 3.50 ms. Direct
reads improved from 2.06 to 1.77 ms at that size. Traced retained allocations were
about 403 KiB for the gateway case versus 322 KiB previously, and 272 bytes for
direct reads versus 322 KiB. These are local component measurements, not live
request latency. Specs: the owning crate's test suite cover reuse,
in-place changes, partial batches, duplicate IDs, failure atomicity and candidate
isolation alongside the restoration suite.

### One provider-independent compaction owner

All new L2 rewrites use the local compactor, including public Responses and
Anthropic routes. Capability declarations no longer select a server rewrite or
skip the local economic gate. Outbound adapters emit no automatic provider
compaction controls; existing native compaction/reasoning items remain readable
for old checkpoints and their usage remains billable. This follows the owner's
2026-11-05 decision to use one verified path across models, instead of allowing
opaque provider summaries to bypass the continuation checks below.

Local L2 summary dispatch has its own stable, opaque cache/routing identity
derived from validated owner + conversation, bound to both dispatch affinity
and the prebuilt stream body; every exit restores the parent affinity, so
summary writes reuse their own prefix without delaying or overwriting ordinary
conversation settle state. Those entries share the existing one-hour TTL and
4,096-entry hard caps and add no worker, queue, or unbounded owner state.
Missing conversation identity keeps the legacy no-affinity path; an invalid
explicit owner fails closed.
### Durable adoption and Continue

**Joint L1/L2 projection.** Problem: ordinary L1 protects already-sent cache
bytes, but L2 planned its replacement from that same bulky projection. Decision:
L2 runs the existing deterministic L1 transforms on a detached candidate with
the cache fence lifted, then selects whole semantic source units from it. The
newest unread tool batch, active skills, user intent and provider-required
reasoning keep their existing protections. Unchanged messages retain their
identity. The summary receives the original observations for the selected
units, so preprocessing cannot replace error or mutation evidence with a short
preview. The archive and coverage likewise describe the original request.
Preparation emits no L1 events, writes no artifacts and changes no task state;
only the existing successful L2 adoption publishes the combined result. Empty,
failed, cancelled, over-budget and uneconomic candidates preserve the original.
Explicit L1 ablations remain respected. There is no additional model call,
trigger, hot-tail knob or retry budget.

Scoped project guidance is retained according to the same remaining tool targets
used by its restoration owner. Root rules and guidance for retained work remain
verbatim; verified inactive directory sections leave the candidate, including
mixed carriers. Unknown provenance stays intact. Restoration and economic
measurement use that same scope projection, so inactive rules are neither
re-injected nor charged as an imaginary restore reserve. The next access
reacquires them through ordinary project guidance. Alternatives rejected:
eagerly mutating the live prefix before summary success; summarizing L1 previews
instead of original execution evidence; retaining every historically acquired
rule forever; and changing cache thresholds to compensate for these boundaries.
Specifications: the owning crate's test suite and the
project-guidance delivery/retirement tests.

Frozen-request measurement (47 messages, original 109,921 local estimated
tokens; archived summary reused, acquired guidance scopes reconstructed from
the archive): the original accepted projection is reproduced at 74,520 tokens.
Scope retirement reduces it to 29,372; scoped-rule material falls from 50,987
to 5,839. L1 alone leaves this particular text-heavy fixture unchanged, and its
formatted summary history stays at 6,603 locally counted tokens. Local
projection medians were about 10.5 ms before and 16 ms after; provider latency,
storage and final request recomposition are excluded. These are message-view
measurements, not the UI's calibrated full-request count or a measured reduction
of the 42-second provider call. In the synthetic 18-image-round regression,
joint planning reduces selected summary source messages from 28 to 20, formatted
history tokens from 1,078 to 770, and the retained projection estimate from 3,479
to 2,105 while preserving the newest unread batch and original summary evidence.

**Local L2 ownership.** Problem: one entrypoint mixed source selection, economic
eligibility, summary fidelity and final window checks with durable adoption.
Decision: `_layer2/_source_plan` returns whole source units and output reserve;
`_candidate_policy` distinguishes preflight cost from paid-summary accounting
and future adoption cost; `_summary_acceptance` validates critical state and
fits optional recovery hints; `_projection` shares retained-shell construction
and candidate convergence. `_compact` alone orders generation, cancellation,
archive creation, accepted receipt persistence and model-view adoption. Named
ports bind its existing injected policies; phase records are per-call values,
not another durable state machine. Phase diagnostics keep the established
`_layer2._compact` logger so existing listeners still receive every decision.
Alternatives rejected: moving the full function
unchanged, hidden imports back into the entrypoint, or independent persistence
owners in each phase. Frozen-source comparisons require identical messages,
metadata, owner state, usage and ordered side effects before component clocks.

Economic eligibility estimates run only for proactive compaction. Manual and
hard-window compaction still enforce source preservation, fidelity, capacity and
durable adoption, but do not scan cold history or restored snapshots for unused
return-on-cost estimates. Paid summary usage remains accounted on every path.
The resident Rust engine records provider-reported L2 tokens once in the
owning attempt's `round_usage` stream with tag `SUMMARY`. The same attempt's
settlement includes those tokens even when the returned summary is incomplete
and cannot be archived or applied.
Keeping those scans on mandatory paths adds history-sized work without changing
their admission decision; sharing the candidate policy keeps the economic path
and its conservative restoration reserve intact.

**Unverified-pricing deferral.** Problem: most proactive declines lack verified
main-route pricing, yet each first built the journal-backed turn diff and
selected a summary route, about 70% of a deferred attempt's wall time in a
production profile. Decision: without verified
main-route rates for the current prompt (`main_route_pricing_verified`, the
lookup behind `pricing_known`), payback is infinite for every candidate and
route. One per-attempt verdict therefore skips both steps and declines through
the unchanged `cache_negative` branch: same message, retry floor and witness.
The decline line reports `route_reason=main_route_pricing_unverified`; the plan
reserves no diff text for a continuation never built, so a diff that alone
would exhaust the plan now defers instead of refusing. Priced input keeps the
full path, including an unpriced resource summary route; forced, hard-window
and dispatch-guard attempts never consult the probe. Alternatives rejected:
per-task route memoization (input size and credential health vary by round;
the cost is routing-document normalization owned by `packages/tofu-model-routing/`), a
candidate-free retry floor for unpriced declines (changes later attempt
timing) and a bounded turn diff kept in the plan (its first section is
unbounded and owned by `commit_round`). Spec:
the owning crate's test suite.

**Summary request ownership.** Problem: evidence formatting, routing authority,
credential cleanup, transport completion and usage accounting shared one large
closure. Decision: `_summary_input` assembles owner-scoped receipts and bounded
evidence; `_summary_transport` keeps provider-work observations and call usage
for one logical summary. `_summary` retains route/quote revalidation, the
credential lifetime and final budget settlement. It passes the current authorized
route into each transport attempt; credential requalification still requires a
proven unsent failure. Typed stream verification, paid incomplete usage,
parent affinity/pin restoration and the original diagnostic stream remain shared.
Alternatives rejected: module-global transport state can mix concurrent owners;
separate streaming and chat retry policies duplicate the dispatch authority;
moving credential cleanup into transport hides failures from budget settlement.
The summary-routing, credential-failure and route-cleanup tests specify these
boundaries.

**Window-sized summary passes.** Problem: human evidence is never elided, so
the composed summary request had no bound tied to the summarizer. A cold
rebuild of a long transcript could exceed the route window; the request was
dispatched anyway, refused, and mandatory admission failed with the source
intact. Decision: `_summary_input_token_capacity` names the external limit
(the window's usable context minus receipt output and summary system prompt;
the char budget is derived from it). When the composed request exceeds it and
no optional-rewrite quote binds a single request, `_generate_rolling_summary`
splits the history into consecutive window-sized slices
(`next_summary_pass`) and summarizes them in order. Each pass is a complete
authorized summary with its own route, budget key and settlement; its receipt
becomes the next pass's prior receipt, as a later compaction carries an earlier
one. Slices end on message boundaries and never open with orphaned tool
results. A single user message too large for any request is split verbatim at
whitespace, both halves marked, so every human character still reaches a
summarizer. Pass count follows the evidence size; usage and call rows
accumulate in one usage record. A failed or cancelled pass preserves the source
under that pass's settled failure; fixed evidence that cannot fit beside one
part is refused without dispatch. A fitting request keeps its single,
byte-identical path. Alternatives rejected: eliding old human text violates
the verbatim-evidence rule; head deletion is refused for live tasks; a fixed
pass or chunk count is a tuning knob; a map-reduce of independent chunk
summaries loses the ordering a rolling receipt keeps. Spec:
the owning crate's test suite.

**Problem:** a long archive exceeded native ordinary literal limits; adopting a summary after failed archival left Continue rebuilding cold history and hid the compaction marker. Startup compaction also lacked a zero-tool-prefix witness. **Decision:** native archive bodies use their declared 64 MiB blob budget and a compact, digest-bound outbox; ordinary literals keep the 8 MiB budget. For a Turn-bound task, the accepted post view and receipt commit before model-view adoption. Create/update failure retains the original input, emits an explicit failed compaction fact without an archive link, and stops provider dispatch. The pending compacting phase stays visible before an archive exists. An empty tool prefix is a valid startup witness. A suspended task saves its bounded working view through the same owner-scoped archive repository, including delivered background context and exact tool receipts (see "Interrupted Turns resume their exact working view"). This checkpoint retains the original audit snapshot, makes no model call, emits no fictitious compaction, and follows the existing archive retention limit. Owner, Turn, history, policy, media and complete tool-prefix checks still fence restoration; changed or unproved input rebuilds rather than weakening those fences. Current logical-Turn loaded Skill batches remain verbatim through L1/L2; older Turns remain eligible for normal compaction. **Alternatives rejected:** raising all native literal limits broadens unrelated operations; adopting unsaved summaries breaks recovery; hiding pending or failed work makes repeated summarization invisible; relying on a tool-count watermark alone loses late background evidence. Specs: `test_continue_working_context`, the cross-backend large archive/restart producer test, and `test_visual_continue_compaction`.

**Archive summary representation.** Problem: the source-derived continuity packet belongs in the accepted handoff, but appending it to the archive's 200,000-character `summary` field can reject an otherwise small post view. Decision: automatic and manual accepted archives persist only the narrative in `summary`; the exact complete handoff, including its digest-verified continuity packet, stays in `postMessages`. The receipt's `summary.chars` describes that complete handoff. No continuity observation is clipped and no storage limit changes. Create/update failures retain the original source and preserve an underlying `StorageError`'s code, message, retry class and operation identity instead of converting every rejection into retryable `database_unavailable`. Alternatives rejected: truncating continuity loses required execution evidence; widening the summary limit duplicates the complete handoff in two archive documents; an archive-only fallback without the packet makes Continue lossy. Specifications: `test_unified_continuity` and the real SQLite/native archive/restart case in `test_continue_working_context`.

**Archive messages budget.** Problem: a Turn without a completed-Turn continuation rebuilds the full history, and for a long-lived Coordinator that pre-compaction snapshot grew past the native `compaction_archives.maximumDocumentBytes` (64 MiB; 8,393 messages, about 6.07M estimated tokens). The engine refused it as an opaque `database_protocol_error`, the create path swallowed that typed cause, and every Turn failed after paying for its summary with a retryable "Retry to continue" that no retry could pass. The engine also bounds a whole archive read (messages, metadata, summary and receipt) by the same 64 MiB, as one storage.v1 frame bounds a whole request or response, so a snapshot packed to the bound is unreadable or, on SQL, unwritable. Decision: `_archive_transcript` measures each message with the storage encoder (`encode_json_value`, the bytes both clients send; the engine's canonical re-encoding is never longer) and archives the snapshot unchanged while it fits `ARCHIVE_MESSAGES_BUDGET_BYTES`: the document bound less the declared maxima of the summary (200,000 characters at the 6-byte `\u00XX` worst case) and receipt (32 KiB) written after creation. A larger snapshot is archived as one leading `role:"system"` boundary notice, whose `_compactionArchiveBoundary` records total, omitted and archived counts, omitted and snapshot bytes and the budget, followed by its exact newest suffix that fits. The source list, the model input and the task-local trajectory record stay complete, and `msgsBefore` keeps the full count. Archive creation raises the authority's typed `StorageError`, so a deterministic refusal keeps its code and retry class. A read can still exceed the bound only when a near-maximal summary consists mostly of such escapes. Alternatives rejected: raising the bound again (it was already raised from 8 MiB, and a growing history crosses any constant); refusing or skipping the archive (wedges the conversation, or adopts a summary without its durable post view); splitting one archive into parts (an engine, IR and reader change across owners). Specifications: `test_compaction_archive_bound`, including both real authorities.

Accepted L2 work emits `phase=compacting` before summary I/O; declined preflights stay silent and archive completion retains its durable boundary.
Every announced beat ends in exactly one fact: the receipt row, a failed row, or, for a candidate declined by post-summary economics, one `compaction_done` whose receipt `status` is `declined` (no archive), which the Turn fold turns into no row. The fold keeps at most one in-flight start per producer because L2 attempts are sequential: an earlier start still open behind a later compaction fact is re-paired with the settled receipt directly after it when that receipt witnessed no boundary, and dropped otherwise. This runs on the next start, receipt or terminal, so rows folded before the rule heal too. **Problem:** one candidate declined after its summary left its beat open (mw1sawbtu8xr3h), and pairing only a unique open start then stranded every later beat as "compressing" with its receipt at the producer start. **Alternatives rejected:** a failed row misreports a deliberate decline as a fault; a visible declined row needs new receipt vocabulary for an expected no-op; a start/receipt correlation id changes every producer and the event contract although sequential attempts already order them. Specs: the stranded/declined start cases in `test_turn_activity_timeline` and `test_auto_realized_low_yield_candidate_is_not_committed`.
A summary generated inside a live task turn shares the turn's abort signal:
when the task dict carries the runtime `aborted` flag, generation streams
even without a UI delta callback so the transport watchdog interrupts it
mid-flight, an already-aborted task skips the paid call entirely, and an
abort never falls through to the text-tier retry. Synthetic task dicts
(manual /compact, standalone callers) keep the non-streaming dispatch path
unwired.
Default task-owned summaries use a separate request-owned owner/tenant route.
Known-price organization-billed paid APIs rank before the owner's
subscription/OAuth/local resources, which a paid main that fits the summary never
borrows; each class ranks cost first, then highest AA. A route without its own
rate card is priced at its model's maintained price, and there is no summary cost
ceiling; subscription marginal cost remains unknown. Preflight does not resolve
secrets. Dispatch binds the planned catalog revision/identities, mints only one
candidate with no widened fallback, nests/restores the parent provider scope and
cleans credential references after complete-output accounting. The parent Codex
pin does not override a selected paid provider. Complete output and durable
adoption checks remain unchanged; no route failure licenses source deletion.
Scope, evidence, opt-out and ranking semantics live in
[AA-cheapest compression-first routing](CONTEXT_BUDGET_POLICY.md#aa-cheapest-compression-first-routing).

**Summary identity consistency — Problem:** task registration represents an
absent tenant as an empty string, while `PrincipalContext` represents it as
`None`. Comparing those representations literally rejects ordinary personal
tasks before summary dispatch, leaving an overfull request unable to compact.
**Decision:** the summary route check compares through
[`lib.identity.tenant_scope`](IDENTITY.md#absent-tenant-scope), which treats
these two absent-tenant values as the same scope; explicit tenant names, owner
identity and provider pins must still match. Identity refusals settle the existing summary attempt with
`summary_route_revalidation_failed`, retain the specific conflict reason in
route metadata and logs, and preserve the source without provider dispatch.
**Alternatives rejected:** removing the tenant check would allow conflicting
identities; changing the public principal representation would affect unrelated
owners; an unsettled early return loses the actionable cause as `summary_failed`.
Specs: `test_summary_routing` and `test_summary_completion_policy`.

### Complete summaries without a wall-clock deadline
**Problem.** Short timers can discard useful slow work or trigger lossy recovery;
clipped or provider-truncated summaries cannot safely replace source context.
**Decision.** Elapsed time is telemetry: legacy `summaryBudgetSeconds` values
(including zero) impose no deadline. Waitable upstream failures use the shared
dispatch recovery policy, without a summary-specific attempt ceiling or detached
worker. Owner Stop and terminal transport failures remain effective. Failed
identical requests latch against repeated cost; changed evidence/route changes
the request digest.
Completed late output is accepted normally.
Owner Stop is rechecked after final post-summary measurement; it withdraws any
current credential-failure projection and follows the existing cancellation path,
never login-recovery diagnostics or another main dispatch. A stopped task cannot
reconstruct earlier credential authority from a still-held usage projection.
Only nonempty provider-verified normal completions can become candidates.
Length-limit, filtered, tool-call and unverified endings are rejected, including
nonstream calls. Complete output is never clipped to the nominal summary target.
Critical evidence validation precedes replacement; the recent tail is not silently
truncated to make candidates fit. Live/transient failure preserves source messages.
Mandatory admission refuses overfull prompts rather than using partial summaries
or head deletion. Explicit utility recovery remains separate; complete candidates
can still fail fidelity, reduction or optional economics checks.
Preflight and dispatch share output-capacity headroom, separate from priced output.
Preflight never prices output as input; dispatch revalidates the exact prompt and
refuses spending if its route changes or its quote exceeds the approved allowance.

**Safe failure facts and joined cleanup.** Problem: a typed 429/5xx/auth failure
was flattened to `summary_dispatch_failed`, and a caller's already-handled Python
exception could hide this summary's own teardown failure. Decision: the existing
failure/attempt owner projects established codes and only explicit typed HTTP or
dispatch-budget facts; provider messages, arbitrary exception attributes and
inferred retry counts never enter receipts. Empty/non-text complete output is
`summary_empty`; partial/unverified completion is `summary_incomplete`. Generic
diagnostics are display evidence only: credential recovery still requires the
strict unsent shape, matching whole-attempt ingress and the original issued
projection. Teardown permits adoption only after joining; an invocation-local
propagating-error flag preserves genuine fatal/control exits without inheriting
another frame's `sys.exc_info()`. A failed archive creation that returns no ID
keeps its owner's single terminal receipt and original unchanged token/message
counts rather than inventing a zero-sized source. Alternatives rejected: parsing
provider bodies, treating every failure object as credential authority, adopting
text before cleanup and fabricating failure snapshots. Specifications:
the owning crate's test suite and
the owning crate's test suite. These facts add no summary
rate-limit ceiling or timeout; the shared dispatch policy below remains unchanged.

Usage is recorded even for rejected/failed attempts. Receipts distinguish generation
from adoption, show measured route capacity/prompt/reserves/economic target, and identify
the summary route/API-equivalent USD estimate. Unknown usage/prices never mean savings.
**1-hour cache writes (2026-10-23).** Problem: summary call costs kept
`pricingSnapshot.rates.cacheWrite1hMul` but dropped `cacheWrite1hTokens`, so a receipt
could neither show which writes paid the 1-hour rate nor recompute its amount.
Decision: priced calls and validated stored rows carry the count emitted by
`lib.cost.compute_cost`; a stored count must equal the engine's share of that call's
usage, and rows priced before 1-hour rates existed carry none and stay valid evidence.
Rejected: deriving the share from receipt usage (no TTL breakdown) or repricing stored
rows. Spec: the owning crate's test suite.
Logs expose identity, reasoning length and first-text latency, never reasoning content.
**Rejected.** A 60/120-second deadline, clipping, pricing-as-capacity or destructive
live recovery improves apparent latency at the expense of state. Executable specs:
the owning crate's test suite.

**Waitable summary dispatch.** Problem: the summary caller imposed a two-response
429 budget on the common dispatcher. A temporary TPM limit or gateway outage
therefore became `summary_dispatch_failed` before the selected route could recover,
even though ordinary model dispatch would keep waiting. Decision: summaries use
the common dispatch policy for rate limits, gateway outages and temporarily
unavailable routes. With its default policy they retain the admitted request and
credential grant until recovery or owner Stop, including quoted working-set
summaries, manual compaction and transient invocations. Provider cooldowns and
cancellable waits remain owned by dispatch; no summary retry loop, timer, new
setting or alternate-model purchase is added. Explicit operator escalation and
terminal billing/authentication/protocol failures retain their existing semantics.
The original route/quote, complete-output validation, paid-usage accounting and
joined credential cleanup still govern adoption. Alternatives rejected: increasing
the arbitrary attempt count merely postpones the same failure; reselection during
a quoted rewrite changes the authorized spending; ignoring the exception or
installing an incomplete summary invents success. Specs:
the owning crate's test suite exercises real dispatch and
slot recovery across repeated 429/503 responses, source preservation, exact quote
identity, accounting, accepted compaction receipts and Stop during provider cooldown.

**Unsent summary route refusals.** A known bad secret, invalid
endpoint, or a billing stop between plan and slot admission must not strand a
required compaction when another authorized route can run it. The dispatcher
reports selection exhaustion as a typed, zero-send route failure. On an
unquoted default-policy summary, a candidate-local mint refusal or zero-send
slot refusal excludes only the exact deployment/credential witness and asks the
same owner compiler to rank the remaining routes at the same authority revision.
Such checks are bounded by the initial authorized witness supply, not by the
separate summary dispatch-attempt bound. They produce a safe refusal log, not a
transport-attempt receipt. Otherwise a refused alias could use the entire
transport allowance before an authorized route even sees the request. If
recompilation proves that no auxiliary witness remains usable at the same
revision, a verified original parent group may summarize once under its
original pin and strict model. Its reachable slots must fit the composed input
and summary output; the request is clamped to their common allowance. Missing
supply evidence, stale witnesses, quotes, owner/storage failures, cancellation,
and uncertain or observed provider work cannot authorize this fallback. The
original input, economic policy and joined cleanup still apply; masked key
hints never grant or reject a route. Recovery usage is priced from the actual
selected slot's issued Offering card at observed usage, not an estimate for the
parent group or a model-table substitute. Missing exact pricing stays unknown.
Specs:
the owning crate's test suite.

### Credential-outage robustness and authentic failed-attempt settlement
**Problem.** When the owning subscription's shared credential cannot be read
(`LocalRequestPreparationError` wrapping `SubscriptionCredentialUnavailableError`,
e.g. `codex_command_unavailable`), the L2 summary previously abandoned its first attempt, so a
long conversation over the working-set threshold deadlocks: every round-start
`working_set` compaction archives + emits `COMPACTION`, fails the summary, and
returns False, then the dispatch-guard admission pass repeats the summary and
raised the admission refusal as a fatal error. The failed attempts also left no
terminal fact, so the UI showed two stuck `running` "compressing" ghosts with
meaningless durations (the muu1klptjtwd3t incident).
**Decision.** Four scoped changes, none of which weaken the lossy-recovery
invariants for live/transient tasks:
1. Summaries reuse the main request's bounded credential-recovery owner for
   proven transient failures before provider ingress: at most three attempts
   within 30 seconds, preserving the exact payload, model, provider pin and
   approved quote. Cancellation interrupts backoff; permanent credential faults,
   local payload defects and observed provider work never retry. An alternate
   model name is insufficient authority to move a pinned or quoted summary.
   An unquoted request-owned auxiliary summary may then independently recompile
   another credential source, with at most three qualified routes in the same
   SummaryBudget. An unsent sign-in requirement (`SubscriptionLoginRequiredError`,
   e.g. a Codex login whose refresh was rejected) skips the same-login retry and
   requalifies the same way, but is never availability evidence. Full owner/tenant/revision, parent identity, policy, capacity
   and paid-quote checks remain in force; the previous group closes first.
   All transport attempts must be free of observed ingress/work, not merely
   the final local exception. Exact-source exclusions stay local to this
   auxiliary request. If nothing independent qualifies, one bounded attempt
   on the task's own authorized main route follows, unless every slot of that
   main shares the failed Codex resolver. Details and expiry are in
   [compression-first routing](CONTEXT_BUDGET_POLICY.md#aa-cheapest-compression-first-routing).
2. Explicit legacy utility callers may opt into deterministic `_head_truncate`
   when a summary cannot run and the conversation exceeds the usable window.
   The dispatch-guard trigger grants no additional permission. Live/transient
   bounded tasks keep their no-lossy-recovery discipline; the proactive
   `working_set` pass keeps its summary-only economic path. Head truncation
   scans eligible units once and publishes the retained projection once, rather
   than rescanning protected rows and shifting the list on every drop. The
   protected floor, oldest-first order and whole-tool-round semantics are unchanged.
3. A failed `working_set`/`window`/`dispatch_guard` attempt settles as one
   terminal `compaction_done` whose receipt carries `status='failed'` and the real
   `outcomeReason`, bridging the live phase row through the existing reactive
   archive seam so the frontend renders an honest failed compaction row instead
   of a ghost. Reactive/backfill/heal and deterministic-recovery paths keep their
   own terminal accounting and are untouched.
4. The canonical receipt adds bounded `summary.failure` and `summary.attempts`
   fields: at most three routes, allowlisted source/availability reasons and
   known ingress facts, never raw errors, credentials, source references or
   request digests. Final admission attaches the existing typed subscription
   cause only from the current issued in-process SummaryBudget projection.
   Copies/JSON can retain diagnostic data but cannot acquire that authority.
   Cancelled, malformed, stale or prior-ingress evidence cannot project an
   overall unsent login outage; later cancellation, fatal exits and teardown
   defects withdraw earlier credential causes. Generic pipeline faults remain
   internal. When all qualified sources are unavailable, live/transient
   history stays unchanged, and an overfull main request is never built/sent.
   Physical headroom may still defer optional compaction under the same safety
   and output-reservation checks. Metadata is not authorization to rebind an
   account or delete source history.
`llm_fallback/_call` applies the same discrimination: a subscription-credential
outage rotates like any primary-model failure (and permits pool rescue), while a
payload defect still refuses rotation.
**Rejected.** A deterministic *summary* last resort for live tasks (violates the
"source must survive a failed summary" invariant that `bounded_summary_task`
encodes); blanket rotation of every `LocalRequestPreparationError` (replays local
payload bugs across the pool); settling every failed attempt (double-counts the
reactive path's own receipts). Executable specs:
the owning crate's test suite (real compiler, mint,
transport observer, compactor and ROOT refusal boundaries), and
the owning crate's test suite.

### Recoverable admission refusal (2026-11-27)
**Problem.** A conversation whose durable raw transcript had crossed 1.55M
tokens dispatched under a 500K-window model. The model-switch invalidated the
prior route's compacted working checkpoint (provider continuation state cannot
be replayed across models), so the dispatch guard correctly forced an L2
summary. The auxiliary summary route rejected the request with HTTP 400
`effort: cannot be represented by anthropic-messages`; the only strict-model
slot was excluded, the summary ended `summary_dispatch_failed`, and
`enforce_dispatch_prompt_limit` raised `ContextCompactionError`. That class
classified as `internal` + `retryable: false` and settled the owner's Turn as
`task-fatal`: one repairable payload rejection consumed the message, although
history was intact and no main-provider request had been sent.
**Decision.**
1. The request-repair owner types that gateway 400 as one optional parameter
   (`effort` → `reasoning_effort`; see `docs/modules/llm_io.md`), retries the
   same summary once without it and learns the route-scoped omission. The
   unrepresentable control is the cause; excluding the only route and killing
   the Turn was the wrong repair.
2. When the summary still cannot bound an over-window prompt, the refusal is
the typed `context_compaction` envelope: `warning`, `retryable: true`,
   `providerReached: false`, `failureStage: context_compaction` and the bounded
   summary failure code as `reason`. It is not an internal defect.
3. The existing whole-turn auto-retry re-runs the Turn under its existing
   bounded budget and backoff (`disableAutoTurnRetry` / `autoTurnRetryMax` stay
   the only policy). A repaired summary therefore lets the same Turn progress;
   a genuinely persistent failure surfaces as a readable, manually retryable
   warning after the same finite budget. No new counter or threshold exists.
4. Live/transient source stays untouched. Deterministic head truncation is
   still refused for live tasks by `bounded_summary_task`; nothing is dropped
   to make the retry succeed.
**Alternatives rejected.** Head-truncating the live history (destroys source
and contradicts the "source survives a failed summary" invariant); classifying
every `internal` error retryable (replays real defects); a compaction-specific
retry loop (duplicates the bounded whole-turn owner); requalifying another
model for a payload verdict (the same unchanged body fails identically).
Specs: the owning crate's test suite and
the owning crate's test suite.

**Utility settlement ownership — Problem:** successful and no-progress utility
recovery duplicated archive updates and completion events, making usage, scope
and outcome fields prone to drift. **Decision:** `_layer2/_compact` keeps
admission, pre-mutation archival, cancellation and mutation in the coordinator;
one local settlement helper publishes the chosen outcome. Only successful
recovery supplies a detached post snapshot; no progress remains a failed
receipt. Missing archive identity emits no completion, and receipt-write and
event-publication failures retain their independent best-effort behavior.
**Alternative rejected:** routing cancellation or model-summary adoption through
that utility helper would conflate their distinct persistence and failure
contracts. Executable specs: `test_compaction_fallback_dispatch_attribution`
and `test_compaction_handoff` under the owning crate's test suite.

**Auxiliary teardown ownership.** `ExitStack` consumes a failed callback, so
one failed physical detach could otherwise leave a credential-bearing slot
callable after its request ended. The summary owner fences only its issued
slot objects before release and joins one retry of the existing idempotent
disposer when the group is still incomplete. The first cleanup failure remains
visible, prohibits adoption/requalification, and withdraws credential-outage
authority; owner Stop still settles as cancellation. Persistent failure stays
explicit and uncallable, not an unbounded retry. Rejected alternatives: replaying
model work, changing global credential health, or swallowing release failures.
This control assumes physical release can fail before disposal commits; remove
it when the shared disposer guarantees atomic release or owns equivalent bounded
joining. the owning crate's test suite covers transient
and persistent detach failure, success, outage, fatal exit and Stop.

Opaque reasoning is never locally tokenized as if ciphertext length were model
tokens. The counter starts from the previous provider-measured input, charges
the visible changed messages at the measured bound, and adds the
provider-reported hidden-thinking count once when an added message actually
replays encrypted Responses reasoning or Claude `redacted_thinking`; that
reserve is kept even when the measured cold bound is tighter, because no local
bound sees ciphertext. The next successful provider input measurement then
replaces that reserve. For Anthropic native compaction, billed aggregate usage
and effective post-compaction prompt size remain separate fields so cost and
context safety do not borrow each other's semantics.
Turn-native manual compaction persists one canonical public `compaction` block
through the Sidecar operation. Private runtime markers are never transcript
authority; the read-only legacy projection adapter reconstructs the v1 marker
fields for old consumers without a second stored representation.
The first real user anchor and required system/project policy remain available
after compaction. Tool-call/result pairing is derived only from the adjacent
assistant/result run; duplicate IDs pair by occurrence. Orphans remain
unpaired, so a later success can never authorize or relabel an earlier call.
L1's ordinary tool-result hot tail is the intersection of a 40-result ceiling
and a 48K estimated-token ceiling. Its ordinary pass never edits what the previous
request sent, except that request's last tool step when the exact next-request price
admits it ([sent-prefix admission](modules/context_engineering.md#l1-sent-prefix-admission)),
and always protects the newest complete tool-call batch, even when that batch alone
exceeds 48K. Older reconstructible results become request-local placeholders;
their durable tool results and artifact references remain untouched. The opt-in
`adaptive_hot_tail` experiment is not a second default authority.
Assistant tool-call turns omit empty `content` (`''`, JSON `null`, `[]`,
whitespace-only) at `_strip_empty_text_blocks` and again in cache Phase 0.5.
Present vs absent `content` is canonical-invisible but byte-divergent, so it
rewrites the GLM/Anthropic prefix cache every round. Specs:
the owning crate's test suite.

Structured plain text separators are not phantom empty content: the shared
`llm_sanitize.text_blocks` authority folds exact spaces/newlines/tabs into a
compatible neighbor before strict-provider emission, without moving bytes
across cache/signature/opaque/multimodal boundaries. All-blank content still
heals/omits as above; ordinary single-string reports remain unchanged. Specs:
the owning crate's test suite. Alternatives rejected:
keeping standalone blanks restores HTTP 400s; guessing spaces in saved messages
rewrites evidence and identifiers. `swarm_messages_v1.json` requires readable
authored prose, while message storage/injection preserve exact submitted text.
Image-bearing placeholders name the durable recovery reference when one
exists: retained owner-scoped media (`tofu-media:<id>`) is rewritten to the
`att_media_<id>` form that `inspect_image` resolves through the attachment
authority, so a compacted screenshot stays re-inspectable instead of
degrading to "re-call tool". The fallback wording is kept only when no
durable reference exists. Text lanes never serialize a screenshot envelope:
`budget_tool_result_v2` and programmatic result capture degrade a
`__screenshot__` dict to its text fallback plus the same durable reference,
so raw base64 can no longer spill into paged artifacts.
### Historical evidence, live requests and execution continuity
`compaction/_history` owns human-source classification and historical user carriers. A provider's `role=user` alone does not prove a human request: runtime meta blocks, virtual-user directives and ordinary inbox notifications are not human steering; explicit operator/human steering remains eligible. The opening request survives as **historical evidence**, not as the default current ask. Earlier selected requests from the folded region use one bounded policy across repeated compactions: newest-first under 4,096 estimated tokens and eight messages, then chronological rendering, with the opener separately protected. Historical users in protected execution shells have a separate preservation allowance; the receipt's retained-user count includes both regions. Full request accounting includes every carrier and its wrapper. Selected strings retain full text and boundary whitespace, including distinct equal-text occurrences; multimodal content blocks remain intact. Unselected originals remain in the transcript/pre-compaction archive. Request-local carriers use producer-owned `_retainedUserHistory` metadata for reselection and visible `<retained_user_messages>` attribution for providers that strip private fields. The version remains private metadata, not prompt prose. Legacy trusted carriers remain readable; pasted user XML never proves producer identity. Adjacent trusted carriers coalesce into one historical region without crossing human/execution boundaries or deduplicating equal text. One full explanation appears in the first carrier of the rebuilt projection; other carriers retain balanced tags and per-entry historical labels, not another copy of the long guidance. Surviving assistant/tool rows remain in causal order. Emergency image stripping also updates request-local typed history; rebuilding cannot restore stripped payloads (the owning crate's test suite). The explanation marks history as non-live, later human steering as controlling, and existing scoped authorization as preserved without new approvals. Automatic L2 and manual `/compact` select one chronological complete tool-round suffix **across user turns**, not a fresh allowance per assistant. The count is a maximum under the preservation-token budget; enclosing user/assistant shells are charged too. The newest complete real execution batch survives even when it exceeds that budget. Synthetic receipts cannot displace real execution; incomplete rounds are not relabelled complete. Emergency whole-message removal protects the latest human and real batch; oversized irreducible carriers cause admission refusal. Single-result byte recovery may shorten reconstructible execution text with an explicit elision marker, never the required handoff. The receipt is fallible working state: objective, constraints, verified work, current state, blockers and next steps. Its **Objective** is model-authored from verbatim human evidence; summary-input elision removes non-human prose, not human text. A missing/blank Objective stays unresolved, never falls back to the opening request. Continue/no-ask instructions retain their scope, later stops or replacements win, and assistant proposals cannot become approval gates. The advisory autopilot pin is updated only from an accepted receipt. Manual compaction freezes its read set before summary generation, reconciles unchanged folded prefixes with concurrent tails, and suppresses repinning if the accepted human read set changed. This is not a new authorization store. **Ruled Out / Dead Ends** retains verified negative conclusions with proof and retry boundaries; pending steps cannot re-propose them without superseding evidence. If all routes are ruled out, report the blocker. The newest typed handoff, complete adjacent legacy `context_compact` pair, or manual summary is carried forward under a bounded budget; chronology, not format, chooses it. Automatic L2 also supplies the latest completed assistant wrap-up from the full source. `_layer2/_summary_evidence` supplies adjacent occurrence-local tool observations: every occurrence in the selected source, under the one summary-input budget, with 4 KiB per-row previews. There is no independent newest-message/call/row prefilter. Parsing caps at 32,768 characters; non-text/encoded bodies are omitted, previews use bounded head/tail samples, and oversized identities are omitted whole. All wrappers/observations enter the existing summary-input budget; human text is never silently elided. Calls express intent, missing/partial results cannot prove completion, and omitted observations are not verified negative evidence. The prior narrative occupies one slot and its verified continuity packet is extracted separately, preventing recursive copies. Every summary receives the source-derived continuity state described below. The opt-in `evidenceLedger` flag only controls extra raw-result archival, never summary quality or retention policy. All are fallible evidence; newer execution wins. Specs: the owning crate's test suite. No new store, worker or I/O. Without a recognized live receipt, load only the newest owner-scoped archive summary metadata, never the archived transcript. Text-only route switches retain compacted state and its private provenance if non-route policy matches; v2 `modelRef`, preferred provider and routing are route identity. Manual compaction keeps selected human Turns/identities, never fabricated users. Reload groups consecutive users before the summary into one historical carrier; recent exchanges remain ordinary dialogue. CAS/archives use raw Turn space, never indices from expanded model messages. The receipt targets 800–1,600 tokens with an advisory 2,200-token size budget; reconstructible `data/tool-results` paths never become durable working files. Tofu adopts summary-last placement, not Codex `compact.rs`'s full rewrite: execution tail, typed provenance, immutable Turns and append-only context survive.
### Source-derived continuation across repeated folds

**Problem:** model prose could omit completed checks and pending work, and an
incorrect capability prohibition could survive many summary generations. The
former newest-16-row prefilter discarded older observations even when the outer
request budget had room. A keyword-overlap guard only protected the opt-in
Adaptive branch and could neither prove semantics nor preserve omitted evidence.

**Decision:** `_continuity` owns one rebuildable packet defined by
`contracts/compaction_continuity_v1.schema.json`. The model writes fallible prose;
the runtime appends the exact current checklist and source-attributed observations
of folded tests, errors, mutations, agent/batch outcomes, changed files and
recovery handles. Hot execution remains in its original paired messages rather
than being duplicated into the packet. Only a later observed outcome of the
same invocation/resource identity supersedes an observation; an orphan result
cannot establish execution. Excerpts retain `sourceDigest`, `previewOnly` and
source/call handles. They are historical evidence, not current success claims,
new authorization, or global statements about unavailable capabilities.

The next fold reads the producer-stamped packet and verifies its digest and
compaction owner. The body appears once; private handoff/receipt metadata holds
only its digest. Manual durable boundaries rebuild to the same typed handoff;
Continue validates archived packets before reuse. User-pasted markup and ordinary
assistant prose cannot establish that identity. A damaged packet refuses adoption
instead of silently rebuilding an empty state. A legacy typed handoff without
a packet seeds from available canonical task tool rounds on its first new fold,
never by promoting old model claims. Later folds reuse the verified packet.
Human-goal precedence, selected
verbatim history, skill protection and archive recall remain with their existing
owners.

The complete packet is reserved before the paid summary call and counted again
with the final candidate. No entry-count cutoff, model-specific mode, retry loop,
new worker or durable store is added. Unchanged state is stable across repeated
folds. It does not certify semantic completeness, silently clip critical state,
or promise every model will make a correct next decision. Original Turns/archives
remain the exact recall authority.

**Folding a packet that cannot fit — Problem:** distinct observations, successes
included, only accumulate, and finite context cannot hold an unbounded state.
The earlier rule preserved the source and reported the floor, so once the packet
alone outgrew the admission target every later Turn of that conversation failed
before any provider request, for good (muu1klptjtwd3t, 2026-11-07: 1,302
observations rendered to 328k tokens against a 327.6k target refused as
`irreducible_prompt_floor`). **Decision:** only when the plan has reached the
smallest execution tail and the complete packet still cannot fit does
`_layer2/_source_plan` fold the packet's oldest observations
(`_continuity.observations_to_fold`; observations are ordered by latest outcome).
The newest that fit the plan's preservation allowance — the token allowance the
verbatim tail already uses — stay verbatim, and the tail is planned again under
that allowance. The summarizer receives the folded observations in a separate
section that tells it to carry their consequences in prose, the quote prices
that same request, and the accepted packet omits exactly those keys and counts
them cumulatively in `foldedIntoNarrative`. A packet that fits is never folded;
a floor that persists after folding (for example one oversized human message)
still refuses as `irreducible_prompt_floor`. A deterministic recovery receipt
(utility callers only) cannot absorb folded observations; they then survive in
the archived transcript alone. **Alternatives rejected:** refusing at the floor
(a permanently dead conversation); folding to the whole remaining target (the
next round re-enters forced compaction at once, one summary call per round);
folding at every compaction (discards evidence while the request still has room,
the loss the newest-16 prefilter caused); a fixed observation cap (a tuned knob).

**Cross-layer evidence:** L1 captures a source observation before replacing a
cold execution result. Its bounded excerpt remains visible; the occurrence-local
`_compactionObservation` binds that original record to the projected content,
adjacent call and compaction owner. L2 validates and folds the original record,
including its original digest, rather than treating a placeholder as a new
execution outcome. A later successful occurrence can retire the same invocation's
old failure even after L1. The metadata survives owned text replay/route changes
but is stripped from provider requests. It creates no second task ledger and
does not copy raw logs. Reconstructing a verdict from a first-line preview was
rejected because failures commonly occur at the end; retaining every full log
would defeat L1. Corrupt or foreign projections cannot establish evidence.

Recomposition at an accepted compaction boundary retires verified superseded
managed snapshots again after acquisition. A provider may have changed while
the summary ran; retaining both versions until the next L2 wastes the newly
created window and leaves contradictory instructions. The existing snapshot
owner removes only proven obsolete sections, preserving current siblings,
human text and ambiguous/unavailable replacements. Ordinary uncompressed rounds
keep their append-only cache behavior. Verify the complete L1 → L2 → composer →
final-admission/provider chain in the owning crate's test suite.
Its next-action evidence checks and wire-byte measurements are deterministic
contracts, not evidence of real-model task completion or latency improvement.

**Alternatives rejected:** making Adaptive the default (keeps divergent policy
and heuristic semantic acceptance); asking the same model to re-grade itself
(adds latency without independent proof); copying an entire ledger into private
metadata too (duplicate growth); blindly retaining a prior negative conclusion
(turns a local command error into a permanent ban); adding a newest-N limit to
hide growth (silently loses unclosed evidence).

**Verification:** `test_unified_continuity` exercises unreliable prose, 100
folds, outcome supersession, malformed/tampered/cross-owner state, exact budgeting,
manual rebuild, and the floor fold (planner, summary input, contract and carried
count). Provider, cancellation, archive/resume and manual CAS suites
cover the production boundaries. benchmarks/ (retired to git history) replays
frozen real archive inputs and captured summaries; it measures evidence retention
and packet size, not live model behavior or avoided task rounds.

### Replaying the model request

Checked Continue reuse and final-admission recovery follow [the coordinated budget contract](CONTEXT_BUDGET_POLICY.md#dispatch-recovery).

Compaction does **not** reduce every request to system + summary. Local automatic
L2 keeps required system/context, attributed historical users, a bounded complete
execution tail, the current human request, and one **runtime continuation handoff**.
`compaction/_handoff` owns request-local `_compactionHandoff` metadata
([machine schema](../contracts/compaction_handoff_v1.schema.json)) and placement. Its user role is transport, not human
authorship. Visible attribution says fallible state, not a new request, execution,
permission or completion proof; private metadata never duplicates the body.
The automatic carrier deliberately omits the manual `_isCompactionSummary` flag.

The resident Rust automatic and scheduled paths use the same historical user
selection before replacing a folded range. They record the selected entries
with the working-view checkpoint. A restart restores their provenance only
from typed entries that match the rendered carrier. Each summary request
omits the session tool catalog, while ordinary replies keep it. The
`compaction_working_view` integration tests exercise automatic and scheduled
compaction and the next reply after restarting the execution host with both
TofuDB and SQLite.

| Source boundary | Model-facing order after local restoration |
|---|---|
| Pre-turn: no real execution after the latest human input | retained history/execution → handoff → latest human → runtime context |
| Mid-turn: execution already follows the latest human input | latest human and retained execution in causal order → restored runtime context → handoff |

Phase derives **before folding** from source chronology, not API round, trigger
or fold `mode`. Legacy synthetic pairs and runtime attachments are not execution.
A late human correction/Stop starts a pre-turn boundary; a surviving mid-turn
handoff retains its phase. Open batches and orphan results defer lossy compaction
without paid summaries or mutation; legacy identity is positional, never borrowed IDs/objects.
The accepted candidate counts its complete handoff. Only an adjacent
composer-only suffix may move before a still-unconsumed mid-turn handoff; never
cross later human, assistant, tool or inbox events. After execution resumes,
positions stay stable. Repeats replace rather than nest handoffs. Cancellation
blocks adoption/fallback; existing pre-archives close as cancelled without a
post snapshot or accepted summary. Already-adopted receipts remain historical.
Pipeline/hooks/steps check Stop before starting later work; composer acquisition
checks again before adoption. Cancellation is cooperative, not rollback of earlier
accepted changes (the owning crate's test suite).

Old complete pairs/manual summaries remain readable; automatic compaction invents no tool execution. Archive `continuation.format=context_handoff`, `phase` and
`placement` record the model boundary; `roundNum`/event locates the operation in the UI timeline. These fields are not task or authorization authority. Provider
adaptation is a separate boundary: Chat Completions uses `messages`; Responses translates calls/results into `input` items; Anthropic uses
`tool_use`/`tool_result` blocks and a separate system field. Adjacent user rows may merge, but live text remains outside the visibly closed historical envelope.
Private marker fields are not assumed to survive onto the wire. Manual `/compact` uses its persistent assistant summary boundary rather than the automatic
handoff.
`python -B -m tests.compaction.test_compaction_history_wire` emits complete JSON through
real local compaction/`build_body`: a **synthetic offline fixture**; no model or database is called.
`test_compaction_history_providers` and `test_compaction_handoff` cover Chat,
Responses default/Codex and Anthropic, both phases, continue/no-ask/Stop, repeats,
recomposition, portable replay, cancellation, pairing and irreducible recovery.
An archive proves its recorded input/receipt, not dispatch. Label reconstructions.
Inspector `messages_snapshot` with `kind=request` mirrors prepared messages;
`snapshot_delta.rebuild_snapshots` restores dictionaries and reports degraded
missing/mismatched baselines. `kind=state` is a post-tool/final view, not a request.
Even sound mirrors strip diagnostic base64/select parameters, not all HTTP bytes.
### Inspecting the compaction result
`compaction-msg-list` defaults to the saved post view in original order and
navigates to its summary/recovery row without duplication. Role and producer
provenance are separate; one linear pass checks complete legacy batches, never quoted XML.
Copy/download share this projection and distinguish unavailable (`null`) from empty (`[]`).
The [archive API](contracts/API_CONTRACT.md) explicitly labels this capture boundary;
legacy missing snapshots are not reconstructed from current messages.

```text
request-local messages → L2 / final recovery result → saved postMessages → drawer
                                                ↘ runtime recomposition
                                                  → admission → provider body
```
Automatic/recovery snapshots use working-message space. Manual `/compact`
snapshots use the accepted durable-Turn projection (including its assistant
summary marker), not a fabricated automatic tool pair. Native `system` and
`developer` rows are kept outside local lossy-summary input, including
interleaved rows; manual retention and cold rebuilding preserve explicit policies and original durable Turn order (the owning crate's test suite).
the owning crate's test suite exercises the built lazy drawer
against local HTTP routes with synthetic owner-scoped archives; no provider calls or live-conversation mutation.
The trusted composer-owned `platform_static` now occupies a dedicated native
system prefix, preserved by local L2. Dynamic user-role carriers are separate:
the composer restores missing runtime blocks after compaction and reuses
unchanged surviving ones. Only trusted legacy static envelopes migrate; quoted
user/tool XML and old archives never acquire new policy roles. The saved result therefore excludes
that later recomposition and provider adaptation, and proves no dispatch.
Snapshots passed to storage are detached from subsequent nested mutations.
Reactive recovery refreshes saved result/counts after trimming without erasing an accepted summary.
Emergency removal protects the newest typed/manual/complete legacy continuation,
required policy, historical/latest human text and the newest real execution batch.
Provider-overflow retry uses the ordinary composer restoration owner; memory-only
recovery makes no provider reads and preserves the newest required block versions,
including instance-qualified identities. Both restore the accepted checklist.
Required carriers are never silently sliced; reconstructible result text/images
have marked byte recovery. Irreducible content forces admission refusal.
Provider adapters preserve explicit system/developer policies: Anthropic
projects both into its supported system envelope in source order; Responses
native compaction retains both before pruning old dynamic history. User/tool
text is never promoted merely because it contains an instruction-like label.
Proactive cache economics charge the summary call before dispatch at the quote
of the exact request dispatch sends
([quote contract](CONTEXT_BUDGET_POLICY.md#aa-cheapest-compression-first-routing)).
Current and candidate prompt prices are resolved independently, so a
provider-declared context-tier change affects the calculation without a model
special case. Recurring savings compare the observed warm prefix before and
after the rewrite; uncached tail tokens are not assumed to become cache reads.
The warm prefix is the last same-task, same-model/provider round's cache read
plus its cache write, so a cold full write (read 0) is fully warm for the next
round. After two consecutive failed readbacks (read below half of the prior warm
prefix) only the read counts: a route that stopped reading back does not shield
its prefix (`_cache_evidence.current_warm_prefix_tokens`). On such a cold route
every token outside the read prefix is billed again each round, so dropping it
counts as recurring savings at the plain input price; while a route still reads
back, dropped uncached tokens claim nothing.
Once a summary has been generated, that cost is sunk and adoption compares only
the future prefix rewrite with future input savings. Archive and UI token
counters are explicitly heuristic (`tokenCountKind=estimated`), not
provider-billed usage.
Archive and receipt `tokensBefore`/`tokensAfter` count the complete message
lists at the saved compaction boundary: policies, history carriers, preserved
execution, complete handoff and live input. They are not summary-token counts.
The Turn row (`.compaction-token-stage.is-after` on the card) starts from them
and then settles on `compaction_request_size`: the gate counter over the complete
request before compaction, and over the final admitted request after managed
restoration, inbox/working-fact inputs, checklist/requirements and the final
execution-allowance notice, with tool schemas included. The ordinary round reuses
its final admission measurement; reactive recovery measures after its final
restoration/body rebuild. Recomposition alone cannot settle this event because
later injections can change the request (`docs/contracts/EVENTS.md`, activity
timeline projection). Failed admission emits no successful final-size event. The
receipt's own list omitted both, so conversation `mw10w4j3ghfsbk` showed 82%
where the next request was billed 49% smaller. Specs:
the owning crate's test suite.
Compaction counts/reduction are archive/event metadata only; newly rendered
model summaries contain no self-referential token-statistics paragraph.
Economic preflight and adoption reserve the estimated bytes-as-tokens of
removed managed carriers, so later restoration is not sold as permanent savings.
This no-I/O reserve can overcount old versions; it is not an exact prediction of
changed future provider blocks. The receipt exposes `restoredContextReserveTokens`
and `candidateMeasurementScope=compaction_result_plus_restore_reserve`.
Specs: the owning crate's test suite.

Cache economics may defer an optional rewrite, never mandatory input admission
or hard-window recovery. Historical `lastTurnCacheRead` is display metadata,
not evidence that a new task or a changed model/provider has a warm prefix.
Automatic semantic compaction follows route-window safety, with output/recovery
reserves. Fixed economic working-set settings are retired; neither configuration
nor positive rewrite ROI selects an earlier automatic L2 trigger. The
decision and measurement are in
[context budgets](CONTEXT_BUDGET_POLICY.md#automatic-compaction-preserves-execution-continuity).
Economic decisions require current-task, route-compatible cache observations.
Optional rewrite accounting cannot move the route-window trigger or force an economic decline through final admission.
Proactive safety recovery and final guard share a route-derived window-safety ceiling on every round. Full prompt measurement includes tools; explicit requested output is reserved. There is no separate 256K first-dispatch cap. Astra's maintained capacity is 1,050,000 tokens; its 272,000-token pricing tier is not an admission limit or a proven universal quality sweet spot.
Route propagation and coordinated L1/L2 adoption: [CONTEXT_BUDGET_POLICY.md](CONTEXT_BUDGET_POLICY.md).
Receipts distinguish a local economic decline from an attempted summary failure;
locally measured token counts are never labelled upstream-reported usage.

The compaction receipt is one quiet full-width activity row, not a tinted
callout: header (status, bare summarizer name, duration, always-visible
"View snapshot" action), then the token flow plus one plain-language cause.
Every recorded trigger has a label in `activity.compaction.trigger.*`:
`working_set` (economic threshold, "Long conversation" / "对话内容较多"),
`window` (model-window safety, "Context limit reached" / "接近上下文上限"),
`dispatch_guard` (pre-send admission, "Message too large to send" / "发送内容过大"),
`context_overflow` / `reactive` (provider-reported overflow),
`manual`, `force` and `checkpoint` (saved on interruption). The first three
describe local preventive admission, not a provider-reported overflow.
Internal budget names, raw threshold strings, the trigger id and routing ids
(main model, summary provider, selected model) live only inside the disclosure;
an unrecorded summarizer renders no invented name, only an honest tooltip.
Summarization uses a separately prepared, bounded request: the
main context's threshold does not imply that the summarizer received that entire
context or reached its own route limit. UI specs: `activity-block.test.ts` and
the owning crate's test suite.
A compaction that a resumed attempt did not reuse keeps its row, duration,
token flow and snapshot, but reads `superseded` ("Context compaction discarded
on resume" / "上下文已收束 · 续跑时作废") with muted, struck-through counts and
its cause in the visible detail; the resume report that decides this is
described in [contracts/EVENTS.md](contracts/EVENTS.md).
The local token authority reuses exact-ish counts above 4 KiB, or above 512 characters when a caller proves reuse. Full repeated requests batch all short text plus unique cold misses once, while stable large-prefix digest hits skip BPE work. Encoding/length/SHA-256 keys retain no prompt text; capacity is launch-probed with a 4,096-entry ceiling. General short text bypasses hashing; changed content or encoding is recounted. Provider-reported counts use a separate launch-probed LRU keyed by owner and serving model (128 fallback, 4,096 distributed, 8,192 hard ceiling); each entry retains only the content-free request ledger (about 40 bytes per message). Content identity is checked on every use, so counts never expire by age; capacity and memory-pressure eviction fall through to the measured cold bound, and replacement is atomic.

Child invocations use `compaction_owner_key(task)` for provider-usage cache writes and native-compaction invalidation; parent `convId` is authorization lineage, never the child's cache key. The common settlement helper folds paid summary calls into `usage` and `apiRounds` before child/root terminal branching (and is shared by failure/cancellation). Drained costs are retained on the task until projection succeeds, so a cleanup fault cannot silently discard them. Child teardown independently releases token-cache and summary-cooldown entries, including after `KeyboardInterrupt`, without clearing parent or sibling state. Completed children retain no global usage/cache/cooldown scope; durable archive retention remains the storage owner's separate lifecycle. Specs: the owning crate's test suite.

L2's request gate counts tools; its message-only estimate retains retry/archive/analytics contracts. Final post-injection admission treats that canonical complete-request count as its total exactly once and passes it call-locally to the body clamp; v2 schema/message fields only decompose it. Missing or invalid evidence rescans. Mutation invalidates reuse; current-task cache evidence wins after two misses.

Every admission, compaction-gate and hard-window decision compares the window with the request's size in the serving model's own units; [context budgets](CONTEXT_BUDGET_POLICY.md#serving-unit-measurement) owns the measurement and its sources. The request gate counts locally with tiktoken through the task memo and never pays for a request-wide heuristic scan; the heuristic estimate remains only the fallback when the local tokenizer fails. A provider count applies only to the exact request ledger it measured: earlier edits, cold history reconstruction and compaction appear as changed ledger entries, never as a sampled-tail match. Native post-compaction effective usage cannot authorize the original pre-compaction message list.

The selected-slot body adapter adds a hard-window check after route adaptation. It recounts messages, system and tool schemas locally using bounded content-digest tokenizer caches and converts the recount to the slot's logical model's units; root admission's measurement on the body applies only when it measured that same model, so a fallback, failover or pool-rescue destination is re-measured in its own units. Unbound integers and same-model hints cannot skip this safety check. Over-window input raises the existing typed context-limit failure before transport so the task can compact and retry; the adapter never silently truncates user history. Opaque reasoning ciphertext length is not text-token usage. Provider-native counts remain authoritative for billing.

L2 has one `unified` policy. Persisted `fixed` and `adaptive` names normalize to
that policy; neither enables a runtime branch. The hypothetical Adaptive cost
model, inferred remaining-round horizon and lexical summary-state guard are
removed. Optional compaction uses the shared route-priced cache economics and
observed compaction cadence; manual, reactive and hard-window admission retain
their correctness obligations. Cadence starts at one round, then uses the
shortest of the four recent successful gaps and current observed age, under the
existing six-round and remaining-task budget contracts. Long task age cannot
hide a three-round prefix lifetime. The obsolete `adaptive_compaction_v2`
experiment arm is retired; long-agent plugin version 3.0.0 prevents old pinned
experiments from silently changing their hypothesis.

An automatic economic decline records the optimistic token-growth lower bound at which the candidate could first repay its cache rewrite or meet the minimum reduction. Until that bound, later rounds reuse the preflight veto instead of rebuilding the same fold candidate. A lower warm-cache witness or a longer observed compaction window invalidates the veto immediately; explicit/reactive compaction and the hard window gate always bypass it.

Pre-compaction archives remain exact audit snapshots; one over the archive messages budget keeps an explicit boundary notice and its exact newest suffix (see "Archive messages budget"). Metadata/summary loads without the potentially multi-megabyte message payload; clients load messages only for explicit inspection, copy, or download. The bounded `tofu.compaction-receipt/v1` records strategy/fallback, preserved anchors/turns/tool rounds/files, durable-objective application, summary time, normalized usage, cache payback, evidence, and recovery truncation. Stored with the archive, it never enters model context or enlarges the next request.


Model-projection display rules are owned by
[`model_context_v1.schema.json`](../contracts/model_context_v1.schema.json);
`scripts/` generates Python/Rust exclusions.
Problem: handwritten rules missed the real translation writer's overlay fields.
Decision: exclude only declared projection and text/thinking segment roots;
real-producer CAS tests check preserved model revisions/continuations alongside
advanced display revisions and notifications on all storage authorities.
Alternatives rejected: recursive name stripping hides real tool evidence;
classifying every translation write as display-only hides changed `content`.
Unknown segment types, source edits and edit/revert remain protected. No schema
rewrite, revision rollback, worker or cache is added; old terminal witnesses may
rebuild once under the corrected projection.
Comparison smoke: 32 rounds with 8 MiB of shared immutable result text and one
segment overlay, 30 calls under tracemalloc, measured 0.330 ms median and 3,736
peak temporary bytes on Python 3.12.13. This measures comparison overhead only.
The viewer copies and downloads the same selected post-snapshot projection,
loading it once on demand and fencing late results after a selection change;
transport envelopes never become exported snapshot files.


Summary credential rotation reads its selected model from declared dispatch
options. Standalone/manual summaries can have no pinned model; an unassigned
live-task local must never prevent their first request. Streaming, nonstreaming,
completion verification and credential-rotation tests cover both entry shapes.

### Dynamic post-failover context budget and no-flagship sealing (2026-12-26)

**Problem:** Two defects caused 252/385 Codex workers to enter a 15K-token
context-amnesia loop after failing over from a dead 32K local endpoint
(`auto_vllm_8000 | qwen2.5-7b-instruct`) to a 1M cloud fallback:
1. `bootstrap_turn.rs` eagerly clamped `context.window` to `min(primary, fallback)`
   at startup, shrinking 1M primaries when a smaller explicit fallback existed.
2. `session.rs` held an immutable `runtime.context_budget` and `StorageLedgerPort`
   / `ScopedCompactionHandle` kept the primary model's static `b_hist_tokens`
   (~14K for a 32K local model), so failing over on Round 1 to a 200K/1M model
   never expanded the working-history budget and triggered continuous premature
   L1/L2 compaction and cache invalidation.
3. When every cheaper compaction model was unavailable, `LazyCompactionSummarizer`
   and `execution_host/storage/compaction_summarizer.rs` fell back to the main
   flagship model (`gpt-6.3-astra`), burning flagship quota on background seals
   even though `ledger_runtime.rs` already provides zero-cost deterministic
   sealing (`fallback_deterministic: true`).

**Decision:**
- Removed startup `min(primary, fallback)` clamping on `context.window` in
  `packages/tofu-core-rs/src/engine/serve/bootstrap_turn.rs`; each model's exact
  window stays keyed in `model_context_windows`.
- Added `ContextLedgerPort::reconfigure_for_model` (`packages/tofu-core-rs/src/engine/ports.rs`),
  shared `Arc<RwLock<LedgerStorageConfig>>` between `StorageLedgerPort` and
  `ScopedCompactionHandle` (`packages/tofu-core-rs/src/engine/ledger_runtime.rs`,
  `execute_job.rs`, `packages/tofu-server/src/execution_host/storage.rs`), and
  mutable `active_context_budget` in `session::Loop` (`packages/tofu-core-rs/src/engine/session.rs`).
  On `publish_fallback_with_providers`, both `active_context_budget` and the
  bound ledger/compaction config recompute immediately for the fallback model's
  window and pricing cliff (`LedgerStorageConfig::select_for_model`), preserving
  policy and dispatch-coordinator caps and invalidating the cached compiled view.
- `LazyCompactionSummarizer` and `CompactionSummarizer` refuse non-cheap
  flagship self-summarization (returning `None` -> deterministic sealing) and
  `resolve_cheap_compaction_candidates_vs_main_with_health` omits `auto_admitted`
  local endpoints whenever a healthy owner-enabled cheap route exists.

**Alternatives considered:** Pre-clamping to the smallest fallback window
(rejected: penalizes healthy large-window primaries); adding a hardcoded minimum
`b_hist_tokens` floor (rejected: violates Standing Principle 5 and risks
overflowing genuine small-window models); keeping flagship self-compaction as
last resort (rejected: `fallback_deterministic: true` already guarantees
lossless forward progress at zero token cost).
