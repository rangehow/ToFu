# Model-routing v2 contract

> **Cutover note (2026-12-07):** this authority now names the Rust owners. The
> Python routing code was deleted on 2026-12-04; maintained model facts remain
> under `lib/model_info/` as data. Implementation history is in Git and
> [`RUST_REWRITE_EVIDENCE.md`](RUST_REWRITE_EVIDENCE.md).

[`contracts/model_routing_v2.schema.json`](../contracts/model_routing_v2.schema.json)
is the machine authority for models, providers, access and route selection.
`packages/tofu-model-routing/` validates and persists one revisioned
`tofu.model-routing/v2` aggregate per owner. There is no configured `Route`,
provider model array, alias pool or separate BYO routing authority.

## Entity meanings

```text
Creator ── Model
              ↑
Provider ── ProviderAccess ── Offering
                 ├─ Connection └─ Deployment → wire_model_id
                 └─ Credential ── authorizes Connection / Model
```

| Entity | Identity and responsibility |
|---|---|
| `Creator` | Public creator identity and display metadata. |
| `Model` | One official model, unique by `(creator_id, model_id)`. Owns official capabilities, list price, context limit, lifecycle and quality rank. Preview and dated snapshots remain distinct models. |
| `Provider` | A service provider. Public rows are shared metadata; owner-scoped rows represent private services without weakening owner isolation. |
| `ProviderAccess` | The owner's one access pool for one Provider. Owns enablement and account-level quota/balance policy. |
| `Connection` | One protocol endpoint inside a ProviderAccess. Region and gateway namespace are connection metadata, not model identity. |
| `CredentialMetadata` | Redacted credential kind, hint, quota policy and authorization over Connections and official Models. Plaintext is stored only by the encrypted secret operation. |
| `Offering` | What one ProviderAccess actually supplies: confirmed or pending identity, actual capability subset, actual context, transaction price, priority, stale state and enablement. |
| `Deployment` | Exactly one Offering on one Connection under one real upstream `wire_model_id`. Probe status and identity confidence are diagnostic evidence, not enablement gates; optional `max_output_tokens` records the verified output ceiling. |

One provider-scoped wire id identifies one Deployment. Aliases and request
id arrays are rejected in v2 documents.

## Catalog completeness vs callability (owner decision 2026-12-12)

- **Problem.** Coupling catalog completeness (`registration_state == "ready"`,
  confirmed official identity, full price/reasoning/release facts) to execution
  eligibility blocked newly released, limited-time free, local CLI, and custom
  gateway models (`pending_metadata` / `pending_validation` / `pending_identity`)
  as `no_route` until manual catalog curation landed.
- **Decision.** Decouple metadata completeness from callability:
  1. Models in `pending_metadata` or `pending_validation` and Offerings in
     `pending_identity` are **immediately callable** when enabled and authorized
     by the owner. Only explicit `registration_state == "disabled"`, disabled
     ProviderAccess/Offering/Credential, or explicit revocation blocks execution.
  2. Unknown facts are **never fabricated**: missing prices remain absent (not
     `$0`), unknown reasoning support omits non-strict reasoning wire controls
     cleanly, and undeclared context windows use the conservative admission
     budget. The UI surfaces an informational "未注册 / 待补全资料" badge.
  3. Per-credential authorization supports optional `authorization.offering_ids`
     for explicit grant/revocation control over `pending_identity` Offerings
     (absent = allowed by default for enabled credentials; array = allow-list).
- **Alternatives considered.** Keeping `pending_*` non-callable and requiring
  quick auto-registration of guesses was rejected because inventing prices or
  reasoning dialects violates catalog truthfulness; keeping hard-blocking
  forced users off new/free/custom models until catalog PRs landed.

## `local_cli` providers and canonical CLI catalog reconciliation

- Connections accept `protocol: "local_cli"` with `external_runtime: {runtime, subscription}`
  (e.g. `local_cli:opencode` for `opencode_acp`, `local_cli:antigravity` for
  `acp`). Offerings and Deployments may carry `free_tier: true`, and
  Deployments may carry `effort_wire_ids` (`effort -> wire_model_id`) so
  effort-suffixed CLI variants (such as Antigravity's `-low/-medium/-high/-xhigh`)
  fold into one canonical Model with a standard `local_cli_effort_wire`
  reasoning ladder instead of flooding the picker.
- `packages/tofu-model-routing/src/cli_catalog.rs` reconciles CLI catalogs
  idempotently into `tofu.model-routing/v2`, collapsing channel duplicates
  (such as `opencode/*-free` and `opencode-go/*`) under one canonical
  `(creator_id, model_id)` while preserving owner switches and revocations.
- **Auto-provider routing policy**: when `preferred_provider_id` is empty
  ("自动服务商"), native HTTP/OAuth routes ALWAYS take priority over
  `local_cli` routes; `local_cli` is auto-selected only when it is the sole
  available route (for example limited-time free `muse-ember-1.1`). Explicit
  provider selection (either in the picker popover or via `model_defaults.default_provider_id`)
  always honors the chosen `local_cli:*` provider.
- **Opportunistic `local_cli` compatibility & quota-exhausted native resume**
  (`packages/tofu-front-rs/host/src/routes/conversations_ext/{turn_attempt,turn_submit}.rs`,
  `packages/tofu-core-rs/src/engine/{fallback,provider_wire,serve/bootstrap_turn}.rs`,
  `frontend/src/application-shell/model-picker/`):
  - **Problem**: When a dual-route model's native HTTP credential (e.g.
    `gemini-4-neon@sub_credit_antigravity`) hit a durable quota exhaustion
    (such as a Google AI Studio monthly spending cap), `resolve_local_cli_external_pair`
    saw only `local_cli:antigravity` left healthy and silently auto-promoted
    mid-turn checkpoint resumes (`continue` / `checkpoint_resume` / `answer_guidance`)
    and non-main/unsupported turns into `externalRuntime`, immediately aborting
    with a misleading HTTP 501 (`"Antigravity cannot resume from a mid-turn checkpoint"`)
    before `tofu-engine` could run native cross-model failover. Simultaneously,
    `is_unproduced_interrupted_reply` ignored unproduced `failed` replies,
    `fallback_reason` truncated raw JSON error envelopes in `model_fallback`
    banners, `healthy_providers_for_model` decrypted every lazy fallback
    candidate's secrets during ranking, and the Model Picker ignored
    `/api/v4/dispatch/model-health` so exhausted providers displayed green
    ready dots.
  - **Decision**:
    1. Gate non-explicit `local_cli` auto-routing with `LocalCliAutoPolicy`
       (`plan_mode`, `has_media`/`has_images`/`has_videos`, `mid_turn_resume`)
       and track `(explicit, has_configured_native_route)` on
       `ResolvedLocalCliSelection`. Mid-turn checkpoint resumes and
       `answer_guidance` on a model with a configured native route stay on the
       native path (`Ok(None)`) so `tofu-engine` executes 0 ms circuit-breaker
       failover to a healthy native fallback (or reports the truthful native
       quota error); media/plan turns also defer to native failover when a
       capability-compatible healthy native fallback exists and otherwise
       report quota/cooldown truthfully; auto-selected `local_cli`
       authorization/shape refusals on dual-route models fall back cleanly to
       the native path. Unproduced `failed` replies with empty `resumeAnchor`
       promote to turn-start `regenerate` identically to unproduced
       `interrupted` replies (`is_unproduced_recoverable_reply`).
    2. Add `LazyFallbackRouteResolver::healthy_providers` backed by
       `StorageLazyFallbackResolver`'s zero-secret `probe_targets` (O(1)
       in-memory ranking without secret RPCs for unchosen fallbacks) and unwrap
       structured JSON error envelopes via `extract_provider_error_envelope` in
       `fallback::fallback_reason`.
    3. Wire `/api/v4/dispatch/model-health` into the Model Picker
       (`summarizeProviderHealth` in `catalog.ts`, `provider-menu.ts`,
       `row.ts`, `main_toolbar_ui.js`), flagging a provider `exhausted`/`cooled`
       only when every enabled credential in its pool has an active outage and
       showing reset-time tooltips and auto-failover hints.
    4. **Native OAuth preference over external CLI, Codex OAuth `gpt-6.3-astra`
       re-enablement, failover media filtering & durable fallback explanation**
       (`packages/tofu-model-routing/src/{provider_capabilities,auto_discovery,traversal}.rs`,
       `packages/tofu-oauth/src/cloaking.rs`,
       `packages/tofu-agent-runtime/src/{contracts,codex}.rs`,
       `packages/tofu-core-rs/src/engine/{provider_routing,recovery,serve/{adapters,antigravity,attachment_input,bootstrap_turn,execute_job}}.rs`,
       `packages/tofu-front-rs/host/src/routes/{model_routing,oauth,oauth_flow,conversations_ext/{turn_submit,turn_attempt}}.rs`,
       `frontend/src/conversation/presentation/{conversation-view-model,view-model/{turn-metadata,turn-blocks}}.ts`,
       `frontend/src/runtime/sections/main/conversation_turn_store.js`):
       - Prefer native direct OAuth HTTP (`oauth_codex`, `oauth_claude`) over
         bridging external CLIs (`local_cli:codex`, `local_cli:claude`): exclude
         native-OAuth-backed CLI subscriptions from chat routing/auto-routing
         (`model_routing.rs`, `oauth.rs`, `turn_submit.rs`) while keeping
         CLI-only bridges (`antigravity`, `opencode`) and explicit Worker CLI
         runtimes (`codex_app_server` with verified `localImage` support).
       - Remove the stale static blacklist in `provider_capabilities.rs`
         (`CODEX_CHATGPT_ACCOUNT_UNSUPPORTED_MODELS = &[]`), bump the
         `CODEX_CLIENT_VERSION` floor to `0.180.0`, allow live-reconciled
         `authorization.models` grants alongside `codex_account_grants` in
         `traversal.rs` and `provider_routing.rs`, un-stale live-confirmed
         `oauth_codex` offerings in `auto_discovery.rs` and `oauth_flow.rs`, and
         surface `shared_login_issue: "account_changed"` truthfully in
         `read_host_codex_status_sync` instead of silently hiding it. Runtime
         HTTP 400 `model_not_in_accessible_catalog` classification/failover
         remains active as the dynamic per-account boundary.
       - Stamp `hasImages`/`hasVideos` on attempt config at turn submission and
         resume so `bootstrap_turn::required_turn_media_capabilities` enforces
         `vision`/`video` capabilities consistently across startup failover,
         explicit `fallback_model` admission, and `compile_cost_optimal_fallbacks`.
       - Persist `model_fallback` in `LiveProjection` (`adapters.rs`) instead
         of discarding it as a projection no-op: record `fallbackFrom`,
         `fallbackModel`, `fallbackKind`, `fallbackReason`, schema-valid
         `TurnActivityTimeline` (`status: "switched"`), and localized live phase
         across streaming patches, settled projections, external→native
         handoffs, and checkpoint resumes (`AdoptedRecoveryView`). Surface
         legacy `FALLBACK`-tagged rounds honestly in the UI from the parent
         turn's `contextSnapshot` without fabricating a failure reason.
  - **Alternatives considered**: Disabling `local_cli` auto-routing entirely
    for dual-route models was rejected because fresh turns and turn-start
    regenerations benefit from seamlessly overflowing to a healthy local CLI
    subscription of the exact same model when companion API credit runs out.

## Prices, capabilities and limits

Official `Model` facts and actual `Offering` facts are separate. An Offering's
capabilities must be a subset of its confirmed Model's capabilities, and its
effective context must not exceed the official limit. Managed pricing-tier tags
are the only exception: they derive from each provider's price book.

Prices use `{input, output, currency, unit}` with optional cache rates; `unit`
is `per_million_tokens`. A task price budget is a hard filter: missing or
currency-mismatched actual pricing does not pass a requested limit. Account
RPM, TPM, daily allowance and balance belong to ProviderAccess/Credential
quota policy; they are not model identity.

Context windows are in the serving model's own tokens. The measured relation
between Tofu's local count and a tokenizer family's provider count is maintained
data (`lib/model_info/token_unit_facts.json`,
`tofu.token-unit-facts/v1`), not a registration field. A new tokenizer family
is measured `local_unbounded` until real rounds exist; never guess a ratio.

`lib/model_info/` is the
vocabulary authority for capability tags and publishes the taxonomy through
`/api/v4/capabilities`. Adding a tag updates that taxonomy and its parity test;
routing consumes the Offering subset and does not maintain another list.

## Model kinds and media facts

`contracts/model_routing_v2.schema.json` names each Model's task family
(chat, image/video/audio generation, speech, music, embedding, reranking).
Media list prices and creation facts are maintained in
`lib/model_info/media_model_facts.json` and validated against the schema.
`reranking` identifies relevance scoring, not chat; it is excluded from the
browser chat picker and chat dispatch.

A media Model without official facts stays a non-callable draft. A provider
projection may mark official media pricing/profile absent; it may not invent a
price, a duration or a capability.

The ready video-generation catalog is closed to exact maintained identities
in `lib/model_info/media_model_facts.json`: Google Veo/Gemini Omni, the
MiniMax H3 flagship trio and legacy Hailuo family, Alibaba Wan 2.1–3.0,
ByteDance Seedance 2.0/2.5, the Kling 2.5–4.0 family, xAI Grok Imagine
Video, Runway Gen-4.5/Gen-4 Turbo/Aleph 2.0/Act-Two, and PixVerse
V5/V5.6/V6/C1/V6 Max. A provider-template media recipe may seed its missing
Creator Model into the compiled bundle — capabilities copied verbatim from
the recipe, never defaulted to `text` — and admission still decides
readiness from those facts, so a video wire id without facts stays a
non-callable draft instead of registering as a chat model. Listed-model
import applies the same fact lookup (canonical-key indexed). Execution
flavors follow each provider's documented task protocol (MiniMax V1/V2,
Ark Seedance, DashScope native, Kling new API, xAI, Runway Dev, PixVerse);
reference/editing-only models (Wan r2v/videoedit/animate/vace, Runway
Aleph/Act-Two) register but cannot be driven by prompt+frame generation.
Two deliberate exclusions: OpenAI Sora shut down on 2026-09-24 and is not
listed, and Luma Ray publishes credits-only pricing with no USD/CNY rate, so
it cannot be represented in the media-pricing schema without inventing a
conversion.

## Local model artifact publication

A local model is a Model plus a ProviderAccess/Connection/Offering whose
Deployment points at a local runtime (for example an OpenAI-compatible local
server). Publication requires:

- an exact model identity and wire id;
- a declared context and output ceiling;
- a verified local endpoint and health probe;
- an explicit owner enablement and credential/route grant.

A local artifact that cannot prove its identity remains a draft. The runtime
does not infer a model family from a filename or a partial probe.

## Registration admission and evidence

Registration is a revisioned compare-and-swap write. Admission:

1. validates the document against `contracts/model_routing_v2.schema.json`;
2. requires official creator/model facts from a maintained exact catalog or
   cited creator/provider documentation before marking `registration_state: "ready"`;
3. rejects invented prices, contexts, capabilities, release dates or reasoning
   controls;
4. persists incomplete fact sets honestly as `pending_metadata` /
   `pending_validation` (callable with non-fabricated fallbacks and surfaced
   with an informational badge, never fabricated into `"ready"`);
5. never writes runtime storage directly to bypass admission.

For each new model, collect: creator and exact model id, release date, official
prices and units, context/output limits, modalities and capabilities, reasoning
support (efforts, default, disable behavior) and the provider's actual wire id.
If a fact is unavailable, record the gap; do not guess.

A supported reasoning profile with `can_disable: false` and
`effort_knowledge: undocumented` records default-only execution without an
effort ladder. Exact efforts fail closed; non-exact intents omit the control.

## Declared inference profiles

Model capabilities and inference profiles are declared once in the catalog and
projected to the request builder and browser. A profile may be inherited by an
Offering when the Offering's `inherited_model_fields` names it. Removing a
field makes the value an explicit provider override. Legacy unmarked values are
classified once by the startup provenance migration; they are not silently
expanded.

A successful chat probe cannot establish context capacity. A provider catalog
may supply real context fields; an unbound listing gets one admission budget,
not a guessed model specification.

Closed-world `features` declarations (`supported` / `unsupported` / `unknown`)
are read per wire. `prompt_cache_key` is registered only for the `openai` and
`responses` wires: `"supported"` opts a compatible route into injection,
`"unsupported"` and `"unknown"` are not enabled (so either opts out even on an
official-host endpoint), and an endpoint whose parsed `base_url` host matches
`api.openai.com`, `chatgpt.com`, or a subdomain of `openai.com` / `chatgpt.com`
injects it by default only when the feature is undeclared (host-suffix check
only; scheme and proxy/direct routing are not inspected). On an unmetered
OpenAI/Responses route before any output, a request that may carry
`prompt_cache_key` (gated injection or wire extras) and receives HTTP 400 whose
detail contains `prompt_cache_key` plus an unsupported / unrecognized / invalid
marker self-heals once by omitting the field; unrelated HTTP 400 responses are
not retried.

## Selection and computed routes

- Candidate order comes from the owner's grants and the maintained catalog,
  not from a blind provider list.
- A route snapshot is revalidated at admission; a stale health fact cannot
  authorize a route.
- A `pending_identity` Offering is callable when enabled and authorized by the
  credential (`authorization.offering_ids` absent or containing the offering id),
  and selectable via either `{provider_id, offering_id}` or `pending_model_id`.
- Output ceilings are applied after slot selection.
- Provider-error learning is scoped by Provider, Offering, Deployment and
  protocol, not globally by model name.
- A request-name grant is per-wire within a credential; two wire ids sharing a
  Model may be enabled independently.

## Health and traceability

Provider health is a typed observation with timestamp and source. Probe status
is diagnostic; it does not override explicit enablement or credential grants.
The request trace records the selected route, candidate fallbacks, retry
reasons and final usage. The browser and the request builder consume the same
projection; there is no second route table.

## Repository and migration

The maintained catalogs live in `lib/model_info/`
and the retained data under `lib/model_info/`. A catalog merge may add an
absent identity; it cannot union capabilities or context back into an existing
Model, replace its inference profile, display name, price or quality rank.
Model settings own those changes. A catalog snapshot is supply evidence, not a
grant.

## World catalogue sync

A world catalogue sync updates supply metadata only. It preserves confirmed
bindings, scoped metadata, credential exclusions, owner overrides and disabled
access. A newly discovered identity remains pending until admission confirms
its exact Model facts and an owner grant authorizes it.

## Model display names

Display names are presentation metadata, not identity. A localized name may
change without changing `(creator_id, model_id)`, a wire id or a route. A
rename never creates a second Model or silently re-points an Offering.

## New-model intake workflow

1. Search maintained exact catalogs first.
2. If missing, collect official creator/provider evidence for the fields above.
3. Add a non-callable draft through the shared admission boundary.
4. Add inference profile/media facts only when documented.
5. Confirm an exact provider wire id and Offering.
6. Verify with `make test-contracts` and the focused routing tests.
7. Record the evidence and any remaining gap in the change.

## Browser projection

The browser reads the owner-scoped route projection through
`GET /api/v4/model-routing`, provider rows through `/api/v4/providers`, and the
capability taxonomy through `/api/v4/capabilities`. The projection must not
expose plaintext credentials, another owner's access, or a pending identity as
callable. A display-only field is never an execution gate.

## Provider model discovery and identity

Discovery is supply evidence. It may propose an identity, context or
capability, but admission must confirm the exact creator/model and wire id.
A subscription catalog is not consent: a new wire grant requires the owner's
explicit or previously established automatic-grant policy and the shared
admission boundary. A revocation tombstone survives catalog refresh and
credential recreation; an explicit regrant clears it.

<a id="oversized-listings"></a>
### Oversized listings

A provider listing is bounded by the request/response read limits. A listing
that exceeds the bound is refused or paged; it is never silently truncated into
a partial catalog that looks complete. A partial response is marked as partial
and cannot establish a complete grant baseline.

<a id="daily-provider-detection"></a>
### Daily provider detection

Daily detection refreshes supply and health; it does not grant access or rewrite
official Model facts. A changed provider response is compared with the last-good
snapshot, and a parse failure preserves the snapshot. Detection runs on the
existing scheduler owner; no second polling loop is added.

## Exact-reset quota circuit-breaking and cross-model failover (2026-12-15)

- **Problem.** Upstream monthly/daily token-plan exhaustion (such as Aliyun Bailian
  `HTTP 429` with `code: "insufficient_quota"` and `"The quota will reset at 12-24 16:00:00 UTC."`)
  was misclassified as a transient rate limit, clamped to short probe windows, scoped
  only to a single `(provider, model)` endpoint instead of the shared credential, and
  retried in a loop without failing over to healthy sibling credentials or owner-authorized
  healthy alternative models. `GET /api/v4/dispatch/model-health` also returned an empty map.
- **Decision.**
  1. Classify `HTTP 429` carrying quota-exhaustion markers (`insufficient_quota`,
     `quota_exhausted`, `token-plan ... exhausted`) as `QuotaExhausted` in
     `packages/tofu-resource-fabric/src/supply.rs`, `packages/tofu-model-routing/src/health.rs`,
     `packages/tofu-core-rs/src/engine/provider_wire.rs`, and `fallback.rs`.
  2. Parse exact upstream reset timestamps (RFC-3339, HTTP `Retry-After`, and yearless
     `MM-DD HH:MM:SS UTC` with year rollover) and persist them without artificial TTL
     clamping via `SupplyHealthLedger::record_quota_exhausted_until` and
     `HealthTable::record_unavailable_until`.
  3. Circuit-break both endpoint and credential scopes (`credential_scope_key`,
     `credential_supply_id`) in `ProviderCircuitBreaker` (hydrated on engine boot and
     updated live via `QuotaExhaustedObserver`), switch same-turn to any healthy sibling
     credential/provider for the same model, and short-circuit in 0 ms when all targets
     for a model are quota-exhausted.
  4. When all supplies for a model are exhausted, `compile_cost_optimal_fallbacks` in
     `packages/tofu-model-routing/src/traversal.rs` compiles an ordered owner-authorized
     healthy cross-model failover chain (skipping exhausted providers/credentials, ranking
     by capability/quality/cost/channel tier) into `bootstrap_turn.rs` -> `FallbackState`
     with truthful fallback attribution (`fallback_kind = "quota"`).
  5. Project real owner-scoped `SupplyHealthLedger` state (including exact `cooledUntilMs`)
     from `GET /api/v4/dispatch/model-health` in `packages/tofu-front-rs/host/src/routes/dispatch.rs`.
- **Alternatives considered.** Using a fixed backoff constant (e.g. 1 h or 24 h cap)
  was rejected under Standing Principle 5 (zero tuning hyperparameters — the upstream
  reset timestamp is an external protocol fact and must be honored verbatim). Silent
  failover to unauthorized providers or unattributed model swaps was rejected under
  Standing Principle 1 and catalog truthfulness rules.

## Zero-wait cross-source 429/402/529 failover (2026-12-17)

- **Problem.** Even with exact-reset quota tracking, token-plan and free-pool `429`
  responses still blocked instead of switching immediately to another source because:
  1. `ResilientStreamingProvider::stream_with_policy` slept up to `retry.max_backoff`
     across retry passes on the current model before returning to `session.rs` for
     cross-model failover (and ignored `stream.retry_after_secs` when building
     `exact_reset_ms`, left 429 circuits `Closed` until `failure_threshold` when
     `Retry-After` was absent, and probed non-quota `Open` endpoints anyway).
  2. `is_quota_exhausted_http_error` missed common token-plan / free-pool / `RESOURCE_EXHAUSTED` /
     credit / daily-weekly-monthly / Chinese balance-and-quota exhaustion strings.
  3. `bootstrap_turn.rs` pinned `resolve_all` to a single `offeringId` (hiding sibling
     sources of the same canonical model), did not deprioritize the primary provider or
     interleave providers round-robin in `compile_cost_optimal_fallbacks`, hydrated
     multi-account `oauth_*` quota exhaustions under the shared `credential` key, and
     left explicit `fallback_model` active when `disableModelFallback: true` (while
     `session.rs` hardcoded `fallback_disabled = false`).
  4. `FallbackState` / `session.rs` walked into other models on the same exhausted
     provider, emitted no provider-pair attribution, and retried blindly across
     `AUTO_TURN_BACKOFF_MAX_S` when an upstream reset timestamp was already further out.
  5. `compat_llm` lacked `529` in `is_failover_status`, passed `"upstream_http_error"`
     instead of quota classification to `route_health`, and biased cross-model fallbacks
     toward the failing `orig_provider`.
- **Decision.**
  1. **Single quota classifier authority**: move `is_quota_exhausted_http_error` into
     `tofu_model_routing::health` (reused by `provider_wire`, `fallback`, and
     `compat_llm`), preserving transient per-minute/per-second burst `429`s,
     rolling spend-based rate limits, and preventive/temporary rate limits
     (`RESOURCE_EXHAUSTED` or HTTP `429` with prose such as `spend-based rate limit`,
     `spending rate`, `reduce the rate`, hyphenated `rate-limit` / `temporarily
     rate-limited to prevent exceeding its monthly spending cap`, or `Quota exceeded`
     for per-minute/per-second metrics, after stripping documentation URLs such as
     `https://aistudio.google.com/docs/rate-limits`) as `"ratelimit"` rather than
     poisoning the shared credential until UTC midnight (`2026-12-22`). Genuine
     billing/plan/daily quota errors (including hard spending-cap exhaustion without
     temporary/preventive rate-limit prose, `credit_balance_exhausted`, and billing
     errors carrying the same docs URL) still classify as `"quota"`.
     `tofu_resource_fabric::supply::classify_supply_failure` and
     `tofu_agent_runtime::process` enforce the same hyphenated `rate-limit` and
     temporary/preventive guard. On boot, turn bootstrap, and API host hydration,
     `is_misclassified_transient_rate_limit_detail` skips (and on boot purges via
     `record_supply_success`) stale durable `SupplyHealthLedger` `Exhausted` entries
     whose recorded detail is transient rate-limit prose; in addition, HTTP `200`
     completions on `ProviderCircuitBreaker` clear both `endpoints` and
     `SupplyHealthAuthority` in lockstep and invoke `SupplyRecoveryObserver` to
     clear durable `SupplyHealthLedger` recovery without split-brain.
  2. **0 ms immediate failover while alternatives exist**: open `ProviderCircuitBreaker`
     immediately on `429`/`529` (honoring exact `Retry-After` / reset headers / body
     timestamps, or the existing `cooldown_ms` contract when absent); try the next
     healthy sibling source of the same model with 0 ms wait; when all sources of the
     current model are cooling down and another healthy model exists in `routes` (and
     `!disableModelFallback`), return immediately with 0 ms wait (and 0 wire calls on
     subsequent turns). When no healthy alternative exists, skip sleeping if every tried
     target declared an upstream reset strictly exceeding `retry.max_backoff` /
     `AUTO_TURN_BACKOFF_MAX_S`, and return a structured error listing failed sources and
     the earliest reset time.
  3. **Same-model sibling expansion & `disableModelFallback`**: keep a Web-picker-selected
     `offeringId` at index 0 and append remaining authorized sibling sources of the same
     confirmed canonical model behind it (even when `disableModelFallback: true`); clear
     stale `offeringId` / `local_cli:*` pins on `FallbackToNative`; strictly disable
     cross-model fallback when `disableModelFallback: true`.
  4. **Source diversification & capability preservation**: `diversify_fallback_candidates`
     deprioritizes the primary provider and interleaves remaining providers round-robin
     within each existing channel-tier/quality bucket (preserving the tier/quality
     policy of `compile_cost_optimal_fallbacks`: subscription/token-plan tier 0 before
     companion API credit tier 1 before standalone BYO tier 2, without surprise tuning
     knobs). [Traversal](../packages/tofu-model-routing/src/traversal.rs)
     groups each provider's deployments and credentials by model in first-seen
     order. Each group consumes one turn, even for nonadjacent duplicates.
     Draining only active providers avoids rescanning all remaining candidates
     at each turn. Account rows, price and latency are parsed lazily within
     one traversal so a rejected route cannot introduce a new validation error.
     `session.rs` tracks providers that failed with 402/429/529/quota in the
     current round, jumps straight to models on other healthy providers, preserves
     required `vision`/`video`/chat capabilities, annotates `model_fallback`
     `fallbackReason` and `FallbackRecord` with `(from_provider, to_provider)`, and
     records same-model `usage._dispatch.provider_failover` + `model_fallback_receipt_with_sources`.
  5. **Keep `/v1/*` concrete-model compatibility**: preserve
     `explicit_concrete_model_disables_cross_model_fallback_by_default`, while adding
     `529`, quota-scoped cooldowns, same-request exhausted-scope skipping (streaming),
     and source-diversified cross-model fallbacks when cross-model fallback is permitted.
- **Alternatives considered.** Adding a new fixed cooldown/sleep cap or truncating the
  fallback chain to a magic top-k was rejected under Standing Principle 5 (reuse upstream
  `Retry-After`/reset timestamps, `ProviderCircuitBreaker::cooldown_ms`,
  `RetryBackoffConfig::max_backoff`, and `AUTO_TURN_BACKOFF_MAX_S`). Adding uncontracted
  fields to `ModelFallbackEvent` was rejected to avoid drifting from `contracts/events_v1.json`.

## Cloud hot-data updates (`tofu.model-catalog-bundle/v1`)

- **Problem.** Publishing a newly released official model (such as `gpt-6.3-astra`), a new provider onboarding template, or an updated curated MCP/skills catalog entry previously required shipping a full binary release because curated catalog data, `pricing_tables.json`, `provider_templates_static.json`, `mcp_catalog.json`, and `skills_catalog.json` were compiled into the server. Meanwhile, pointing default sync at GitHub's `/releases/latest` conflicted with binary app releases, `tofu-engine` did not receive hot-reloaded overlays, binary upgrades could be downgraded by older cached overlays, and provider `/models` listings discarded upstream-declared metadata.
- **Decision.** Decouple declarative hot-data updates from full application releases via a single backward-compatible, Ed25519-signed JSON bundle (`contracts/model_catalog_bundle_v1.schema.json`):
  1. **Single signed JSON payload with forward-compatible filtering.** Contains `catalog_version`, `published_at`, `min_schema_version`, `creators`, `models`, `providers`, full `provider_templates` (+ `retired_template_keys`), `mcp_catalog` (+ `retired_mcp_ids`), `skills_catalog` (+ `retired_skill_ids`), `pricing_tables`, `wire_mappings`, `deprecated_aliases`, and an inline (or detached `.sig`) `tofu.catalog-signature/v1` signature reusing `tofu_core_utils::self_update` Ed25519 signing/verification and shared trust roots (`TOFU_MODEL_CATALOG_PUBLIC_KEYS` → `TOFU_RELEASE_PUBLIC_KEYS` → built-in trust root). Individual models, provider templates, MCP entries, and skill entries may declare an optional `min_app_version` semver floor; older Tofu binaries cleanly filter out items requiring a newer binary or an unknown wire protocol (`CatalogOverlay::from_verified_bundle_for_app`) so one signed bundle safely serves every installed binary version.
  2. **Dedicated GitHub `data-v1` release channel, multi-mirror failover, and offline signed import.** `.github/workflows/hot-data.yml` builds, Ed25519-signs, verifies, and publishes `model-catalog-bundle.json` (plus immutable versioned snapshots) automatically whenever hot-data sources change on `main` into a dedicated `data-v1` prerelease tag (never hijacking `/releases/latest` from binary releases) and optional Cloudflare R2 / S3 CDN mirror (`TOFU_R2_BUCKET`). `.github/workflows/release.yml` also bundles a signed snapshot alongside every binary release. `POST /api/v4/model-routing/catalog/sync` walks the configured mirror chain (`TOFU_CDN_BASE_URL` → `data-v1` GitHub release → legacy `releases/latest`, or comma-separated `TOFU_MODEL_CATALOG_URL`, or strict public `https://` request `feed_url`) over Tofu's shared `http_client::request_bytes_public_validated_redirects` authority (`packages/tofu-front-rs/host/src/routes/http_client.rs`, `docs/NETWORK.md`) with conditional `ETag`/`If-None-Match` (`304 Not Modified` = zero disk write and zero reload). Request-body `feed_url` values are restricted strictly to public `https://` targets validated against SSRF on both the initial URL and every redirect hop (loopback, RFC1918, link-local, cloud metadata, credentials, and DNS lookup failures fail closed with HTTP 400); `file://` feeds are permitted exclusively via server-side `TOFU_MODEL_CATALOG_URL` and are never persisted. Air-gapped or restricted networks can also POST an inline `bundle_json` payload directly through the exact same fail-closed Ed25519 verification pipeline (exposed in Settings → Models as "导入签名包"). Failed or offline sync attempts never overwrite the persisted `feed_url`. Tampered, unsigned, or unsupported-schema bundles fail closed with HTTP 400 without mutating disk or memory.
  2a. **Unconfigured default feed vs explicit custom feed (`FeedUrlOrigin`).** When neither a request `feed_url`, server env (`TOFU_MODEL_CATALOG_URL` / `TOFU_RELEASES_BASE`), nor persisted custom `feed_url` is configured and all default GitHub mirrors return HTTP `404` (not yet published), sync treats the absent release asset as an expected no-overlay state instead of an error: it clears `last_error`, falls back to the built-in catalog + live public registries (`models.dev`, `openrouter.ai`) + configured provider `/v1/models` + host Codex cache, and returns `feed_status: "builtin_with_live_registries"` (`last_error: null`). `GET /api/v4/model-routing/catalog/status` also suppresses any stale legacy `"catalog feed returned HTTP 404"` persisted before this fix when no custom feed is configured. Explicitly configured custom/env feeds returning HTTP `404` still record and surface the exact error (`feed_status: "custom_feed_error"`).
  2b. **Monotonic & binary-upgrade anti-rollback.** Live sync rejects replayed older signed bundles (`new_version < active_overlay.version`) with HTTP `409 Conflict` (`catalog_bundle_rollback_rejected`) unless `force: true` is explicitly passed. `CatalogOverlayMeta` records `installed_on_app_version`; when a user upgrades Tofu to a newer binary whose compiled-in catalog baseline (`builtin_catalog_baseline_version`) is newer than the persisted overlay from an earlier app version, startup skips the stale overlay (`overlay_skipped_stale: true`) instead of downgrading built-in data.
  3. **Atomic cross-process swap, hot-merged registries & idempotent owner reconciliation.** Verified bundles install atomically into `tofu_core_utils::pricing` (invalidating compiled rate-card caches via exact table digest) and `tofu_model_routing::catalog_overlay`. Compiled-in provider templates (`providers_ext::provider_templates_doc`), curated MCP catalog (`mcp::catalog_doc`), and curated skills catalog (`skills::sealed_catalog`) project O(1)-cached merged views over `active_catalog_overlay()` with zero restart. Resident `tofu-engine` loads `<config_dir>/model_catalog_overlay.json` fail-closed at startup (`packages/tofu-core-rs/src/engine/serve.rs`) and receives a live `catalog_overlay_reload` loopback RPC (`contracts/command_control_v1.json`) whenever `tofu-server` activates a new bundle. Owner `tofu.model-routing/v2` documents reconcile idempotently — upgrading newly matched `pending_identity` Offerings and `pending_metadata` Models to `confirmed`/`ready` and surfacing newly added curated template recipes without ever overwriting owner `enabled` switches, credentials, priorities, or revocations — and notify connected clients via `PushHub` (`model_routing.changed`), refreshing the Chat Model Picker and any open "服务商模板" dialog live in place.
  4. **Operator bundle CLI.** `tofu catalog-bundle <build|sign|verify|keygen>` (also exposed via `tofu-xtask catalog-bundle`) builds, signs, and verifies hot-data bundles directly from repository authorities (`lib/model_info/`, `pricing_tables.json`, `provider_templates_static.json`, `mcp_catalog.json`, `skills_catalog.json`).
  5. **Explicit metadata provenance (`official_catalog` / `upstream_reported` / `unverified`).** Provider discovery (`listed-models/import`, `providers/probe`, `codex_models_cache.json`) extracts real upstream-declared `context_window`, `max_output_tokens`, `capabilities`, `actual_pricing`, `inference_profile`, and `upstream_display_name` via `tofu_model_routing::upstream_metadata` without fabricating missing facts. Canonical matching strips relay/gateway/resource namespaces (`openai/`, `anthropic/`, `google/`, `models/`, `openrouter/`, `codex/`, `opencode/`, `z-ai/`, `zai-org/`), free-tier suffixes (`:free`, `-free`), and unique effort suffixes while strictly preserving dated official snapshots and previews as distinct models. The UI exposes `GET /api/v4/model-routing/catalog/status`, one-click hot-sync (both in Settings → Models and inside the "服务商模板" dialog header), offline signed bundle import, and clear 3-tier provenance badges (`官方已认证 / 上游元数据 / 待补全`).
- **Alternatives considered.** Polling upstream provider APIs as an implicit authority for `ready` official status was rejected because unverified third-party gateway listings must never masquerade as official creator facts; requiring full binary rebuilds for every model or provider launch was rejected because data cadence is independent of runtime releases; publishing data updates as a non-prerelease GitHub Release was rejected because it hijacks `/releases/latest` away from binary app releases (`update_release.rs`); introducing a second unauthenticated hot-update pipeline alongside `tofu.model-catalog-bundle/v1` was rejected under Standing Principle 4.

## Verified 2026-12-15 / 2026-12-16 official registrations

- **`openai/gpt-6.3-astra`** (released `2026-12-11`): 1,050,000 context window, 128,000 max output, USD/1M standard `$8.00` input / `$0.40` cached (`0.05×`) / `$10.00` cache write (`1.25×`) / `$40.00` output and long-context `>272k` tier `$16.00` / `$0.80` / `$60.00`; capabilities `["text", "vision", "audio_chat", "video", "thinking"]`; always-on reasoning (`can_disable: false`, efforts `["low", "medium", "high", "xhigh", "max"]`, default `"medium"`). Callable directly over native `oauth_codex` (`https://chatgpt.com/backend-api/codex/responses`, verified HTTP/2 200 on ChatGPT Pro with `client_version=0.180.0`, 2026-12-24) as well as OpenAI API-key routes (`openai` / `sub_credit_codex`). Live per-account `/backend-api/codex/models` discovery and runtime HTTP 400 `model_not_in_accessible_catalog` classification (`not_found`, skipping unsupported `oauth_codex` accounts and failing over to API-key/fallback with a `ModelFallbackEvent` receipt) govern per-account accessibility rather than a hardcoded static model-name blacklist in `packages/tofu-model-routing/src/provider_capabilities.rs`.
- **`deepseek/deepseek-v4.1-flash-1214`** (released `2026-12-14`): 1,048,576 context window, 384,192 max output, USD/1M off-peak `$0.15` input / `$0.003` cached (`0.02×`) / `$0.60` output and weekday peak `2×` `$0.30` / `$0.006` / `$1.20`; capabilities `["text", "vision", "thinking"]`; DeepSeek `thinking_type` reasoning ladder (`low`/`high`/`max`, default `"high"`, `can_disable: true`, `preserve_history: "replay"`). Surfaced on curated `deepseek` (`lib/model_info/data/deepseek.json` + `provider_templates_static.json`).
- **Additional verified models registered in built-in catalog & pricing**: `google/gemini-helium` (`2026-12-18`, 1,048,576 ctx, `$1.50/$7.50`, 5-level thinking `["minimal", "low", "medium", "high", "xhigh"]`, default `"high"`, native Gemini `thinkingLevel`), `google/gemini-4-neon` (`2026-11-18`, 1,048,576 ctx, `$3.00/$15.00`), `zhipu/glm-5.4` (`2026-11-23`, 1,000,000 ctx, 128,000 max out, `$1.40/$4.40`), `tencent/hy4-flash` (`2026-11-16`, 1,048,576 ctx, `$0.070/$0.281`), `stepfun/step-5` (`2026-11-30`, 1,000,000 ctx, `$1.00/$2.70`), `meta/muse-ember-1.1` (`2026-12-08`, 1,048,576 ctx, `$0.07/$0.35`), and `openai/o3` (`2025-04-16` release date + reasoning ladder). Open-weight or unpriced host-specific models (`nvidia/nemotron-3.5-*`, `google/gemma-4-31b-it`, `opencode/*`, `codex-auto-review`) intentionally omit fabricated list pricing and surface their real upstream-reported envelope cleanly.

The billing API and the engine use the same rate-card builder in
`packages/tofu-core-utils/src/pricing/mod.rs`. Each card reads one table
snapshot, including provider overrides and legacy tiers. The HTTP caches
read the table and digest under the same lock so a concurrent refresh
cannot store one version under another version's key.
Explicit prices take priority. Both estimators resolve prefixed Qwen aliases
before the legacy default and keep otherwise unpriced free variants at zero.
The estimate cache key includes a revision for these lookup rules.

## Automatic new-model discovery & built-in catalog reconciliation (2026-12-16)

- **Problem.** Existing owner `tofu.model-routing/v2` documents never reconciled against upgraded built-in catalogs on server startup/read, leaving newly registered official models (`hy4-flash`, `step-5`, `MiniMax-M4`, `glm-5.4`) stuck as `pending_identity` Offerings and leaving newly added curated subscription/provider models (`gpt-6.3-astra`, `deepseek-v4.1-flash-1214`) invisible on already-connected providers. Meanwhile, brand-new upstream models released between catalog updates required manual per-provider listing imports and lost context/pricing metadata when providers like OpenAI `/v1/models` returned bare `{id}` entries.
- **Decision.** Implement a 4-layer zero-friction automatic model acquisition pipeline (`packages/tofu-model-routing/src/auto_discovery.rs`, `packages/tofu-front-rs/host/src/routes/model_catalog_sync.rs`, `model_routing.rs`):
  1. **Deterministic built-in + cloud catalog snapshot & startup reconciliation.** `build_builtin_catalog_snapshot` computes a deterministic SHA-256 digest over the compiled-in authorities (`lib/model_info/**`, `pricing_tables.json`, `provider_templates_static.json`) layered with any verified signed cloud overlay. On owner document load (`ensure_owner_builtin_catalog_reconciled`, O(1) cached per active catalog digest + Codex cache stamp), `reconcile_document_with_builtin_and_curated_scoped(..., ReconcileScope::Targeted)` idempotently upgrades matching `pending_identity` Offerings and `pending_metadata` Models to `confirmed`/`ready` and surfaces newly added curated models onto enabled connected providers/subscriptions — strictly preserving explicit owner `enabled: false` switches, priorities, credentials, and `revocation_history` tombstones.
  2. **Non-blocking daily & one-click live provider discovery.** `maybe_spawn_background_auto_discovery` (gated by daily cadence `86,400` s and single-flight coalescing, zero second polling loop, fail-soft on network errors) and one-click `POST /api/v4/model-routing/catalog/sync` (`{"discover_providers": true}`) refresh the signed cloud catalog bundle with conditional `ETag`, reconcile built-in + curated supply, and query enabled connected providers' native model endpoints (OpenAI `/v1/models`, Codex `/backend-api/codex/models` + `codex_models_cache.json`, Anthropic `/v1/models`, Gemini `/v1beta/models`, OpenRouter `/api/v1/models`, OpenCode Go `/models`, DeepSeek, and custom relays).
  3. **Zero-config truthful public metadata enrichment & auto-registration (`upstream_reported`).** When a connected provider returns an unseen model ID without context/pricing/reasoning controls (e.g. bare `{id}`), Tofu consults a disk-cached, conditional-`ETag` read of open public metadata registries (`https://models.dev/api.json` and `https://openrouter.ai/api/v1/models`) over Tofu's SSRF-safe `http_client` authority (`PublicModelMetadataIndex`, `enrich_upstream_metadata`). `upstream_metadata.rs` extracts `models.dev` `reasoning_options` (`effort` ladders and `toggle` flags), OpenRouter `reasoning` objects and `default_parameters.reasoning_effort`, explicit non-reasoning declarations (`reasoning: false`), and release dates (`release_date` / unix `created`), while skipping OpenRouter router aliases (`~*`) and `:batch`/`:nitro`/`:floor`/`:online`/`:exacto`/`:extended` pricing variants. When all registration facts (`release_date` + HTTPS registry `source_urls`, valid pricing, capabilities, and a compilable `inference_profile`) are present from upstream registries, `apply_live_discovered_models` and `backfill_pending_models_from_public_registry` evaluate readiness through `registration_missing_fields` and promote the model to `registration_state: "ready"` while preserving honest `metadata_provenance: "upstream_reported"` (never fabricating `"official_catalog"`). Incomplete upstream rows stay `pending_metadata`; once built-in or signed cloud official metadata ships for that model, catalog reconciliation upgrades both the Model and its Offerings from `"upstream_reported"` to `"official_catalog"` and clears any temporary upstream-reported offering profile override. Auxiliary/non-chat endpoints (`moderation`, `realtime`, `tts`, `embedding`, `whisper`/`transcription`, media generators) stay cleanly categorized out of the chat model picker (`is_chat_picker_excluded`).
  4. **Settings → Models UX & live Chat Model Picker sync.** `frontend/src/features/settings/model-catalog-tab.ts` surfaces the **"自动发现新模型"** toggle/status strip and one-click **"立即发现 & 同步新模型"** button reporting exact counts (`discovered_models`, `upgraded_models`, `confirmed_offerings`, `catalog_version`). `frontend/src/features/settings/model-routing-sync.ts` and `provider-model-picker.ts` propagate `PushHub` `model_routing.changed` updates directly into the Chat Model Picker even before Settings is opened, so newly reconciled and discovered models appear live without page reload.
- **Alternatives considered.** Promoting public third-party registry rows (`models.dev` / OpenRouter) to `registration_state: "ready"` / `official_catalog` was rejected under catalog truthfulness rules; adding a dedicated background polling thread was rejected under the existing-scheduler invariant (`#daily-provider-detection`) and zero-hyperparameter discipline.

## Robust AA score refresh, identity matching, and backfill invariants (2026-12-24)

- **Problem.** Live audits of newly released models (`google/gemini-helium`, `moonshot/kimi-k3.2-flash`, `deepseek/deepseek-v4.1-flash-1214`, `tencent/hy4-flash`) revealed four coupled defects in the automatic model-update and Artificial Analysis enrichment pipeline:
  1. **Stale AA & OpenRouter disk caches across every automatic path**: `model_intelligence_daily` (`run_scheduled_model_intelligence_refresh`) only read existing disk caches without fetching live upstream data when stale; `GET /api/v4/model-intelligence/aa` and `GET /api/v4/model-intelligence/openrouter-pricing` omitted the contracted single-flight stale-while-revalidate background refresh (`docs/contracts/API_CONTRACT.md`); and `run_full_owner_auto_discovery` / `POST /api/v4/model-routing/catalog/sync` never refreshed `aa_index/models.json` or synced `openrouter/models.json`, leaving `aa_index/models.json` frozen for 7+ days and missing newly published models (`gemini-helium`, `kimi-k3.2-flash`).
  2. **Over-strict AA identity matching**: `AaDatasetIndex::match_exact` rejected same-row multi-key hits as ambiguous, dropped creator-prefixed AA names/slugs (`Tencent Hy4`, `Tencent Hy4 Flash`), and `project_aa_block` / `exact_intelligence` skipped any model whose AA rows all carried trailing effort parentheticals without a matching unsuffixed slug (`DeepSeek V4.1 Flash 1214 (Max)` + `(High)` for `deepseek::deepseek-v4.1-flash-1214`).
  3. **Silent auto-reconciliation commit failure**: `backfill_pending_models_from_public_registry` raised placeholder offering `context_window` and `capabilities` from `models.dev`/OpenRouter without clamping to the bound Model's `context_window`/`capabilities` (triggering `offering_context_expansion` on models like `custom::deepseek-v4.1-flash-fast` whose model context was `1_000_000` while the offering was `128_000` and upstream reported `1_048_576`), and `ensure_owner_builtin_catalog_reconciled` silently swallowed commit rejections without logging, blocking `gemini-helium` and `kimi-k3.2-flash` upgrades.
  4. **Minor-version prefix collisions in `model_info.rs`**: `op_release_date` and `op_static_context_profile` used bare `.contains()` matching, causing `kimi-k3` (`2026-07`, `1_000_000`) to falsely stamp `kimi-k3.2-flash`.
- **Decision.**
  1. Wire single-flight, fail-soft live refresh into all automatic update boundaries: stale/missing reads on `GET /api/v4/model-intelligence/{aa,openrouter-pricing}` trigger one background refresh and emit `model_routing.changed` on success; `model_intelligence_daily` runs auto-discovery (when enabled), live-refreshes stale/missing OpenRouter & AA caches, and forces an AA refresh when new models are discovered; `run_full_owner_auto_discovery` / `POST /api/v4/model-routing/catalog/sync` refreshes AA (when configured and stale, forced, or new models discovered) and syncs `openrouter/models.json` directly from the fetched OpenRouter registry payload with zero duplicate HTTP calls; empty upstream payloads fail closed and preserve the last-good disk cache.
  2. Harden `AaDatasetIndex` (`packages/tofu-model-routing/src/aa_index.rs`) with same-row deduplication, creator-scoped publisher-prefix matching (`row_allowed`-gated), sibling effort-ladder grouping, and `match_primary` fallback from exact `full_keys` to an unambiguous single-model effort-variant ladder (selecting unsuffixed flagship slug, then highest standard effort, failing closed on multi-model collisions), shared by both `project_aa_block` and `provider_routing::exact_intelligence`.
  3. Clamp confirmed-offering `context_window` and `capabilities` updates in `backfill_pending_models_from_public_registry` strictly to their bound Model's limits (and strip `"thinking"` in lockstep when reasoning is `"unsupported"`), and log commit rejections in `ensure_owner_builtin_catalog_reconciled`.
  4. Enforce token-boundary and minor-version-continuation guards (`matches_exact_rule_boundary`) in `model_info.rs` for `RELEASE_RULES` and `EXACT_CONTEXT_RULES`.
- **Alternatives considered.** Fuzzy/substring AA matching or inventing model-family aliases was rejected because cross-model misattribution violates `docs/contracts/API_CONTRACT.md` ("Exact matching never substitutes a variant-prefix row for a canonical Model"); adding new background polling loops or retry/debounce tuning constants was rejected under Standing Principles 4 and 5 (reuse `PushHub` `model_routing.changed`, single-flight coalescing, and existing 24-hour cache TTLs).

## Canonical wire identity, service-tier separation & model-provider UX (2026-12-16)

- **Problem.** Live inspection of `GET /api/v4/model-routing` revealed six systemic failures across protocol normalization and browser presentation:
  1. HTTP providers (`opencode_go`) and local CLI reconciliation (`local_cli:opencode`) normalized wire IDs through divergent helpers and an incomplete 4-digit MMDD date regex (`0\d{3}` missed months `10`–`12`), splitting a single physical model (e.g. `deepseek-v4.1-flash`) into two rows (`deepseek-v4.1-flash-1017` vs `deepseek-v4.1-flash`) while leaving 123 offerings across `sub_credit_codex`, `sub_credit_antigravity` (`models/*`), and `bailian_token_plan` stuck in `pending_identity`.
  2. `cli_catalog.rs` collapsed paid subscription wires (`opencode-go/*`) and free-tier wires (`opencode/*-free`) into one Offering marked `free_tier: true`, and `frontend/src/application-shell/model-picker/catalog.ts` tainted any Offering as `free_tier: true` whenever any deployment carried `free_tier: true`.
  3. Confirmed chat models with `inference_profile.reasoning.support == "supported"` (such as `meta/muse-ember-1.1`, `stepfun/step-5`, `tencent/hy4-flash`, `zhipu/glm-5.4`) lacked `"thinking"` on their Model and/or Offerings, retained `128000` placeholder contexts and `0.5` quality ranks, and `cli_catalog.rs` omitted `"thinking"` unless `effort_wire_ids` were present.
  4. Dozens of authorized subscription offerings were silently `enabled: false` with no discoverable bulk-enablement path or visibility in the Chat Model Picker.
  5. Users could not tell at a glance which Provider supplied which canonical Model (`自动服务商` hid `OpenCode Go` on `Meta · Muse Ember 1.1`), nor switch between Creator-grouped and Provider-grouped views.
- **Decision.**
  1. **Contract extensions (`contracts/model_routing_v2.schema.json`).** Add optional `$defs/modelKind` (`chat`, `image_generation`, `video_generation`, `audio_generation`, `speech_synthesis`, `speech_recognition`, `embedding`, `reranking`, `realtime`, `moderation`, `auxiliary`), `$defs/serviceTier` (`paid`, `subscription`, `free`), and `$defs/enablementSource` (`owner_explicit`, `auto_admitted`, `catalog_default`) on Models, Offerings, and Deployments, validated in `domain.rs` (including refusing `service_tier != "free"` paired with `free_tier: true`) and projected read-only when absent in `registration.rs`.
  2. **Single authoritative wire normalizer (`packages/tofu-model-routing/src/creator_identity.rs`).** Unify `normalize_wire_identity`, `infer_model_kind_from_id`, `non_chat_capability_for_kind`, and `infer_service_tier` across `catalog.rs`, `providers.rs`, `auto_discovery.rs`, and `cli_catalog.rs`. Fix `alias_date_token_re` in `domain.rs` to match valid MMDD (`01`–`12`), bind CLI wires against companion HTTP confirmed bindings (`opencode_go` for `opencode`) to eliminate split-brain, and add Phase 1.5 in `auto_discovery.rs` (bumping the catalog digest prefix to `v2|`) to canonically promote unambiguous non-`oauth_codex` `pending_identity` offerings to truthful `pending_metadata` Models with exact `model_kind` and repaired non-chat capability tags (never fabricating `ready` or prices).
  3. **Tier separation & capability consistency.** Group `local_cli` offerings by `(creator_id, model_id, service_tier)` so paid/subscription (`opencode-go/*`) and free (`opencode/*-free`) channels stay separate Offerings under one canonical Model; remove deployment-level free tainting in `catalog.ts`. Enforce `"thinking"` presence on reasoning-supported chat Models in `domain.rs`, repair placeholder capabilities/context/rank on already-`ready` Models and confirmed Offerings in `catalog_overlay.rs`, and preserve `"thinking"` on CLI Offerings in `cli_catalog.rs`.
  4. **Comprehensive Model ↔ Creator ↔ Provider UX & non-destructive bulk enablement.** Add dual grouping mode (`By Creator` / `By Provider`, persisted in `localStorage`), quick filter pills (`All` / `Direct API · Plan` / `Free` / `Reasoning`), informative multi-provider auto chips (`Auto · OpenCode Go +1`), protocol/tier badges in the provider menu, and a clickable disabled-offerings footer notice in `frontend/src/application-shell/model-picker/`. Add `summarizeProviderSupply`, `enableProviderDisabledOfferings`, and `toggleProviderOfferingEnabled` (strictly honoring `revocation_history` tombstones) wired into `provider-model-picker.ts` and `subscription-plans.ts`.
- **Alternatives considered.** Auto-enabling existing `enabled: false` offerings during backend reconciliation was rejected because silent flips would clobber explicit owner opt-outs; keeping free and paid CLI wires merged under one Offering with a boolean flag was rejected because commercial tier is an Offering/Deployment attribute, not an OR-aggregate across heterogeneous channels.

## Owner opt-out preservation & unsolicited auto-selection discipline (2026-12-22)

- **Problem.** Audit forensics via `tofu inspect-llm` exposed four interacting defects that caused models the owner never requested (such as `zhipu/glm-5.3-fast` and `moonshot/kimi-k3.1-pro-fast` on `opencode_go`) to be enabled and called automatically:
  1. `apply_live_discovered_models`, `reconcile_curated_offerings`, and `cli_catalog` unconditionally admitted newly listed models as `enabled: true, enablement_source: "auto_admitted"` even on provider accesses where the owner had already disabled the base model (`glm-5.3`, `kimi-k3.1-pro`, `step-5`) or every offering for that creator (`zhipu/*`).
  2. `paper_panel_review` padded explicit `models: [...]` lists with 16–24 unrequested offerings across all enabled providers and preferentially selected those unrequested offerings for reviewer failover and Senior Area Chair synthesis.
  3. Unsolicited automatic selectors (`compile_cost_optimal_fallbacks`, `resolve_diverse_review_panel_routes`, `resolve_cheap_compaction_routes_vs_main`) treated silently `auto_admitted` offerings, `metadata_provenance == "unverified"` offerings, and auxiliary endpoints (`gemini-2.5-computer-use-*`, `gpt-6-luna-decision`) identically to explicitly enabled chat models.
  4. `paper_panel.rs` constructed `ResilientStreamingProvider` with `circuit_breaker: None` and resolved review-panel routes without consulting `ProviderCircuitBreaker`, hammering quota-exhausted providers with repeated 429 storms without recording health verdicts.
- **Decision.**
  1. **Per-access structural opt-out policy (`AccessAutoEnablePolicy` in `packages/tofu-model-routing/src/auto_discovery.rs`, shared with `cli_catalog.rs`).** Preserve zero-friction immediate callability on fresh/uncurated accesses and for new releases from enabled creators, while admitting offerings as `enabled: false, enablement_source: "catalog_default"` (visible for 1-click opt-in, no credential grants) whenever: (a) the model or its speed/preview base (`strip_speed_variant_suffix` in `creator_identity.rs`) is already disabled on that access; (b) every existing non-stale chat offering for that creator on that access is disabled; (c) `metadata_provenance == "unverified"` on a populated access; or (d) an unrecognized `!is_official` (`pending_metadata`) model arrives on an owner-curated access (with disabled chat offerings) under `"custom"` or a creator with zero enabled offerings.
  2. **Unified auxiliary endpoint classification (`infer_model_kind_from_id` in `creator_identity.rs`).** Match substring `computer-use`, `deep-research`, and `-decision` / `decision-model` variants as `"auxiliary"` once at the canonical classifier.
  3. **Unsolicited auto-selection isolation & strict explicit-panel scoping.** When `paper_panel_review` receives explicit `models`, `resolve_diverse_review_panel_routes_with_health` returns strictly those requested models (never padding with unrequested providers). Across `compile_cost_optimal_fallbacks` (`traversal.rs`), `resolve_diverse_review_panel_routes_with_health`, and `resolve_cheap_compaction_routes_vs_main` (`provider_routing.rs`), unsolicited selection excludes auxiliary/non-chat models and `metadata_provenance == "unverified"` offerings, and strictly excludes `enablement_source == "auto_admitted"` offerings whenever any owner-enabled offering exists (falling back only for brand-new accounts with exclusively auto-admitted supply).
  4. **Shared circuit-breaker propagation.** Thread the engine's shared `Arc<ProviderCircuitBreaker>` through `ProductionToolPort::with_circuit_breaker` → `PaperPanelContext` → `ResilientStreamingProvider` and into `resolve_diverse_review_panel_routes_with_health` (used by `paper_panel_review`, `paper_novelty_audit`, and `research_document.rs`), skipping `CircuitState::Open` endpoints upfront and recording 429/quota verdicts into `SupplyHealthAuthority`.
- **Alternatives considered.** Disabling `auto_admit_new_models` globally was rejected because it would break the 2026-12-16 zero-friction new-model onboarding on fresh/uncurated providers and new official releases from enabled creators; blocking explicit user invocation of `auto_admitted` models was rejected because owners must remain able to click or explicitly name any discovered model.

## Recency-aware automatic failover & transport-prefix presentation (2026-12-24)

- **Problem.** Two defects surfaced when a Coordinator conversation configured on `deepseek-v4.1-flash-1214` failed over during an `opencode_go` / `bailian_token_plan` quota exhaustion:
  1. `bootstrap_turn.rs` set `prefer_cheap_fast = true` whenever the primary model carried `"cheap"` in its catalog `capabilities` (a tag shared by workhorse models such as `deepseek-v4.1-flash-1214`, `gemini-4-carbon`, `claude-sonnet-5-5`, and `gpt-6.1-sol`). Even when `prefer_cheap_fast == false`, `compile_cost_optimal_fallbacks` broke ties among equal-`quality_rank` models (all built-in models defaulting to `50.0`) on lowest `price_score` first, causing older bargain models (`gemini-3.5-flash-lite`, released `2026-05`) to outrank current-generation models (`gemini-4-neon`, `gemini-4-hydrogen`, `gemini-3.8-flash`) on the same supply tier.
  2. Google's OpenAI-compatible `/v1beta/openai/models` endpoint returns wire IDs prefixed with the transport resource namespace `models/` (`models/gemini-3.5-flash-lite`). `resolveTurnServingRoute` and `finish_info.js` displayed that raw wire ID verbatim in `<span class="finish-tag preset">` and composer model notices instead of stripping the transport-only `models/` prefix.
- **Decision.**
  1. **Workload-scoped `prefer_cheap_fast` (`packages/tofu-core-rs/src/engine/serve/bootstrap_turn.rs`).** Drive `prefer_cheap_fast` strictly from explicit low-cost workload markers (`_routerWatchdog == true` or `workClass == "bulk_free"`), never from the primary model's `"cheap"` capability tag.
  2. **Zero-hyperparameter release-recency ordering (`packages/tofu-model-routing/src/traversal.rs`).** In `compile_cost_optimal_fallbacks`, parse factual release dates (`registration_metadata.release_date` → `release_date` → `model_info::op_release_date`) once per candidate. For general autonomous/interactive turns (`prefer_cheap_fast == false`), rank by `(-quality_rank, channel_tier, Reverse(release_date), latency, price_score, cmp_score)`. For explicitly cheap workloads (`prefer_cheap_fast == true`), keep `(channel_tier, price_score, latency, -quality_rank)` and break ties by `Reverse(release_date)` ahead of arbitrary deployment IDs.
  3. **Transport-prefix normalization at the single presentation owner (`frontend/src/conversation/presentation/turn-serving-route.ts`, `frontend/src/runtime/sections/ui/finish_info.js`).** Strip leading case-insensitive `models/` (when followed by a non-empty model ID) in `stripModelTransportPrefix` for `route.model`, `logicalModel`, and `brandModel` while preserving vendor/routing prefixes (`aws.*`, `vertex.*`, `openai/*`) and retaining the exact unmodified `route.wireModel` for route-tag diagnostic tooltips.
- **Alternatives considered.** Adding an arbitrary age-cutoff threshold (e.g. excluding models older than N months) was rejected under the zero-hyperparameter standing principle (owner decision 2026-10-28); stripping `models/` from `Deployment.wire_model_id` in storage was rejected because upstream wire calls must preserve the provider's exact request ID.

## Truthful unpriced semantics, price-first equal-quality tie-breaking & speed-premium demotion (2026-12-24)

- **Problem.** Audit inspection (`tofu inspect-llm --model -fast`) showed 232 automatic calls routing onto expensive speed-premium variants (`deepseek-v4.1-flash-fast`, `kimi-k3.1-pro-fast`, `glm-5.3-fast`) with `$0.0000` estimated cost across paper-review panels (`auto_area_chair`, `auto_diverse_panel`, `auto_diverse_failover`, `blind_figure_check`) and `translate_chunk` because of four coupled defects:
  1. `traverse_candidates` (`packages/tofu-model-routing/src/traversal.rs`) computed `price_score` with `py_float_or_zero` solely on `offering.actual_pricing` without falling back to `model.list_pricing`, turning missing/unknown prices into `0.0` (cheaper than every priced standard model!).
  2. Automatic cross-model ranking (`compile_cost_optimal_fallbacks`, `compile_fallbacks`, `plan_next_dispatch`, `capability_routes_for_authority`, `resolve_diverse_review_panel_routes_with_health`, and `discover_local_cli_panel_candidates`) either ignored price completely or ranked `latency`/`priority` ahead of price, and never distinguished speed-premium variants (`-fast`, `-highspeed`) from standard models of equal intelligence.
  3. `infer_creator_family` (`packages/tofu-research/src/research/iteration.rs`) returned generic placeholder creator IDs (`"custom"`) verbatim instead of inferring `"deepseek"` from `deepseek-v4.1-flash-fast`, granting legacy `custom/*` speed-premium offerings an extra independent creator seat in diversity panels, and `paper_panel.rs`'s `sac_order` picked untried tail `-fast` candidates before reusing healthy standard reviewers.
  4. `AccessAutoEnablePolicy` (`packages/tofu-model-routing/src/auto_discovery.rs`) only blocked `-fast` auto-enablement when the base model was disabled, silently auto-enabling `-fast`/`-highspeed` variants whenever their base model was enabled.
- **Decision.**
  1. **Single-authority speed-premium classifier (`is_speed_premium_model_id` in `creator_identity.rs`, `is_speed_premium_candidate` / `is_speed_premium_offering_map` in `traversal.rs`).** Classify unambiguous accelerated clones (`-fast`, `_fast`, `:fast`, `-highspeed`, `_highspeed`, `:highspeed`, `-high-speed`, `_high_speed`) while sparing standalone budget models (`grok-4*-fast`, `-flash`, `-lite`, `-mini`, `-nano`, explicit `free_tier`, and price-book `"cheap"` offerings). Also strip `-highspeed` variants in `strip_speed_variant_suffix`.
  2. **Truthful candidate pricing (`effective_candidate_price` in `traversal.rs`, shared `weighted_price` in `provider_routing.rs`).** Read `offering.actual_pricing` -> `model.list_pricing` (and `lookup_model_pricing` in `tofu-core-rs`) -> `0.0` ONLY for explicit `free_tier: true` / `service_tier: "free"`, and `f64::INFINITY` / `unpriced_rank = 1` when pricing is absent (serialized as `null` in `CandidateScore::to_json_array`, matching catalog truthfulness).
  3. **Price-before-latency & standard-before-speed-premium across every automatic selector.**
     - `compile_cost_optimal_fallbacks`, `diversify_fallback_candidates`, `compile_fallbacks` (`traversal.rs`), and `plan_next_dispatch` (`resilience/planner.rs`) place standard models ahead of speed-premium variants (keeping speed-premium at the tail as last-resort failover) and rank cheaper known-priced models ahead of costlier/unpriced peers and latency at equal quality, tier, and generation.
     - `capability_routes_for_authority` (`native_route.rs`, driving `translate_chunk` and capability routing) ranks verified owner-enabled standard models by `(channel_tier, price_score, cmp_score)` ahead of unpriced, speed-premium, `auto_admitted`, and `unverified` offerings.
     - `resolve_diverse_review_panel_routes_with_health` (`provider_routing.rs`) and `discover_local_cli_panel_candidates` / `sac_order` (`paper_panel.rs`) select diverse standard models ranked by `(aa_score desc, channel_tier asc, priced-first, weighted_price asc)` and fall back to speed-premium variants only when zero healthy standard models exist (while strictly honoring explicit `requested_models`). `infer_creator_family` ignores generic placeholder creators (`"custom"`, `"unknown"`, etc.) when `model_id` identifies a real family.
  4. **Opt-in admission for speed-premium variants (`AccessAutoEnablePolicy`).** Live discovery and CLI reconciliation admit `-fast`/`-highspeed` variants as `enabled: false, enablement_source: "catalog_default"` (zero silent credential grants) so owners opt in explicitly when they want to pay the speed premium.
- **Alternatives considered.** Hard-deleting `-fast` models from fallback chains was rejected because accounts with exclusively `-fast` offerings or all standard routes circuit-broken still need graceful last-resort failover, and explicit owner selections must always succeed; inventing synthetic prices or multiplier heuristics for unpriced `-fast` models was rejected under catalog truthfulness and zero-hyperparameter Standing Principle 5.

## Unified model capability, lineage-supersession & Pareto-dominance ranking authority (2026-12-24)

- **Problem.** Even with a fresh Artificial Analysis index (`data/aa_index/models.json`) and verified catalog pricing/release metadata, live LLM audits (`logs/llm-audit`) showed automatic routing repeatedly selecting superseded, expensive, or unbenchmarked legacy models (`gemini-3.5-flash`, `gemini-3.6-flash`, `gemini-3.5-flash-lite`), auxiliary endpoints (`gpt-6-luna-decision`, `gemini-decision-1`), and unscored/local-7B tail models (`iceman`, `step-5-preview`, `qwen2.5-7b-instruct`) over strictly stronger, newer, and cheaper frontier models (`gemini-3.8-flash`, `gemini-4-hydrogen`, `gemini-helium`, `gemini-4-neon`, `gpt-6.2-sol`, `kimi-k3.2-flash`, `deepseek-v4.1-flash-1214`, `muse-ember-1.1`). Five coupled gaps caused this:
  1. `quality_rank` in `tofu.model-routing/v2` is a flat catalog placeholder (`50.0` for most models, `90.0` for OpenAI contract models, `0.5` for CLI models), while `AaDatasetIndex` was disconnected from `traversal.rs`, `native_route.rs`, `resilience/planner.rs`, `bootstrap_turn.rs`, `supply_broker.rs`, `compat_llm`, `canonical_chat`, `myday`, `knowledge_enrichment`, `paper_panel::discover_local_cli_panel_candidates`, and `resource_brief::select_healthy_*_models`.
  2. `resolve_cheap_compaction_routes_vs_main_with_health` sorted by manual `"cheap"` capability tags (`cheap_tier_rank`) BEFORE price or capability, letting `"cheap"`-tagged expensive legacy Gemini models beat `$0.07` `muse-ember-1.1` / `$0.15` `deepseek-v4.1-flash-1214`.
  3. `capability_routes_for_authority` (driving `translate_chunk`, `canonical_chat`, `myday`, `knowledge_enrichment`, and `/v1/*` auto-routing) did not filter auxiliary/non-chat models (`is_chat_picker_excluded`, `model_kind`) and had zero AA, lineage-supersession, or Pareto-dominance awareness.
  4. `resolve_diverse_review_panel_routes_with_health` Pass 1 collected one model per creator family across unscored/superseded/local-7B models before Pass 2 filled remaining AA-scored frontier models (`gpt-6.2-sol`, `gemini-4-hydrogen`).
  5. Local CLI pool selectors (`select_healthy_opencode_models`, `select_healthy_antigravity_models`, `discover_local_cli_panel_candidates`) returned models in raw cache order without capability ranking, and `headless_cli.rs` defaulted ambient Gemini keys to `"gemini-2.5-pro"`.
- **Decision.**
  1. **Single zero-hyperparameter ranking authority (`packages/tofu-model-routing/src/capability_rank.rs`).**
     - `load_cached_aa_snapshot` loads `data/aa_index/models.json` with an O(1) `(canonical_path, mtime, byte_len)` exact-invalidation cache (honoring `AA_CACHE_SCHEMA` and `AA_CACHE_TTL_SECS`, resolving `<root>`, `<root>/config`, and `<root>/..`).
     - `parse_model_lineage` + `ModelLineageKey::supersedes` structurally detects same-lineage upgrades (dotted versions `gemini-3.5-flash` → `gemini-3.8-flash`, hyphenated versions `claude-sonnet-4-6` → `5-6`, alpha-prefixed versions `hy3` → `hy4` / `MiniMax-M3` → `M4`, dated snapshots `1017` → `1214`, and preview-to-stable graduation `step-5-preview` → `step-5`) while isolating distinct tiers (`flash-lite` vs `flash`, `code` vs `pro`, `neon` vs `hydrogen`).
     - `annotate_pool_dominance` computes exact zero-hyperparameter `lineage_superseded` and `pareto_dominated` flags over each already capability/context-compatible healthy pool (never letting unverified, speed-premium, tiny-local, worse-tier, or silently `auto_admitted` offerings demote clean owner-enabled models).
     - `compare_capability` separates proven AA intelligence from flat placeholder `quality_rank`: in `CapabilityGoal::QualityFirst`, non-superseded AA-benchmarked models strictly lead in descending AA order (with price and Pareto dominance breaking equal-AA ties, never demoting a high-AA flagship below a cheaper low-AA model); in `CapabilityGoal::ValueFirst`, the non-dominated Pareto frontier strictly precedes dominated/superseded legacy models and ranks by `(channel_tier, priced-first, weighted_price, AA desc)`.
  2. **Unified wiring across every automatic selector.**
     - `tofu-model-routing`: `compile_fallbacks_with_intelligence`, `compile_cost_optimal_fallbacks_with_intelligence`, `diversify_fallback_candidates_with_intelligence` (`traversal.rs`), `capability_routes_for_authority_with_intelligence` with chat-only filtering (`native_route.rs`), and lineage/Pareto precomputation in `plan_next_dispatch` (`resilience/planner.rs`).
     - `tofu-core-rs`: `StorageProviderResolver::aa_snapshot`, `resolve_cheap_compaction_routes_vs_main_with_health` (capability/Pareto/price before legacy `"cheap"` tag), `resolve_diverse_review_panel_routes_with_health` (Pass 1a/1b frontier AA-scored models strictly before Pass 2 unscored/superseded/local tail), `bootstrap_turn.rs`, `supply_broker.rs`, `swarm_native.rs` (health-aware compaction), `paper_panel::discover_local_cli_panel_candidates`, `resource_brief::select_healthy_{opencode,antigravity}_models` (keeping explicit pins first), and `headless_cli.rs` ambient Gemini default `"gemini-3.8-flash"`.
     - `tofu-front-host` & `tofu-server`: `compat_llm/routing.rs`, `http_client/canonical_chat.rs`, `myday/decomposition.rs`, `conversations_ext/turn_submit.rs`, `execution_host/storage/compaction_summarizer.rs` (health-aware + AA-rooted), and `knowledge_enrichment.rs`.
  3. **Explicit pin & graceful fallback preservation.** Explicit user-pinned models are never overridden on healthy requests; dominated/superseded legacy models are strictly demoted to the tail (never deleted) so accounts with exclusively legacy supply still succeed.
- **Alternatives considered.** Hard-coded model denylists, age-cutoff thresholds, AA score cutoffs, or price multipliers were rejected under Standing Principle 5 (zero tuning hyperparameters) and because hard exclusions would break accounts whose only remaining healthy offering is a legacy model.

## Frontend CLI free labeling, Worker model preference names, and actual serving-model labels (2026-12-25)

- **Problem.** Three frontend presentation defects contradicted the model-routing authority:
  1. `application-shell/model-picker/catalog.ts`, settings `core-panel.ts`, `provider-settings-projection.ts`, `external-cli-card.ts`, and `access-matrix.js` treated any CLI `free`/`free_tier`/`service_tier: free` marker as free. Stale or heuristic CLI rows could therefore call Antigravity (including Neon), Qwen, Kiro, Copilot, or Gemini CLI models free even though only OpenCode's local CLI has an authoritative vendor free model catalog.
  2. The Worker execution-model select (`router-worker-model.ts`) labeled choices from the pricing-era `_modelShortName` alias and skipped repainting when only labels changed, blurring registered catalog display names such as `Gemini 4 Neon (High)` with other native model rows and hiding refreshed labels while the selected id stayed the same.
  3. `resolveTurnServingRoute` let a synthesized legacy `routeSnapshot` (built from `projection.model`) outrank the authoritative `lastRoundUsage.resolvedModel`/provider; `turn-metadata.ts` then published `projection.model` as the Turn label. A run whose registered projection model was Neon but whose actual native serving route was DeepSeek could therefore be labeled Neon in the modern footer even though the composer notice and classic finish bar showed DeepSeek. The model, route, and fallback labels also overlapped instead of identifying the native route, local CLI route, and explicit fallback separately.
- **Decision.**
  1. **Single frontend CLI free policy (`frontend/src/core/model-free-policy.ts`).** `providerMayCarryFreeTier` allows a free tier only for non-CLI providers or `local_cli:opencode`; `externalRuntimeMayCarryFreeTier` additionally requires both the `opencode_acp` runtime and the `opencode` subscription beside explicit `free: true` evidence. Every other local CLI is classified `subscription`, while non-CLI API/OAuth offerings keep their existing free/paid classification. All frontend model-display owners (`model-picker/catalog.ts`, `provider-settings-projection.ts`, `core-panel.ts`, `external-cli-card.ts`, `access_matrix.js` via the composed runtime binding) consume that policy and stop calling non-OpenCode CLI models free.
  2. **Registered model names are the Worker execution-model preference.** `router-worker-model.ts` prefers the catalog row's registered `display_name` over the pricing alias fallback and includes each option label in its repaint key, so CLI `Gemini 4 Neon (High)` and native `DeepSeek V4.1 Flash` remain distinct and refreshed preferences repaint even when ids are unchanged; the saved `workerModel` id remains the only persisted preference.
  3. **Actual serving model wins for Turn labels, separate from fallback.** `turn-serving-route.ts` treats a `legacy: true` synthesized snapshot as projection fallback only, ranking non-legacy snapshot `actual_model`/`wire_model_id` then `lastRoundUsage.resolvedModel`/`providerId` then bounded legacy rounds ahead of projection fields; `source` is `projection` when only a synthesized snapshot exists, while native and local CLI routes keep their actual provider/wire model (including `opencode/...` CLI wire ids). `turn-metadata.ts` publishes the resolved serving model (`route.model`, else logical only for a real route, else `projection.model`) alongside explicit `fallback` attribution. Production conversation footers render through `conversation_turn_store.js` `renderTurnFooterHtml` → retained `finish_info.js` `renderFinishInfo`: the actual model is the `.finish-tag.preset`, the actual provider/key is `.finish-tag.route` (with the wire model in its tooltip), and an explicit fallback is a separate `.finish-tag.warn` plus `.fb-cause` tag. `turn-chrome.ts` renders matching separate model, route, and fallback tags only for the no-`renderTurnFooterHtml` fallback path; both paths share the same resolver and metadata, so registered Neon remains the logical identity while the label reports the actual native DeepSeek or local CLI route without conflating it with the fallback.
- **Alternatives considered.** Marking all local CLI models non-free (rejected: discards OpenCode's explicit `free: true` vendor evidence); hiding Neon/Antigravity rows from the picker (rejected: they remain valid explicit subscriptions); keeping `projection.model` as the Turn label and adding a second badge (rejected: the primary label must name the model that answered; route/selected detail stays separate).
- **Verification.** Focused Vitest suites (`cli-free-policy.test.ts`, `external-runtime.test.ts`, `external-cli-card.test.ts`, `router-worker-model.test.ts`, `turn-serving-route.test.ts` including production `finish_info.js` footer cases, `turn-metadata.test.ts`, `turn-chrome.test.ts`), `node --test tests/provider_settings_projection.test.cjs tests/provider_model_staging.test.cjs tests/model_picker.test.cjs tests/model_picker_label.test.cjs`, `npm run typecheck:modules`, and `node scripts/compose_frontend_runtime.mjs --check`.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-model-routing/Cargo.toml
cargo test --locked --offline --manifest-path packages/tofu-oauth/Cargo.toml
make test-contracts
make test-frontend
```

Schema/contract changes are validated by `make contracts-check`. Model facts are
data; a change to a price, context or capability is a reviewed data change with
evidence, not a runtime write.
