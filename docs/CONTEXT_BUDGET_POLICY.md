# Coordinated route budgets and prefix rewrites

## Automatic compaction preserves execution continuity

**Problem (2026-11-05).** An implicit 128K working set, or 90% of a pricing
tier, triggered lossy rewrites far below the route's physical window. A bounded
sample of conversation `mw1qxog7wlwbz5` contained 20 `working_set` archives over
165 minutes; receipt prompts were about 126–150K tokens on a 1M route whose
window-safety trigger was 777,600. This establishes premature economic pressure,
not that every rewrite lost facts or caused every long-running task.

**Decision.** Automatic semantic compaction uses one trigger: the existing
route-window safety boundary with output and compaction reserves. The request
field `compaction.workingSetTokens` and environment variable
`TOFU_WORKING_CONTEXT_TOKENS` are retired and cannot alter it; stored old presets
may retain the field without reactivating early summaries. There is no replacement
setting. Read-only v1 gauge/receipt economic-target fields remain zero for
ordinary conversations (the separate Coordinator role policy below records its
role working set); historical receipts keep their original values. Manual compaction, mandatory admission,
reactive recovery, source preservation and complete-summary requirements remain.
No task-age, token-spend or total-round limit is introduced.

The resident restart tests for SQLite and TofuDB use a model window that
admits the current tool definitions and forces compaction of settled history.
A separate pair of tests covers refusal before provider dispatch when the
tool definitions alone exceed the input ceiling.

**Coordinator working-set policy (2026-11-27, owner decision; continuation fix 2026-11-30).** A
dispatch-only Coordinator's transcript is evidence, not authority: its
actionable state is the task board, open owner questions, pending Worker
settlements and the current request. Unlike an ordinary task, its conversation
lives for months and every round re-sends the working set. Automatic L2
therefore uses a 180K working-set ceiling for any dispatch-only Coordinator
Turn — covering ordinary Coordinator Turns (`_coordinatorDispatchScope`), bound
Coordinator continuation grants (`_projectDispatchRole.coordinatorScope`, via
`is_dispatch_only_coordinator`), and the provision marker before first tool
admission — while the route-window safety ceiling remains unchanged and
authoritative. Problem (2026-11-30): `_coordinator_working_set` and
`_dispatch_only_coordinator` checked only `_coordinatorDispatchScope` and
`config._coordinatorProvision`, missing Coordinator continuation Turns (whose
validated scope lives on `_projectDispatchRole`), and `force_compact_if_needed`
still passed `_proactive_economic=True`, causing the 1-round payback gate to
veto Coordinator compactions on low-cache-read routes (`cacheReadMul` 0.02–0.05).
Decision: share `pinned_coordinator_scope` / `is_dispatch_only_coordinator`
across compaction, project guidance, and Watchdog routing, and run authoritative
role/pricing-tier automatic triggers without the 1-round speculative ROI veto.
Ordinary conversations without a provider pricing cliff keep the single window
trigger. This is a role policy, not the retired configurable economic target:
it has no request field, environment variable or setting, and it never raises a
physical limit.

**Provider pricing-tier cliff boundary (2026-11-30, owner decision).**
Problem: OpenAI GPT-5.5/5.6/6.x routes (`gpt-6.1-terra`, `gpt-6.2-sol`) double
all input and cached-input rates and raise output rates 1.5x once a request
exceeds 272,000 prompt tokens (`long_context_threshold`), yet a 500K route
compacted only at 327,600 (1M routes at 777,600). Production metering
(2026-11-27..29) showed rounds above 272K accounted for 50.0% of all GPT spend
($324.80 of $650.23). Decision: `_pricing_tier_compaction_ceiling` consults the
active route's resolved rate card via `first_pricing_increase_boundary(model,
provider_id)` and lowers the automatic L2 trigger to that external tier's
inclusive `maxPromptTokens` whenever it sits below the route-window safety
ceiling and strictly above `MICRO_HOT_TAIL_TOKENS` (48K, preventing compaction
thrash on legacy 16K/32K tiers smaller than the live tool tail). Flat-rate
models and flat gateway overrides return `None` and stay on route-window safety;
legacy `compaction.workingSetTokens` and `TOFU_WORKING_CONTEXT_TOKENS` remain
retired and ignored. Alternatives rejected: adding a configurable token cap
(tuning knob, AGENTS.md principle 5); compacting legacy 16K/32K tiers (smaller
than the uncompressed hot tool tail); letting the 1-round speculative ROI gate
veto tier-cliff compaction (a 272K->82K rewrite pays back in ~4-5 rounds on
Workers averaging 67 rounds, so a 1-round horizon always declines it).
A Coordinator's mandatory admission, manual, reactive and dispatch-guard paths
are unchanged; the earlier and the safety trigger are both recorded on the
receipt. The L2 summary prompt carries a dispatch-only addendum: it preserves
the current owner request, open board rows with typed blockers, unanswered
owner questions and actionable Worker states, and drops old tool receipts and
polling snapshots. The working-set bound and the state-first summary are one
policy.

**Final-admission tier enforcement (2026-12-01).** The per-round gate runs
before the round inbox, per-turn attachments and the final tool surface are
injected (`_round_message_hygiene`), so the complete request can grow past
the tier after that gate already admitted the working view. Measured evidence:
a `gpt-6.1-terra` round with prompt 299,279, cached 3,012 (1.0%) and completion
22,333 cost $0.7603 at the `>272K` 2x tier. `enforce_dispatch_prompt_limit` now
re-checks the complete measurement: when it lies between a proven provider
tier boundary and the physical window ceiling, the existing zero-LLM pressure
L1 runs first, then the unchanged semantic L2 with the same 30% preservation
ratio as the proactive tier trigger. The physical ceiling stays authoritative,
so a failed or insufficient summary still admits a physically fitting prompt
instead of refusing it, and the next round retries. Flat-rate models and tiers
at or below `MICRO_HOT_TAIL_TOKENS` are unaffected; the compaction source plan,
summary model, archive/receipt and summary quality are unchanged.
`TOFU_PRICING_TIER_DISPATCH_GUARD=0` is the rollback switch (a kill switch, not
a tunable target); unset keeps the guard enabled.

**Continuity window cap (owner decision 2026-11-27).** A task's admission window
never grows above the window recorded on its previous round. A fallback or a
model switch to a larger route therefore keeps the working window the task
already built its context for; starting a new conversation adopts the larger
route. The cap only lowers the admission window and never raises a physical
limit. A route smaller than the previous window wins unchanged, and the first
round has no previous window to cap.

**Timing, not just break-even.** Positive savings against “never compact” do not
prove that now is cheaper than waiting. Compare equal future work, including:

- compact now: summary cost + new-prefix cache write + subsequent request costs
  + any extra reads needed after the rewrite;
- compact later: cached reads while waiting + the later summary/cache write
  + subsequent request costs + its extra reads.

Stable cheap cache reads reduce the cost of waiting. Delaying can fold more cold
material into fewer summaries and preserve evidence longer. Cached tokens still
cost something, however, so a larger one-time reduction does not establish a
lower total bill. Remaining work, future cache hits, summary retention and
re-reading costs are not known exactly; the current rewrite ROI equation does
not prove an optimal stopping time. It cannot independently authorize automatic
L2. Optional deterministic L1 projections retain their own next-request/adoption
checks, and required window recovery always wins over cost.

**Alternatives rejected.** A configurable 128K/300K ceiling moves an unproven
tradeoff to the operator; “positive ROI means compact immediately” ignores the
wait alternative; predicting a fixed number of remaining rounds invents a task
horizon. Waiting for literal window exhaustion omits output/recovery space.
Window safety is a continuity-first policy, not a claim of minimum possible
spending. Gate regressions preserve 150K and 300K prompts on a 1M route despite
legacy overrides, while 900K still requires recovery. Live quality and total-cost
claims require paired execution evidence; the bounded incident sample above is
not that comparison.

## Serving-unit measurement

**Problem (2026-11-09).** Prompt admission, the compaction gate and the
selected-slot guard compared each window with Tofu's local tiktoken count.
Serving models tokenize differently: over persisted request rounds Claude
counted 1.09-2.22x Tofu's count of the same request (median 1.69, 6,478
requests in 37 conversations), Kimi 0.88-1.20x (median 1.04, 5,421) and
DeepSeek 1.00-1.17x (105).
The Watchdog transcript reached 926-942K Claude tokens while Tofu counted about
642K, so every request was admitted untrimmed. Worker `12d175fc` (turn
`411d2578`) ran on kimi-k3.1-pro to R246 (657,055 local, 682,153 Kimi
tokens); R247 was rescued onto claude-opus-5.5, whose provider refused it
("prompt too long: 1,075,092 > 1,000,000") because the slot guard saw only the
local count. It recurred on 2026-11-13: after the 23:21 restart, worker
`a0f217eb`'s resumed attempt sent R1437 to claude-opus-5.5 at Tofu's 650,002
(its R1436 had run on kimi-k3.1-pro) and Claude counted 1,016,533 > 1,000,000.
The previous corrections were tuned knobs that ignored the serving model: a
1.7x entropy floor, a task-local EWMA calibration that needed a paired second
round (cold for every task, so for every restart and resumed attempt), and a
1.5x slack on a down-only provider anchor.

**Decision.** `packages/tofu-compaction/src/` estimates and budgets every request in
the serving model's units, and every window comparison uses that measurement:

- `provider_count`: the provider-reported prompt tokens of the owner's previous
  admitted request to the same serving model, bound to that request's
  content-free ledger (one identity and local count per message and for the
  tool surface), plus what changed since. Added entries are charged at the
  family's measured maximum provider/local ratio and removed entries credited
  at the measured minimum; an anchor counted outside that range widens it, so
  the fact never outranks the provider.
- `measured_bound`: the local count times the family's measured maximum, when
  no provider count applies (first request of an owner or model, process
  restart, LRU eviction, a rebuilt fallback or reactive body) or when it is
  tighter than the anchored count (after compaction removed most of a request).
- `local_unbounded`: the local count, flagged, for a family without a measured
  fact.

Replayed opaque reasoning (Responses `encrypted_content`, Claude
`redacted_thinking`) is invisible to every local count, so the provider's
reported reserve for it is added under either bound.

The ratios are maintained facts in `lib/model_info/token_unit_facts.json`
(range, samples, members, conversations and window per family), derived by
`scripts/` from persisted rounds and validated by
`lib/model_info/`. There is no environment or configuration
override; a provider count outside the range logs a request to regenerate them.
A maximum measured from a sample bounds only the content it saw: on
2026-11-13 per-request pairs in four conversations reached 2.22x, above the
1.98x then recorded, and the facts were regenerated over every conversation
the out-of-range pairs named.

The serving model is `task['model']` (it follows fallback and model switches)
or the native route's model. The round body carries its admission's
measurement (`_admitted_serving_units`); the stream settlement records the
provider count for the logical model that actually served (pool rescue
included) against that measurement's ledger, and a rebuilt body carries none,
so its count is not kept. Counts are content-bound and never expire by age. The
selected-slot guard and stream ingress convert the body's local recount to the
slot's logical model's units; the admission measurement applies only to the
model it measured, so a fallback, failover or pool-rescue destination is
re-measured in its own units. `_admitted_input_tokens` and
`requestIdentity.admitted_input_tokens` are serving units;
`admitted_local_tokens` keeps the local recount for the facts.

**Cost.** A request without a provider count is charged at the measured
maximum. At the current facts (cold, 128,000 requested output):

| Request | Model | Tofu local | Measured | Window | Trigger | Cold result |
|---|---|---|---|---|---|---|
| R1437 above (2026-11-13) | claude-opus-5.5 | 650,002 | 1,442,160 | 1,000,000 | 777,600 | compact (provider: 1,016,533) |
| R246 above | claude-opus-5.5 | 657,055 | 1,457,808 | 1,000,000 | 777,600 | compact (provider: 1,075,092 at R247) |
| R246 above | kimi-k3.1-pro | 657,055 | 789,583 | 1,048,576 | 821,318 | admit (provider: 682,153) |
| R246 above | deepseek-v4.x | 657,055 | 767,309 | 1,000,000 | 777,600 | admit |
| Router, 721K Kimi tokens | kimi-k3.1-pro | 678,014 | 814,770 | 1,048,576 | 821,318 | admit |
| Coordinator median | claude-opus-5.5 | 475,000 | 1,053,883 | 1,000,000 | 777,600 | compact |

A cold Claude conversation is compacted above about 350K local tokens, while
its median real size reaches the trigger near 460K, so after a restart a large
Claude conversation may summarize once early. Every later request of the owner
is provider-anchored and measured at the provider's count plus its change.

**Alternatives rejected.** A fixed ratio such as 1.51x is a tuning knob that
under-counts the measured 2.22x tail and over-counts Kimi. Provider count-token
APIs need the selected route's credential before route selection and an exact
wire translation, and the gateway routes offer none. No offline tokenizer for
these models is installed (Claude publishes none). Scaling by the owner's
previous provider/local ratio is not a bound: on consecutive Claude rounds it
under-counted by up to 26.7%. Persisting request ledgers so counts survive a
restart would change the Turn projection contract; it is left until restart
cold starts are measured to matter.

Specifications: the owning crate's test suite (provider count
above the ceiling compacts first, previous-round provider count, cold bound,
model switch, compaction gate, cross-turn anchoring, full-prompt settlement,
the 2026-11-13 resumed request switched to Claude with no count or only
Kimi's), the owning crate's test suite (the exact
1,075,092 pool rescue and 1,016,533 resumed request, a smaller-window
fallback, same-model reuse),
the owning crate's test suite (arithmetic, retention, opaque
reserve), the owning crate's test suite (edits,
reconstruction and other models never reuse a count) and
the owning crate's test suite.

## Native route scope

Native application admission binds the compiled route's declared window, actual
clamped output and logical counter model through native_context_scope. Matching
owner/task/model identities are required; learned provider/wire limits can only
shrink the declaration. The scope resets after the canonical preparer completes.
The native stdio contract owns tool projection for both Rust requests and Python
counting. Semantic L2 needs an existing authorized pin whose matching slots have
the compiled owner/provider/offering/deployment/connection/credential identity;
without that port, native pressure refuses rather than selecting a global route.
Ordinary slot-based admission retains its route window; its configured output
cap is resolved against current input before being used as a reservation.

**Problem.** Model-routing v2 declared Model/Offering context windows were not
carried into runtime Slots. Compaction consulted the separate legacy registry
and model-name estimates; a configured 1M route could therefore run as 128K.
Separately, final admission forced the economic working-set target after the
proactive ROI gate had declined a cache-negative rewrite. A 48K L1 tool tail
was incorrectly treated as if it bounded all messages despite cache protection
and reasoning replay.

**Decision.** Both pooled and request-scoped Slots carry the smaller declared
Model/Offering window. `packages/tofu-model-routing/` resolves only within
an execution pin or explicit owner, conservatively intersecting matching route
candidates; the selected slot remains authoritative on retry/fallback. Learned
provider/wire shrink can reduce the declared window, never expand an Offering
restriction. Body construction, completion clamping and final transport
recount receive that same window. No alternate persisted registry is created.
The existing conservative window-safety reserves remain; this change does not
claim that larger prompts or smaller output reserves are risk-free.

Every dispatch, including the first, now uses the same route-derived safety
ceiling and full rendered-prompt measurement. The former fixed 256K first-round
host ceiling is removed. Explicit requested output is reserved within physical
capacity. Model pricing tiers and economic targets cannot force a summary below
safety pressure, and mandatory pressure cannot justify an incomplete summary:
failure preserves history and refuses the overfull dispatch.

**Post-loop synthesis.** An empty normal completion after web reads may make
one synthesis request. It uses a detached copy of the current working context,
including accepted compaction and owner corrections, then admits the fetched
evidence through the same final round-context gate before building the body or
request snapshot. Counting and output reservation use the synthesis model and
output cap; the task's configured selection is restored afterward. A failed
admission leaves source messages intact and never dispatches the main request.
The existing recovery of an exhausted empty response remains available only
with typed evidence of an observed normal provider stop. Its error clears only
after a verified, nonempty synthesis answer. Other terminal errors, refusals,
output limits and owner Stop settle through their original owner without
synthesis. Preparation failures settle as synthesis errors; Stop during
preparation remains cancellation.
**Problem:** rebuilding from the invocation's original history resurrected
already-compacted input and a second failure could mask the loop's real cause.
**Alternatives rejected:** raising the model window or truncating original
history hides the stale-source bug; retrying after terminal failure bypasses
the existing recovery policy. Specs: `test_post_loop_fallback_admission` and
`test_noprose_fallback_evidence`.

**Problem.** Folding only tool spans retained every intervening assistant row
in a long single turn. A preservation budget therefore did not bound the
actual working projection, and a complete summary could still fail admission.
**Decision.** Automatic L2 treats preceding assistant commentary and reasoning
as part of each execution unit. Cold units enter the same summary in source
order; the latest complete unit, unfinished execution, native policy, current
request and managed state remain intact. Before its single summary call, the
planner measures the attributed retained projection with tools, history
wrappers, summary decorations and managed restoration. It selects a fitting
whole-unit suffix and reserves the actual summary transport allowance, derived
from one quarter of the prompt ceiling and capped at the existing 65,536-token
allowance. If that preferred allowance does not fit the smallest protected
suffix, the summary transport cap uses the measured remaining room, provided
the existing nominal summary target fits. The preferred allowance alone is
never an irreducible floor. Incomplete provider output is still rejected without text slicing.
An impossible required floor refuses before summary spending; an overfull
completed candidate is rejected before archive/adoption. Deterministic suffix
planning performs no model calls or durable writes. Suffix trials are bounded
by the preservation budget's bit length and use pass-local projections; no
worker or retained cache is added.
**Alternatives rejected.** Repeated summary calls add latency and cost;
post-summary head deletion loses evidence; raising admission ceilings conceals
incorrect accounting. Specs: `test_dispatch_compaction_plan` and
`test_compaction_history_wire`.

**Problem.** Append-only project-rule updates and consumed agent inboxes can
accumulate inside a single Turn. Keeping every snapshot and notification in
the protected shell produces a false `irreducible_prompt_floor` even after
several successful summaries.
**Decision.** At pressure-L1 and L2 planning/adoption, the composer retires superseded managed
tail sections only when their canonical hashes and a later replacement are
verified. Current sections, mixed-carrier siblings, system policy and authored
text survive; malformed replacements cannot withdraw earlier policy. Restoration
reserves count the same current sections once. Ordinary appends keep their cache
prefix unchanged; rejected/cancelled candidates leave source messages untouched.
The shared pressure pass can admit a snapshot-only reduction without tools or
a paid summary; insufficient or cache-negative candidates remain speculative.
Consumed non-human inbox deliveries join the following assistant/tool execution
unit and reach the summarizer in source order. Unread deliveries and human
steering remain protected. All child invocations, including those without a
conversation ID or durable storage, retain source on summary failure through the
same live-task policy used by L2 and reactive recovery.
**Alternatives rejected.** Keeping all superseded snapshots makes the floor grow
without bound; rewriting every round breaks cache reuse; treating agent evidence
as human instruction creates false authority. Specs:
`test_compaction_accumulated_context`, `test_context_snapshot_compaction`.

## Output cap versus bound reservation

**Problem.** Ordinary `config.maxTokens` is an output cap subject to later body
clamping, not an already-bound allocation. Subtracting a 128,000-token default
from a 128,000-token route before counting its prompt collapsed the local
ceiling to one token, even for 15,197 message + 13,833 schema = 29,030 input
tokens. The 80,640-token window-safety ceiling was not the defect.

**Decision.** `_admission_budget.resolve_admission_budget` accepts a current
full rendered `input_tokens` count. Ordinary caps use the existing family,
learned model and authorized route output clamps, followed by the canonical
completion-window clamp (10% input margin, 512-token overhead and existing
1,024-token floor). The prompt ceiling is still the smaller of window safety
and window minus resolved completion; economics never raises it. The clamp can
consume validated full-input evidence without message rescanning. Missing or
invalid evidence plans at the safety boundary, never from a stale task receipt;
body construction and final selected-slot recount remain authoritative. No
configuration, registry, dispatch or accounting allocation is written.

For an ordinary 128K cap allowing the full output range, 29,030 current input
resolves to 95,555 completion and a 32,445 prompt ceiling: the input fits with
headroom. Without current evidence, safety-boundary planning retains the
80,640 ceiling. A smaller explicit cap is never raised. Included schemas count
once, in the complete input; they are not a second output reservation.

Native `output_tokens` from the matching owned scope is strict and already
bound: Python never reclamps it to admit a prompt. A native 127,999 reservation
in a 128,000 window therefore correctly leaves a one-token ceiling and refuses
the incident-sized prompt. Native ownership and learned window shrink remain
unchanged. Over-safety input still requires compaction and fail-closed refusal
when the complete required projection cannot fit.

Current-input callers refresh resolution after every changed measured
projection (L1, retention, summary and recomposition), not only at entry. A
failed-summary physical-fit check must use the same resolved output/window
and must not bypass mandatory safety pressure. When the summary fails and the
prompt no longer physically fits, the local refusal is the retryable
`context_compaction` envelope (warning, `providerReached: false`, bounded
reason) rather than a fatal internal error; the existing whole-turn retry
re-attempts it under its finite budget and backoff, and live history is never
truncated to manufacture a fit. A same-dispatch request repair (an optional
control the summary route cannot represent) usually succeeds before any
retry is needed. Receipts distinguish the output
policy, requested and capped output, resolved output, resolution input and their
sources; the archive preserves those fields, including an absent explicit cap
as null. Aggregate reserved headroom includes safety and must not be labelled
as output alone. Dispatch details explain the message/schema split, route
window and headroom; snapshot message estimates remain a separate scope.
These content-free diagnostics never authorize reuse of a historical count.

**Alternatives rejected.** Increasing the ceiling hides accounting defects;
a universal fixed completion cap wastes larger-model capability; treating
ordinary caps as strict native reservations creates false refusals; reclamping
native reservations violates their issued accounting ownership. Reimplementing
the completion margin in compaction would create drifting budget authorities.

Verification: the owning crate's test suite exercises real
admission/body construction with controlled complete counter results, initial
and later rounds, changing input, output floors, route/learned caps, native
isolation and strict reservation refusal, and mandatory compaction failure.
These are offline boundary specifications, not live provider acceptance claims.

## AA-cheapest compression-first routing
**Problem.** Parent-provider/family restrictions and mandatory benchmark/profile
coverage exclude usable owner-authorized summarizers, including cross-family
subscription endpoints. AA-first ranking could instead pay more than a usable
cheaper route.
**Decision.** Task-owned summaries default to `aa-cheapest` (`qualified-cheapest`
is a compatibility alias). All compiler-authorized enabled text routes compete,
independently of main provider/family and optional AA/profile coverage. Explicit
`main` opts out; the main task model and configuration never change.

Native candidates come from all enabled authorized chat Offerings in the
same owner/tenant repository, compiled by the existing `RouteCandidateCompiler`.
Discovery is secret-free and never mutates the main model/group. Candidate
discovery uses the shared compiler's demand-sized default, not a retired
request-slot cap; only the chosen witness is minted at dispatch. Dispatch mints
one separately owned candidate (no automatic model fallback), binds stable
provider/access/offering/deployment/connection/credential identity and revision
before resolving plaintext, nests/restores the provider pin, and disposes and
neutralizes credential references after accounting even on cancellation or
`BaseException`. The parent native binding must pass its existing readiness
check before discovery. Full parent witnesses are recompiled against the same
repository revision; their credential kind determines resource policy, not OAuth
transport. An independently authorized mixed-parent group may plan privately only
with complete witnesses; an incompatible issued native binding still refuses.
Legacy callers without usable native authority retain the existing same-pin
API-only AA cost-first policy. Native API mains admit subscription/resource
alternatives only when their declared capacity cannot fit the summary; a fitting
paid main is itself the paid baseline: a paid alternative needs strictly lower
projected spend than its known price, and an unknown main price admits none.
Subscription mains and paid mains that cannot fit admit the cheapest known-price
paid route without a price comparison. Every candidate needs confirmed identity, text
capability and context/output headroom from shared declared/family/learned clamps.
Missing Deployment output limits use the same model/route clamp as transport,
not an invented limit or an unconditional rejection.

**Absent legacy main supply.** A continuation may have no strict main-model match
in its already initialized legacy picker scope even while the owner repository
admits other summarizers. Under `aa-cheapest`, use the same independent compiler
and private mint in this case, with no reachable main price baseline. Paid
candidates still need both known quotes and pass billing-stop admission; owner
resources rank after them. A present but unjoinable or ambiguous main, cold or
invalidated picker, conflicting identity, separate request-owned authority, or
incompatible issued native binding is not proof of absent legacy supply. This
path never treats a cold pool as empty or selects an ambient slot. Quotes do not
initialize the pool; unquoted dispatch can complete the ordinary pool load before
rechecking strict model presence. Endpoint admission is unchanged. The rejected alternatives are selecting whichever slot
happens to be visible and treating every failed main join as permission to spend.
A request-local exact witness exclusion affects only that revision's route;
credential-source exclusions remain separate and can cover credential aliases.
Specs: the owning crate's test suite.

The auxiliary transport allowance is bounded by the existing shared output
clamp and remaining learned context, but never below the priced summary target;
complete-output validation still refuses truncation. Early source planning may
reserve the larger allowance conservatively. Legacy API compatibility preserves
its historical default behavior.
The existing `cached_routing_scores` authority excludes stale, ambiguous and
unmatched score evidence, not otherwise usable routes, without fetching inline.
Routing reads fresh exact AA Intelligence evidence from the same bounded
24-hour `aa_index/models.json` cache that feeds the Settings projection;
creator-mismatched, ambiguous, expired and variant-prefix rows never rank.
Missing AA is unknown, not zero;
zero is a valid known score. Ordinal quality/roles/auto-selectability are not
summary-specific AA thresholds. This compression policy does not change their
meaning for other model-selection consumers.

For native routes, evaluate every deployment/credential witness before ranking;
a first unusable or expensive witness must not hide a later valid one.
Known-price paid APIs rank before already-authorized
subscription/OAuth/local resources (ranking `paid_api_then_resource_cost_aa`;
receipt `resourceTier` 0 is paid API, 1 owner resource). Within each class prefer
projected paid cost or maintained resource-reference cost, then known exact AA
descending, declared lightness and stable full route identity.
Missing resource proxies/scores do not block eligibility and are never zero.
Paid-to-paid selection needs strict savings against the best reachable known main
cost whenever that main can serve the summary.
Legacy groups still use worst reachable candidate cost and weakest exact AA.
Credential kinds `oauth`, `subscription`, and `local_identity` express resource
access; explicit `subscription` can use an API-key envelope. A plain API key or
provider brand does not prove subscription billing. A route's price is its
Offering's own request-name rate card (`actual_pricing`); without one it is the
model's maintained price through the verified lookup that summary settlement and
main-route economics share (`_lookup_verified_pricing`), so a quote matches the
booked cost. A route with neither, or with an invalid declared card, stays unknown
and unqualified; unknown is never free. Subscription reference pricing is a
resource proxy, never zero or known marginal cash cost. Confirmed text admission
without optional quality evidence records `routing_admission` with a null score;
complete-output adoption checks still reject partial or unusable summaries.
Summaries have no cost ceiling; `compaction.summaryMaxCostUsd` is retired and
ignored. The maximum quote at the admitted output allowance is still recorded so
dispatch can refuse a higher re-quote.
CNY quotes, a declared rate card or a maintained price alike, use the pricing
owner's current `usdToCny` snapshot, the rate returned-usage pricing books with,
never a separately hardcoded exchange rate; missing or invalid CNY exchange
evidence leaves the route unpriced. This is a current-rate quote, not a
fixed-FX bill guarantee.
Explicit `main` and `disableModelFallback` prohibit auxiliary compiler/mint work.
Dispatch still revalidates stable identity, quote and resource policy before
optional spending; route drift or a higher quote refuses and keeps source.
Decision: preflight and dispatch price one pure composition of the summary
request (`compose_summary_input` in
`packages/tofu-compaction/`, archived prior receipt and
evidence-ledger policy included), so an unchanged route re-quotes exactly; only
dispatch logs that input and records the ledger on the task. Problem: an
approximated preflight (fixed ledger reserve, no archived receipt) under-quoted
the sent request after a cold rebuild, and revalidation then refused the route
preflight had chosen (`summary_route_revalidation_failed`). Alternatives
rejected: a re-quote tolerance lets dispatch exceed its authorized quote; handing
the preflight prompt to dispatch adds a second request authority across
blocking route selection. `test_summary_routing` pins the equal quotes.
Capture task principal/owner/tenant, parent pins and compaction/fallback policy
before the first discovery wait, then compare after discovery and immediately
before and after credential materialization. Initial and replacement candidates
share this fence: an opt-out or authority mutation while a read waits cannot
become the baseline for a new auxiliary request. Principal identity is compared
in canonical form: the owner read's identical compatibility stamp on an older
task is not drift, while a changed owner or tenant still refuses. This control assumes task
policy can change during blocking discovery/materialization; remove it only
when those operations consume one immutable authorized invocation snapshot.
`test_summary_credential_resilience` covers initial and replacement drift.
Receipts optionally record bounded `summary.route.selectionBasis` (score,
exact-match source, timestamp, ranking and eligible-route count) separately
from price evidence. The canonical knob/qualification contract is
`contracts/config_knobs_v1.json`.

**Complete issued-parent quote fence.** Problem: picker-visible siblings and a
fresh profile revision could hide a disposed or changed member of the original
issued group; unchanged model/price was not unchanged authority. Decision: one
readiness owner validates the primary and every issued handle, original
owner/tenant/revision, detached slot witnesses and exact indexed picker membership,
including when no native ContextVar is bound. Explicit main/disable and retained-main
AA quotes bind this same complete group without auxiliary discovery. Initial
selection, requalification and dispatch compare detached authority before effects.
The existing private request digest includes these parents, the caller's quote
constraints and actual output allowance: a stale quote is refused, while a newly
valid authorization is not suppressed by the old failure. No candidate, retry,
price or time setting is added. Rejected: global slot walks, replacing issuance
with a fresh profile revision, checking only the chosen credential or price, and
reusing a failed request identity after its authorization changed. Specifications:
the owning crate's test suite and
the owning crate's test suite.

**Paid APIs before owner resources (owner decision 2026-11-02).** Problem:
subscription/local resources ranked first, so summaries spent the owner's
personal subscription quota while organization-billed API routes were
authorized. Decision: known-price paid APIs rank first and owner resources are
the fallback, skipped for a paid main that fits the summary. Rejected: resources
first (spends personal quota while organization-billed routes exist); requiring
subscription-main paid alternates to beat the subscription model's list price
(hands summaries back to the owner's quota whenever every organization-billed
route is pricier); a per-owner billing-preference setting (a knob without a
second consumer). Specs: the owning crate's test suite
(`test_paid_main_that_fits_never_borrows_owner_subscription`).

**Model price fallback and no summary cost ceiling (owner decision
2026-11-02).** Problem: Offerings seeded without their own request-name rate card
(the Meituan gateway's claude-opus-5.5 and kimi-k3.1-pro carry only a legacy
blended `cost` hint) counted as unpriced in summary routing and settlement,
although native main-turn settlement already priced them at their model's
maintained price. An unpriced paid main therefore admitted no paid alternate and
the owner's subscription kept summarizing. The fixed `summaryMaxCostUsd` quote
ceiling (0.05 USD at the full output allowance) also excluded cheap paid routes
as inputs grew: a 2M-token input costs 0.15 USD even at 0.075 USD per million.
Decision: a route without its own rate card is priced at its model's maintained
price in planning, settlement and main-route economics alike, and summaries have
no cost ceiling. Spend stays bounded by known prices: a paid main that can serve
the summary admits only strictly cheaper paid routes. Rejected: keeping such
routes unpriced until a rate card is seeded (the subscription keeps serving while
settlement already uses the model price); any fixed or configurable dollar
ceiling (wrong as context grows, and a tuning knob); paid alternates for a
fitting main whose price stays unknown (nothing would bound them). Specs:
the owning crate's test suite
(`test_offerings_without_rate_cards_are_priced_and_billed_at_model_price`),
the owning crate's test suite
(`test_retired_cost_ceiling_never_blocks_a_long_context_paid_summary`),
the owning crate's test suite
(`test_summary_call_without_provider_rate_card_uses_model_price`).

**Limits and rejected alternatives.** AA is an accepted general-intelligence
proxy, not a measured summary-fidelity or latency guarantee; thinking remains
disabled on the summary call, and complete-candidate validation still controls
adoption. Reject a hidden price band, AA-first higher spending, ordinal-tier
blocking despite exact AA, variant score inheritance, stale-score ranking and
silent unqualified fallback after the chosen route fails. Authorized paid
subscription alternatives are an explicit policy, not a transport escape hatch.

**Credential availability after qualification.** A secret-free route witness does
not prove that its host-local login dependency is currently usable. Only a typed
subscription-credential availability failure, or an unsent sign-in requirement
(`SubscriptionLoginRequiredError`), with no observed work across the whole logical
attempt permits requalification. The existing same-source recovery runs first for
transient availability failures; a sign-in requirement skips it because retrying
the same login cannot satisfy it. Then one request may try at most three
independently qualified routes.
Dispatcher restart/failed-attempt observations, reasoning/content, returned output,
permanent binding failures and owner cancellation prohibit this recovery. A final
local exception alone cannot certify that earlier transport work was unsent.

Exclusions remain request-local: exact credential IDs, encrypted secret references
and the materialized owner/tenant Codex resolver exclude aliases without excluding
a model using an independent credential. Neither provider branding nor a resource
kind is source identity. The next route is compiled and minted only after the old
group closes, at the original owner/tenant and catalog revision, with unchanged
parent witnesses/policy. Task principal, pins and fallback policy are rechecked
after candidate discovery returns, before mint; a blocking read cannot extend an
earlier task-authority snapshot. Capacity and maximum paid quote are recalculated using
the original rendered input, nominal target and caller output allowance, not a
failed route's smaller clamp. Explicit `main`, fallback opt-outs and an expected
optional-rewrite quote never reselect. Alias checks are bounded by initial finite
eligible supply; one SummaryBudget spans every route and suppresses unchanged
failed requests. Teardown failure stops adoption/reselection and withdraws any
credential cause. The auxiliary lifecycle retains an incompletely disposed group
through one bounded retry of the existing idempotent disposer; the first cleanup
failure still propagates. Before release, these already-retiring owned slots are
marked unavailable in memory; this neither changes catalog policy nor key health.
An already-disposed group's observer failure is not replayed. A persistent release
failure stays explicit and fenced after the bounded retry, never an apparently
successful teardown. This protects physical detachment, not another model attempt
or success.
No account, slot pool or login binding is added.

When no independent auxiliary credential qualifies, the summary may use the
task's own already-authorized main route exactly once: the strict main model
under the parent pin captured before discovery, within the same three-route
bound. This grants no new catalog, provider or model authority; it is the route
the turn would dispatch anyway. Only a main whose every slot shares the failed
Codex resolver is refused (it cannot help). A parent group that also holds an
independent grant of the main model (an API-key deployment beside the Codex
login) qualifies: dispatch's request-local credential-outage routing excludes
the shared-resolver slots and serves that grant. An expected optional-rewrite
quote, explicit `main`/fallback opt-outs, authority drift and owner Stop also
refuse. A main attempt that reaches its provider and fails is no longer an
unsent outage, so no credential cause is published for it. Rejected
alternatives: refusing a large turn while its own route could summarize, and
refusing whenever any parent slot shares the failed resolver, which refused
turns whose independent deployment of the same model was healthy. Remove when
the auxiliary owner admits the parent route as an ordinary qualified candidate
with equal guards.

**Sign-in-required summary routes (2026-10-24).** Problem: the cheapest
qualified summary route was a local Codex login whose access token had expired
and whose refresh Codex rejected, so outbound preparation raised
`SubscriptionLoginRequiredError` before ingress. Requalification accepted only
typed availability failures, so every compaction ended `summary_dispatch_failed`
with 0% reduction while the task's own main route was healthy. Decision: an unsent
sign-in requirement excludes that credential for the request and requalifies an
independent route, or the authorized main route once, under every guard above. It
is never availability evidence: no same-login retry, no `summary.failure`, a failed
attempt row without `authIssue`/`credentialSource`, and `summary_dispatch_failed`
when nothing else qualifies. Dispatch learns it like a source outage
(`credential_source_unavailable:sign_in_required`, see the next record), so later
selections skip the signed-out login while it cools. That includes a proactive
quote: one quoted optional summary still never reselects, but the next quote is
priced on the route that will actually serve it. Rejected: projecting sign-in as
`summary_credentials_unavailable` (the receipt contract excludes sign-in expiry;
final admission would re-raise a false availability cause); treating it as a
permanent binding failure that refuses requalification (a login nobody chose for
summaries then blocks every compaction); leaving it unlearned (the signed-out login
stayed ranked first, so every later compaction and every proactive quote retried
it). Specs: the owning crate's test suite
(`test_sign_in_required_*`) and the owning crate's test suite.

**Learned credential outages (2026-10-23).** Problem: request-local exclusions
end with the summary, so every later compaction ranked the same broken Codex
login first (the top-ranked authorized resource) and rediscovered the identical
unsent outage. Decision: dispatch's credential-outage routing learns the
proven-unsent `SubscriptionCredentialUnavailableError` or
`SubscriptionLoginRequiredError` as
`credential_source_unavailable` in the owner/tenant `owner_health_registry`
(`packages/tofu-model-routing/`, `docs/modules/llm_io.md`); the summary only
consumes that fact. One outage is one failure: observations while the
credential still cools (the three same-source recovery attempts, each
re-admitting the demoted slot, or concurrent requests) neither escalate nor
extend it, so the first cooldown is 300 s, doubling only when the outage
outlives it (capped by the one-hour TTL). `select_auxiliary_route` alone filters
cooled candidates; `mint_auxiliary_route` treats the selected witness as
authoritative, so a credential cooled by a concurrent request between selection
and mint is still tried (demoted, never stranded) and its own typed failure
requalifies. A completed auxiliary summary clears its exact route. Parent-route
witnesses stay health-blind because they prove identity, not availability. The
table is reconstructible process memory, LRU-bounded by owner count; nothing is
persisted and no owner or tenant reads another's facts. Request-local
exclusions, quotes, opt-outs, authority fences, `MAX_SUMMARY_ATTEMPTS`, the
one-time main fallback and teardown semantics are unchanged. Rejected: a
durable or provider-global outage flag (a restart or repaired login must heal
it, and one owner's source must not steer another's); promoting request-local
exclusions to process scope (no expiry, no owner boundary); a second,
summary-level recorder (with per-attempt escalation one outage became
failures=4, 2400 s); filtering health again at mint (the race raised `planned
route changed` outside outage handling and failed the summary); catching that
error and reselecting (more machinery than trusting the selected plan).

**Recorded billing stops (2026-11-03).** Problem: a paid auxiliary route whose
account ran out of credit answered HTTP 402. Dispatch recorded the key-wide stop
in key-stats (`docs/modules/auth_providers_billing.md`, daily key health), but
`select_auxiliary_route` read only learned route health, and ordinary admission
promoted the sole stopped credential as last resort. Every later compaction
ranked the same dead route first and paid nothing for another 402, ending
`summary_dispatch_failed` with 0% reduction (163 402s across 9 tasks in one
day) while the task's own route stayed healthy. Decision: an owner-wide
auxiliary summary is optional work. Selection drops a candidate when
`lib.key_stats.is_key_refused_for_optional_work` refuses its minted slot's
identity (`candidate_key_stats_identity`: owner+Provider namespace,
Credential, Deployment wire model): a key-wide stop, a stop for that wire
model, or an explicit user disable. A stop recorded this day beats a manual ON,
as strict admission requires; an explicit re-enable clears it and the route
returns. `SummaryTransport` dispatches every request-owned route under
`strict_billing_stop_admission()`, so a stop recorded between selection and
mint is refused before ingress instead of promoted; the task's own route keeps
attended user-supremacy admission. As with cooldowns the plan changes and the
request identity stays the health-blind leader, so the failed request is never
re-bought; a later compaction over new source routes around the stop. A
wholly stopped supply leaves the authorized main route as the only summary
route, under the existing rules. Rejected: copying 402 into
`owner_health_registry` (a second billing authority with a TTL that would
re-try a dead account every cooldown and ignore an explicit re-enable); a
per-summary 402 retry/fallback ladder (each later compaction would still pay
one failed attempt first); reading key-stats again at mint (the same race the
cooldown record rejects, now covered by strict dispatch admission). Spec:
the owning crate's test suite.

These controls assume host-local source availability can change after discovery;
remove them only when the common auxiliary dispatch owner provides equivalent
whole-attempt ingress, exact-source, quote and joined-cleanup guarantees. All
unavailable routes still preserve live/transient source and refuse overfull main
dispatch; recovery is not permission to drop history. No live paid-model
speed/fidelity result is implied. Specs:
the owning crate's test suite.

## Route-budget model knowledge
**Astra capacity and pricing (2026-09-30).** The official [Astra model specification](https://developers.openai.com/api/docs/models/gpt-6-astra)
declares 1,050,000 context tokens and 128,000 maximum output. Exact model knowledge
uses the existing `lib/model_info/data/openai.json` contract rather than a
global 272K subscription-default override. The 272K rate-card threshold
remains economic policy, not capacity or a measured quality optimum. A narrower
registered Offering or learned provider ceiling still wins runtime admission;
no existing registrations are automatically expanded. Generic model knowledge
alone does not prove a live subscription route accepts the public API maximum.
The economic target can request a rewrite but cannot force one. Before local
L2, `_pressure` may evaluate one detached L1 candidate using the same target.
It may fold a warm tool/image prefix, keeps the newest complete tool batch and
all reasoning, and derives the hot tool budget from one quarter of the available
target (capped by the normal 48K tool budget). Adoption requires that the complete
candidate fit the target; optional adoption also uses the shared cache-payback horizon
and minimum reduction gate. Mandatory window/host recovery may bypass ROI.

**Stable-prefix pressure ordering (2026-11-25).** A provider caches a byte
prefix, so a compaction edit invalidates every later token; the one-time write
is the suffix after the first changed message, not the whole prompt. The
pressure owner therefore prices a candidate by that suffix
(`_cache_economics` `rewrite_from_tokens`) and tries a non-tool reduction
first: retiring superseded managed snapshots preserves every tool result and
is adopted whenever it alone reaches the target. Only then does the pass
rewrite cold tool results, and it performs every deterministic cold reduction
(thinking and cold assistant prose included) in that one break instead of
leaving them for a second rewrite.
The dominant early break remains inherent: removing cold tool results starts at
the first cold result, so most of a long replayed-reasoning prompt is written
once. Avoiding that break means not compacting above the security target, which
is the owner-signed `_SUMMARY_TRIGGER_RATIO` policy, not a layout choice.
Specs: the owning crate's test suite.
Optional adoption skips the payback test only when the warm prefix is empty.
Problem (2026-10-22/23): warmth was judged by the previous round's cache read
alone, so every economic Claude pass that followed a cold full write (76 of 76)
looked free and forced a second full write: 7.5M rewritten tokens to remove
3.9M. Decision: the warm prefix is read plus write of the last same-route round,
demoted to the read after two consecutive failed readbacks (definition in
[CONTEXT_COMPACTION.md](CONTEXT_COMPACTION.md)); L2 adoption and the
cache-negative retry witness use the same value. Alternatives rejected: a fixed
cool-down after any write ignores whether the route reads back; treating every
route as warm would block compaction where the upstream cache is not working.
On such a cold route, dropped tokens outside the read prefix count as recurring
savings at the input price, so optional compaction can shrink prompts that the
upstream re-bills in full every round instead of deferring until the window limit.
Problem (2026-10-27): a route reporting neither cache reads nor writes could
never accumulate a failed-readback streak; L2 consequently assigned zero
savings and infinite payback to removing its repeatedly billed input.
Decision: an empty evidenced warm prefix also admits plain-input savings.
Alternatives rejected: pretending a cache write occurred invents evidence;
crediting every warm route's new tail at the recurring plain-input price
ignores that a working cache can retain that tail on the next round. The
existing warm-prefix rewrite cost and verified-price requirement remain intact.
Optional L2 decline diagnostics distinguish missing input pricing, missing
summary pricing and the route-selection reason from a measured negative ROI.
An infinite payback alone is not evidence of a warm cache or a high price;
unknown monetary facts still cannot authorize speculative summary spending.
A candidate that still needs L2 is discarded untouched, avoiding a partial L1
rewrite immediately followed by an L2 rewrite. No summarized durable Turn is
edited. Tools remain paired; unconsumed newest evidence can make L1 insufficient.
Problem (2026-11-04, conv mw2008zee91571): beside a 55K-token tool schema the
quarter-target hot budget was about 18K tokens, so 14 optional passes in one
turn each evicted the working set; the model re-called what the placeholders
named and the next economic pass evicted those re-reads again. Decision: an
optional pass spends the unchanged count/token hot budget first on the newest
live copy of each call whose earlier result is already compacted (same tool
name and canonical arguments), then on recency; a re-fetch that cannot fit is
skipped. Mandatory passes and default cache-safe L1 keep recency selection.
Alternatives rejected: pinning re-fetches beyond the budget grows the candidate
until optional L1 is refused and pressure falls through to L2 or the mandatory
pass; enlarging the hot budget is a tuning knob; pinning in default L1 would
spend its budget on cached-prefix results it never rewrites and evict recent
uncached evidence instead.

The opt-in evidence-ledger archival transform stays on its existing L2 path;
pressure trials never create speculative files. Rejected trials emit no
tool-compacted events, compaction telemetry, or cache-break notifications.
Accepted L1 records the earliest changed message index, preserving detection
of unrelated earlier cache breaks. L1 adoption does not publish an L2 receipt.
Default cache-safe L1 remains cheap on every round; pressure candidates only
run when a compaction gate fires. Economic hysteresis still suppresses repeated
low-yield/negative attempts. The candidate is pass-local O(prompt) memory,
released immediately; there is no new worker, queue or long-lived cache, at most
one candidate plus one deterministic application per decision. Task diagnostics
retain one pressure decision and one budget decision; admission history remains
bounded to eight records. Budget audits include window source, effective window,
economic target and safety ceiling, separating estimates from provider usage.

**Legacy model-name knowledge (the remaining name-based half).**
`lib/model_info/` still resolves windows for models no configured
route declares, and the Context Health Bar reads it through
`per_model`/`resolve_model_context_profile`. Its matching contract is now
explicit and shared:

1. LINE rules parse a tiered line's tier token and generation through one
   parser per family (`lib.model_info._family.deepseek_line_version`), so every
   spelling of one served model resolves identically and a NEWER generation of
   a known line needs no new entry.
2. Needle rules are compared against the separator-folded spelling ('.' / '-' /
   '_' version punctuation is not identity, matching `_folds.family_key`).
3. Family estimates last; unknown stays `None`.

A line's window belongs to the line: `deepseek-v4.1-flash` (catalogue
identity), `deepseek-v4-1-flash`, `deepseek-v4-flash` (legacy wire spelling)
and the versionless canonical `deepseek-flash` are one served model at 1M. The
2026-09-21 gauge report (128K shown for a route enforcing 1M, live on
sankuai/Meituan) came from spelling these as needles `deepseek-flash` /
`deepseek-v4-flash`, neither of which is a substring of an id whose version is
punctuated with a dot, so the V3-era 128K family estimate won silently. The
max-output table (`_max_output._deepseek_max_output`) rides the same parser.

Known bound: `per_model` prefers this knowledge over an Offering's declared
ceiling, so a route whose declared window differs from knowledge can still
display the knowledge value (pinned by `test_context_profile_contract`,
2026-09-04: a discovery claim must not shrink a verified vendor window). The
gate and the gauge agree for every model whose declared window matches its
line's knowledge — the failure mode this contract removes is the silent
family-estimate fallback, and a spec now pins every DeepSeek V4+ spelling
shipped in any template.

**Alternatives considered.** Adding only a DeepSeek spelling would hide the
configuration propagation defect for other gateways. Globally shrinking the L1
hot tail would needlessly rewrite cheap warm prefixes. Increasing all safety
thresholds would reduce output headroom without token-error evidence. Removing
all host limits would break the personal-computer resource budget. None fixes
the conflicting economic and mandatory authorities, so those alternatives are
not used.

Verification: `test_route_context_budget`, `test_compaction_pressure_policy`,
`test_prompt_admission`, `test_wire_input_admission`,
`test_context_profile_contract` (line rules, separator folding, shipped
spellings), `test_claude_line_version` (both generation parsers), and the
existing compaction invariant/pairing/recovery suites. Offline tests verify
decisions and boundaries, not actual provider cache hit rates, TTFT, or
task-quality gains.


## Dispatch recovery

**Problem.** A successful L2 summary can leave an oversized unconsumed tool
batch. A conservative estimate then refuses local admission, while Continue
reconstructs hundreds of already summarized tool records. Estimator calibration
also had no connection to successful main-provider usage.

**Decision.** Final admission measures the final rendered request, including
its selected tool schemas, in the serving model's units
([serving-unit measurement](#serving-unit-measurement)); the provider's count
of each admitted body anchors the owner's next measurement. Discarded billed
retries, rebuilt bodies and summary calls cannot anchor the main request.
Existing physical reserves remain. Local refusal after unsuccessful convergence
raises the typed local compaction error; it is not evidence of provider-window
rejection.

Under mandatory pressure, the newest complete tool batch may keep its calls
and replace oversized textual results with bounded v2 views after exact
owner-scoped artifact retention succeeds. Source reruns do not count as
retention. Persistence failure, cancellation, opaque media and candidates that
still exceed final admission leave the live messages unchanged. Execution
errors remain errors; the durable tool history and side effects are unchanged.
Economic-only pressure retains its existing ROI policy.

Accepted L2 archives may carry an additive `resumeWitness` in the existing
32 KiB receipt. Continue checks fresh owner-scoped history/revision evidence,
policy, late background receipts and the canonical tool-prefix digest against
that witness before reading the saved `postMessages`. It then restores managed
runtime context through the ordinary composer and replays only uncovered tool
rounds. Full checkpoint records still own display, accounting and execution
recovery. Missing/legacy/unaccepted archives, edits, permission/model changes,
unconsumed inbox carriers, unreproducible media and storage errors retain full
canonical replay. No new store or transcript authority is introduced.

Steering does not suppress the witness; it follows the steered-turn
publication rule ([CONTEXT_COMPACTION.md](CONTEXT_COMPACTION.md#continuation-checkpoints)).
A consumed steer stays in the witnessed view, the only place its carrier
survives. The round-drain mark `_inboxDeliveryUnverified` withholds the witness
until the provider consumes every drained inbox carrier, because an unconsumed
one is salvaged to the queue or redelivered from its durable row and restoring
it would deliver it twice. Problem: the witness refused every Turn carrying
`_userSteerInjects`, so an interrupted steered run re-summarized its whole
replay and the rebuild dropped steers the model had already acted on.
Rejected: keeping the refusal; rebuilding steers from the 1,200-character Turn
preview (lossy, a second transcript authority).

Media does not suppress the witness. Image references in the snapshot
(`/api/images/`, `tofu-media:`, remote URLs) are resolved again at dispatch;
captured bytes restore only when `retained_images_reproducible`
(`packages/tofu-tasks/`) proves each payload equals one in the fresh
authoritative projection or the bytes a source recorded on the same message
resolves to now for this owner. A deleted or replaced source refuses as
`media_unavailable`; unprojected attachment refs and provider-native media
have no such proof and refuse. Problem: users attach a screenshot to most
requests, so the old blanket media refusal left every accepted archive without
a witness and each Continue re-summarized the whole replay (one Turn paid three
summaries for one context). Rejected: a separate media witness digest (pinned
and unpinned projections of the same source differ, so it would refuse the
common case) and trusting captured bytes (would resurrect revoked media).
Each checkpoint resume reports its outcome as the `compaction_resume` event;
the Turn timeline marks earlier compactions it did not reuse `superseded`
(`docs/contracts/EVENTS.md`, activity timeline projection).

Resume reads at most eight archive metadata candidates and one matching post
snapshot, bounded by the existing 8 MiB/16,384-message continuation contract.
Digest work is linear in the existing tool prefix; temporary reconstruction is
released after validation. There is no resident pool, queue or extra persisted
message copy. The witness adds roughly 450 bytes to an existing receipt. An
offline synthetic 518-round/2,724,052-character source restored four model
messages in 66 ms with 662,426 additional peak traced bytes on this host;
these are local replay measurements, not provider latency or quality claims.

**Alternatives considered.** Raising the global ceiling would hide estimation
errors and weaken output headroom. Dropping the latest result would discard
unconsumed observations. Replaying and summarizing the entire transcript on
every Continue repeats expensive work; a second resume database would duplicate
authority. Checked reuse of the existing archive avoids those changes.

Verification: the owning crate's test suite, serving-unit
token/admission tests, archive receipt contracts, Continue wire-parity tests,
and existing compaction pairing/cancellation/model-replay suites.

### Round result evidence

**Final delivery accounting.** Single-result and aggregate fitting render known
host facts before measuring each candidate: canonical execution status, typed
failure advice, existing producer recovery, program-input references and bounded
retention notices. Generic and per-file previews use the same finalization port.
The tool pipeline issues eligible program-input metadata before the first fit;
reprojection preserves it inside the same budget. Each pipeline occurrence
revalidates the advertised handle and withdraws inaccessible cached references.
Plain diagnostics use the available final-view allowance without an intermediate
fixed summary cap. Evidence byte counts follow the delivered artifact alias;
canonical recovery references remain unchanged. Canonical retention occurs
outside the fitting search, at most once per single-result projection, and
does not become a model retry. Failed executions never acquire generic source
recovery merely because their diagnostics overflow. Successful source reads
keep their declared recovery policy.

**Problem.** Adding verdicts or recovery metadata after measuring a preview can
exceed the advertised limit; late unclassified failure stamping can also leave
success-only retry advice in the model text. **Decision.** Measure the final
semantic projection while retaining the original canonical capture, with pure
candidate finalization and explicit persistence outcomes. **Alternatives
rejected.** A fixed safety reserve wastes useful context and cannot bound
variable recovery records. A second truncation pass risks losing original
evidence and repeating storage writes. Irreducible required metadata remains
subject to complete-prompt admission rather than being silently discarded.

Verify the owning crate's test suite and
the owning crate's test suite: exact token boundaries,
failed file identities, original recovery/program references, persistence
failure, real pipeline delivery and original-source readback after SQLite and
TofuDB restart.

**Recovery advice names only callable tools.** Problem: on 2026-11-11 a
Coordinator's `get_conversation` result came back partial with "continue with
read_tool_artifact" while `read_tool_artifact` was not in that round's
executable catalog; the follow-up was rejected as an unknown tool and the data
never reached the model. The marker was chosen from the artifact's existence
alone. Decision: the dispatch pipeline tells both budgets whether the caller
can call the reader this round (`tool_dispatch._labels.artifact_reader_callable`:
executable for the task, and on the round's recorded wire surface directly or
through `execute_tools`/`execute_program`; a task without a recorded surface is
judged by its catalog). Without it, retention is unchanged, but the view never
names a reader: a result whose tool repeats no effect (contract
`effectRecovery` read-only or idempotent) gets a source recovery naming that
tool and its arguments; any other keeps its bounded excerpt with "the full
result is retained, but this conversation cannot read it". L1 compaction of a
cold result drops its reader note on the same test. Alternatives rejected:
adding the readers to every role regardless of assembly (does not cover the
catalog drop itself); falling back to source recovery for effectful tools
(asking again can repeat an effect); dropping retention without a reader (a
later round that has the reader could no longer read it). Spec:
the owning crate's test suite.

**Canonical verdict handoff.** Problem: an already-budgeted envelope could
return its earlier success view after host settlement had rejected, cancelled
or failed the occurrence. Its old artifact could still describe success, and
round reduction could miss a failure carried by an unwrapped canonical result.
Decision: reconcile final canonical facts before single-result and round fast
paths, then fit the corrected view. Preserve producer error classification and
explicit recovery; withdraw program-input advertisements from failed results.
A changed verdict or source coverage republishes an existing canonical reference
once. Publication failure clears the stale advertisement and reports unavailable
retention while the original capture and historical artifact remain intact.
An unchanged envelope keeps its bytes and identity without storage acquisition.
Alternatives rejected: patching only the model message leaves replay evidence
inconsistent; mutating the original manifest rewrites history; synthesizing an
error code or source retry invents recovery policy. Verify
the owning crate's test suite and
the owning crate's test suite, including failed
publication, actual dispatch/cache recovery and both storage authorities.

**Problem.** A second reduction under aggregate pressure can erase a typed
failure or its compact cause identifiers after single-result budgeting retained
them. Generic overflow advice can also recommend repeating a completed operation,
and replacing small facts with longer recovery hints increases the real budget.

**Decision.** The common result fitter counts typed error metadata and prioritizes
its compact items ahead of optional diagnostic prose. Aggregate reduction keeps
the original error code, retryability, advice, canonical result and explicit
producer recovery. It never synthesizes a source retry for a failed execution;
unclassified host failures retain their error status without an invented code.
Missing retained bytes call for inspecting the prior outcome; declared source
recovery for successful observations keeps its existing narrowing rules.
Only a strictly smaller final model projection is adopted, with program metadata
and execution/retention fields included during fitting. Irreducible facts remain subject to
complete-prompt admission. Mandatory retention still refuses lossy replacement.

**Alternatives rejected.** Raising the round limit hides the loss without
repairing it; dropping failure identities makes unchanged failures appear
recoverable; replaying the source can repeat effects and cannot recover historical
evidence. Application JSON never gains authority from resembling an error record.

Verify the owning crate's test suite, the single-result typed
error budgets, and the owning crate's test suite. The latter
drives the real outer tool pipeline and shared root loop under aggregate pressure,
including changed arguments, successful correction and unchanged-failure stopping.

**Evidence within the remaining allowance.** Problem: round reduction replaced
recoverable results with a fixed notice, dropped all successful structured items
and removed every file preview even when useful evidence would fit. Unavailable
results also hit an unrelated 512-token intermediate summary cap.
Decision: refit the acquired summary and items through the existing final-view
materializers. File batches share available preview space while retaining their
identities and outcomes. Required facts and original recovery policy still take
priority. Remove old owned truncation suffixes before fitting the new view;
raw text artifacts resume after the displayed UTF-8 prefix, while canonical
manifests and synthesized summaries restart at their safe cursor origin.
No source read or execution retry occurs during fitting, and retention remains
outside the candidate search. Required metadata still takes precedence over
optional preview text within each result's current policy ceiling.

Alternatives rejected: notice-only replacement strands available context and
requires another evidence retrieval; raising limits hides the loss; a second
fitter or automatic reread duplicates policy and can repeat effects. More
useful inline evidence consumes previously unused context, so whole-task token
savings require a separate task-level comparison.

Controlled five-input measurement with the production `gpt-4o` counter, checked
against `o200k_base`, at 1,800 tokens per round: code, Unicode source, structured
items, three-file previews and typed diagnostics retain respectively 6,220,
2,630, 10,140, 5,703 and 10,187 evidence characters (previously zero). Final
views use 1,740–1,800 tokens, versus 45–148 for the prior notices; warm median
fitting is 3.4–12.7 ms and transient Python peak stays below 0.8 MB in these
inputs. Publication counts are unchanged. These local measurements exclude
storage latency, provider invoices and whole-task quality.
Verify `test_aggregate_evidence_preview` and `test_partial_text_backends`
alongside the round recovery tests: both SQLite and TofuDB preserve original
sources, program references and owner checks after restart, and raw UTF-8
preview plus cursor continuation reconstructs the exact original text.

Problem: after compacting long file paths to fit identity/status rows, preview
search restored the larger layout and discarded every body despite available
space. Decision: preview fitting uses the admitted identity layout, including
its path/detail limits. Alternatives rejected: dropping file identities hides
observations; expanding the budget bypasses admission. Verify
`test_file_read_preview_layout` through single-result and aggregate fitting.

Problem: mixed summary/item results stopped after the initial half-budget
summary allowance, even when their small structured facts left usable space.
Decision: the initial split admits items; the common pure fitter then expands
the original summary within the final model-view budget while preserving those
items. Typed cause identifiers retain priority over diagnostic prose, and
canonical sources, explicit recovery and one-shot retention keep their owners.
Alternatives rejected: raising the cap hides unused context; reallocating items
inside the search changes already-admitted evidence; a caller-side text filler
would bypass shared framing and final metadata accounting. Verify
`test_mixed_result_budget_utilization` across source/artifact policies,
success/error results and single/aggregate stages.

In a controlled 24k round containing one typed failure and two source reads,
this expansion changes final token shares from `[4059, 11949, 7992]` to
`[8016, 7992, 7992]`. The diagnostic keeps 46,111 acquired characters instead of
23,092, with the exact cause item and recovery advice intact. Warm local fitting
increases from 72.5 to 97.3 ms and transient Python peak from 1.72 to 2.07 MB;
there are no additional source queries or artifact publications. The cost buys
additional diagnostic evidence within the same round limit, not lower provider
invoices or proven live-model task quality.

**Policy ceilings across stages.** Problem: a source read could use its 24k
allowance in the first projection, then fall to the ordinary 8k ceiling when a
small sibling pushed the round just over 24k. Decision: first projection,
reprojection and aggregate fitting share `_result_policy_token_limit`; the
aggregate allowance is the smaller of the current policy ceiling and assigned
round share. Ordinary results retain their 8k ceiling and the whole round stays
bounded. Current declared policy overrides an earlier source-recovery view;
application JSON cannot grant a higher ceiling. A larger failed-source diagnostic
does not authorize source replay. Program references and required metadata are
included in the final-view count. Alternatives rejected: raising the whole-round
limit admits more context; copying another source-policy conditional would allow
these stages to diverge again.

Controlled 24k-round measurements with one large source and a small sibling,
using the production counter checked against `o200k_base`: code, twelve-file
previews and typed diagnostics retain 84,694 / 87,420 / 137,792 source characters,
versus 28,408 / 27,732 / 46,100. Local fitting medians increase from 10.6–37.9 ms
to 19.3–82.1 ms as larger views are counted; traced transient Python peaks increase
from 0.31–1.77 MB to 0.58–3.38 MB. No extra source query or artifact publication
occurs. An ordinary-result control is byte-identical. These are bounded local
projection costs, not full-task latency or invoice savings. Verify
`test_source_round_budget` and `test_source_round_budget_backends` for
policy overrides, file identities, failure/cancellation, actual parallel dispatch
and original program-input recovery after SQLite/TofuDB restart.

**Evidence across concurrent results.** Problem: largest-first reduction spent
nearly the entire allowance on the last large source, leaving earlier results
with metadata alone. Decision: count original model projections once and keep
fitting rounds unchanged. Under pressure, prepare only results that need to
shrink, at most once per occurrence. Reserve their required outcome/recovery
views before dividing optional space by actual demand and the shared policy
ceilings. Small results release their unused share. Unknown producer recovery
and failed mandatory retention keep the exact original view and reserve its
cost before the remaining allocation.

Pure fitting reuses acquired summaries, items and canonical identities. A
bounded second pass offers discrete item/token gaps to results with the least
optional evidence; it cannot read a source or retry publication. Stable call
identity breaks ties independently of completion order. Shared materializer
layouts and atomic items may use less than their assigned share, so equal
grants do not promise equal final body lengths. Required facts may exceed an
impossible round limit and remain subject to complete-prompt admission; the
allocator never claims such a round fits. No new execution loop, replay right,
worker, cache or persistent state is introduced.

Alternatives rejected: increasing the round limit hides evidence starvation;
equal division before reserving facts can erase recovery or force lossy
replacement after retention failure; repeated artifact writes or source reads
turn a pure allocation adjustment into new effects. Fixed character slices
cannot enforce final model-token budgets or structured-item semantics.

Controlled 24k-round measurements with the production `gpt-4o` counter checked
against `o200k_base`: four equal source views change from body lengths
`[0, 0, 0, 85294]` to `[21273, 21273, 21273, 21273]`, each using 6,000 tokens.
Four already-retained results likewise each keep 21,101 characters; all four
file batches retain previews. The mixed small/source/ordinary case is unchanged,
including its 8k ordinary ceiling. Five fitting-round samples use 23,996–24,000
tokens, with warm medians of 46.1–97.3 ms versus 11.3–85.6 ms before; their traced
Python peaks are 0.44–2.07 MB versus 0.18–1.76 MB. A mandatory-retention case keeps
the immutable original and fills both remaining 8k views instead of losing one
body. Publication attempts are unchanged in these samples, but arbitrary raw
batches may need to retain more distinct results once more are reduced. Each
occurrence still prepares once; there are no source queries. This is local
projection evidence, excluding storage latency and provider cost.

Verify `test_round_evidence_allocation` for mixed policies, metadata floors,
atomic items, completion order and failed publication. The backend suite runs
the real shared root loop, tool parsing and parallel pipeline with a scripted
provider: its next round receives all four observations without corrective
reads. Both SQLite and TofuDB preserve exact original sources and program-input
references after restart. This tests continuation boundaries, not live-model
task quality or invoice savings.

**Native artifact failure projection.** Problem: nested native query errors lost
their explicit retry policy when the shared delivery path wrapped them as generic
structured results. Decision: the artifact producer uses the existing typed error
envelope for single failures and the shared all-nonretryable batch classifier,
while the same canonical capture retains exact native query JSON and media for
program decoding and storage. Mixed-success or retryable batches retain their
per-item outcomes without claiming all-terminal failure. The delivery owner
projects owned envelopes in both legacy and v2 wrapping modes; source documents
that merely resemble envelopes remain ordinary data. Hiding internal transport
fields is not source compaction. Native artifact budget fitting counts
the final error projection, including cause identifiers. The declared batch
argument fields in `tool_result_surfaces_v1.json` bind those causes to complete
requests; changed causes or arguments rearm recovery. A whole-batch metadata
refusal has no success-item list and remains a classified error during media
projection. Alternatives rejected: interpreting arbitrary nested JSON as authority
misclassifies successful documents; replacing decoded query JSON with a display
wrapper breaks program callers. Verify artifact-failure-policy/recovery, decoded
results, model budgets, and gateway failure recovery.

## Context Cleanliness, Layer-1 Immutability, & 1M Flat-Model Unblocking (2026-12-16)

**Problem.** Empirical Turn-1 cold-overhead auditing measured default coding
Turn-1 wire overhead at **~48.8–56.3 KB (~12,200–14,300 tokens)** — ~10× higher
than minimalist coding agents (`pi` ~1.2–1.5K tokens) — driven by five root
causes:
1. Unconditional injection of 60 deliverable tools (`cinema_*`, `slides_*`,
   `paper_*`) forced `search_gateway_active = true` and pushed `search_tools`,
   `execute` (with an eager 1,450 B JS PTC manual), plus 31 tools (21.4 KB,
   including 3× pasted `web_search.depth` prose and duplicated `resource_brief`).
2. Layer-1 `Role::System` embedded per-turn volatile `coordination_request_lines`
   (`Turn {tid}`, `steer_id={sid}`), live paired-node online status, and mutable
   `.tofu/memory/INDEX.md`, destroying cross-turn KV-cache prefix reuse (0% hit
   rate on Router L0 / Coordinators).
3. Layer-4 `<system_turn_context>` (`Role::User { is_meta: true }`, 3–6 KB per
   turn, stamping a 436 B passive notice up to 5× = ~2 KB) leaked permanently
   into `turn.ledger.append_group` because `SpanRecord` lacked `is_meta` and
   auto-tombstoning.
4. `run_command` head-truncated at 512 KiB (discarding tail compiler/test
   errors), echoed `$ {command}\n`, appended noisy `[exit code: 0]` / raw JSON
   `[outcome: {...}]`, and L1 tool-output offloading directed models to
   `read_artifact` (absent from wire tools).
5. `packages/tofu-core-rs/src/engine/compaction.rs` and `ledger_runtime.rs`
   hard-clamped *every* `>272K` context window to 272K (effective ~200K safety
   line), mis-locking flat-priced 1M models (`deepseek-v4.1-flash`, etc.).

**Decision.**
- **Explicit `ToolProfile` policy port** (`packages/tofu-core-rs/src/engine/tools/surface.rs`):
  - `ToolProfile::MinimalCoding` (`tofu run` / headless coding default): strictly
    4 core primitives (`read_file`, `write_file`, `edit_file`, `run_command`
    without the 383 B `workspace_candidates` multi-node schema) = **1,689 B
    (~422 tok)** + `659 B (~164 tok)` minimal coding prompt = **2,348 B (~587
    tok)** total Turn-1 cold overhead.
  - `ToolProfile::CodingWithSearch`: 6 tools (`+ glob`, `grep_search`) =
    **2,566 B (~641 tok)** tools / **3,225 B (~806 tok)** total.
  - `ToolProfile::Full`: stops unconditionally injecting 60 deliverable tools
    on ordinary coding turns, defers secondary tools (`spawn_agents`,
    `manage_agents`, `poll`, `conversations_*`, `web_search`, `web_fetch`,
    `resource_brief`), activates `search_tools` + `execute` only when deferred/MCP
    tools exist, discloses the JS PTC manual on demand via `search_tools`, uses
    `BTreeMap` for deterministic wire ordering, deduplicates `web_search.depth`
    and `resource_brief`, and reduces attended workspace Turn-1 tools from 31
    (~21.4 KB) to 17 (**6,704 B / ~1,676 tok**).
- **Strictly immutable Layer-1 `Role::System` & ordered-prefix `<system_turn_context>`**:
  - Volatile `coordination_request_lines` move to Layer-4 `tail_notes`
    (`compose_coordination_turn_note`); the note resolves the owner request
    source in provenance order — a pending or delivered human steer on the
    reply, an executed human Turn itself, otherwise the reply Turn's
    `parentTurnId` (a human input Turn) — omits itself on wakes/nonhuman
    notices, never names the assistant reply Turn as `source_turn_id`, and
    never offers a forwarded input as a router
    `route_to_project(source_turn_id=...)` target.
  - Layer-1 static context is frozen once per `(owner, conversation_id,
    profile)` in `session_layer1_prefix_v1` (removing live node online-state
    flapping) and reused verbatim across compaction (only history spans are
    rewritten; the stable system/tools header is preserved) and consolidated
    into ONE canonical `Role::System` message (`consolidate_system_messages`)
    across both ledger and non-ledger paths. The canonical snapshot key is
    compaction-invariant; legacy `:ep{compaction_epoch}:` keys are read-only
    fallbacks. No durable writer advances `_compactionEpoch` today (turn paths
    only read it, always `0`), so durable snapshots are already epoch-stable;
    the standalone `AgentRunner` ledger-generation path is the live compaction
    trigger, and `compact_history` preserves the frozen Layer-1 snapshot while
    explicit `/clear` `/rewind` `/tree` `/fork` resets refresh it.
  - `<system_turn_context>` is an ordered `Role::User { is_meta: true }` prefix
    message: inserted once before the turn's opening user message and retained
    verbatim in durable history and `turn.ledger.append_group`, so every later
    turn extends the exact previously sent provider prefix (cross-turn KV-cache
    continuity). `tofu-compaction` keeps `SpanRecord.is_meta` out of term
    indexing, passive recall, and fallback episode narrative while retaining the
    meta span in the L0 prefix until ordinary compaction seals/archives the turn
    group (new spans use `LineageKey::None`; legacy persisted
    `LineageKey::TurnContext` spans and their pinned tombstones keep the
    pre-upgrade 0-byte compiled omission; no per-turn auto-tombstoning of new
    spans, which would rewrite a sent prefix).
  - The 5× repeated 436 B passive disclaimer collapses to ONE outer 1-line
    `PASSIVE_BACKGROUND_NOTICE` (162 B).
- **Clean tool outputs, scratch `read_file` offload, parallel read-only MCP, & Gemini cache memoization**:
  - `run_command` uses a tail-preserving `VecDeque<u8>` ring buffer (`MAX_CAPTURE_BYTES`)
    with lazy spill-to-scratch file readable via `read_file`, drops `$ cmd` echo
    and exit-0 footers, and emits semantic exit/timeout/guard lines instead of
    raw JSON.
  - L1 tool-output offloading (`ScratchArtifactOffloader` /
    `StorageArtifactOffloader::with_scratch_dir`) spills to the session scratch
    dir (authorized in `ProductionToolPort::read_root_for_path`) and directs the
    model to hot `read_file`.
  - `read_file` uses consistent 1-based line numbers + `[Showing lines X-Y of Z]`
    footer, omits internal `call_id` from unchanged dedup receipts, and shares
    session-scoped `read_before_edit` state across Turn 2+.
  - `McpLiveCatalogToolPort::effect_class` honors MCP `annotations.readOnlyHint == true`
    (fail-closed `Mutating` when absent/false) so consecutive read-only MCP calls
    coalesce into parallel execution waves; Gemini `cachedContents` POST failures
    are single-flight and memoized by `(endpoint, model, prefix_key)`.
- **Exact pricing-cliff resolution in Rust**:
  - `tofu_core_utils::pricing::first_pricing_increase_boundary(model_id, provider_id)`
    drives `AdmissionBudget::resolve_for_model` and
    `LedgerStorageConfig::select_for_model` directly from the authoritative
    pricing table — unblocking flat-priced 1M models (`deepseek-v4.1-flash`,
    etc.) to their full ~1M budget while keeping real pricing cliffs
    (`gpt-6.1-terra` 272K, `muse-ember-1.0` 200K) guarded with zero magic
    hyperparameters.

**Alternatives rejected.** Keeping an unconditional 272K clamp penalizes flat
1M models without economic justification; relying on `read_artifact` when it is
absent from minimal/coding wire toolsets creates a dead pointer. Retaining
`<system_turn_context>` in the ordered prefix is bounded by ordinary context
compaction (which seals/archives old turn groups as an explicit prefix epoch)
rather than by per-turn stripping, which rewrites an already sent provider
prefix on every turn.
Verified by `packages/tofu-core-rs/tests/context_cleanliness_headless.rs`,
`packages/tofu-compaction/tests/context_ledger_behavior.rs`, and
`packages/tofu-server/src/native_execution/headless_test.rs`.

## Cross-Turn Layer-4 `<system_turn_context>` Prefix Stability (2026-12-20)

**Problem.** Empirical 7-day usage (2026-12-15..2026-12-21: 33,801 apiRounds,
4,126,532,114 cache-read tokens vs 203,592,395 uncached, 95.30% hit, $64.31)
showed missing per-round cache attribution and a structural cross-turn prefix
break: `agent_runner::insert_layer4_turn_context` places `<system_turn_context>`
before the turn's last non-meta user message, `session` extracted it into a
request-time-only block, and durable history/ledger dropped it before the next
turn. The next turn's prompt therefore put the previous turn's user message at
the position where the previous turn's Layer-4 block had been sent, invalidating
the cached prefix from that point onward (the whole previous turn's rounds).

**Decision.** Treat `<system_turn_context>` as append-only ordered history: keep
the message (`Role::User { is_meta: true }`) in `Session` history and the
Context Ledger at the exact position it was sent, and append each new turn's
fresh block before that turn's opening user message. `AgentRunner` no longer
strips the meta message from `outcome.messages`, and headless `tofu chat`
persists the inserted meta block once in its JSONL session without duplicating
the already-recorded user message. `tofu-compaction` keeps meta spans out of
term indexing / passive recall / fallback episode narrative but no longer
auto-tombstones or omits superseded turn contexts (new spans use
`LineageKey::None`, while legacy persisted `LineageKey::TurnContext` spans and
their pinned tombstones keep the pre-upgrade 0-byte compiled omission); ordinary
compaction seals and archives them together with the rest of an old turn group.
`tofu run --session` and `tofu chat` persist each turn with the
`<system_turn_context>` meta block before its user message and the remaining
turn messages after it, so resumed JSONL sessions replay the same ordered
prefix. Verified coverage: `tofu run --session` with a turn containing an
assistant tool-call + tool-result tail and a resumed Turn 2
(`headless_run_session_persists_layer4_meta_before_user_without_duplicating_user_and_resumes_prefix`),
and plain-text `tofu chat` turns before/after `--resume`
(`tofu_chat_persists_layer4_meta_before_user_in_wire_order_and_resume_keeps_prefix`);
multi-message steer/recovery tails share the same post-user tail ordering
helper but have no dedicated headless integration test. Legacy upgraded
`LineageKey::TurnContext` tombstones are additionally asserted to compile out
entirely with no `[SupersededReceipt seq=1` placeholder and an exact
`[system,u1,a1,meta2,u2]` wire sequence.
Verified by
`session::streaming_delta_tests::system_turn_context_is_retained_as_ordered_meta_prefix_across_turns`,
`agent_runner::tests::agent_runner_multi_turn_wire_prefix_stays_byte_identical_with_fresh_layer4_context`,
`turn_context_meta_spans_stay_in_the_l0_prefix_for_kv_cache_continuity`,
`legacy_turn_context_tombstones_stay_omitted_after_upgrade_and_new_contexts_stay_verbatim`,
`headless_run_session_persists_layer4_meta_before_user_without_duplicating_user_and_resumes_prefix`,
and `tofu_chat_persists_layer4_meta_before_user_in_wire_order_and_resume_keeps_prefix`.

**Alternatives rejected.** Stripping Layer-4 before durable history keeps token
counts slightly lower but breaks the sent prefix every turn (all previous-turn
tokens re-sent uncached); auto-tombstoning superseded contexts compiles them to
0 bytes and causes the same break; embedding Layer-4 into the user message
mutates user-turn content and loses the `is_meta` non-indexing boundary. All
previously sent messages must stay byte-identical; compaction is the only
sanctioned prefix rewrite.
