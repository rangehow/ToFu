# Turn rendering performance

## Projection patch array copies

Problem: each operation in one projection patch copied every array on its
path again. Updating several fields in one tool round repeatedly copied the
entire tool history; a batch completing many rounds amplified that cost before
the reducer could publish its one immutable result.

Decision: `core/projection-patch.ts` owns array copies only for the duration of
one patch. A newly copied array can be edited again by subsequent operations;
source arrays and arrays borrowed from patch values are never owned. The latest
copy has a direct identity check, with an exact weak set for earlier copies.
Single-operation patches need no ownership registry. Objects retain their
existing immutable updates. Ordered remove/append/truncate behavior, shared
source aliases, full-root replacement and failure-to-resync semantics remain
unchanged; no intermediate draft escapes. The registry is discarded at return,
so it introduces no cross-event cache, retention policy or tuning parameter.

The executable work guard applies 16 sibling-field operations to a 128-round
history: array copies fall from 16 to 1. Frozen inputs and payloads verify
rollback after a later invalid operation and independent edits through aliased
source arrays. the owning crate's test suite
also generates patches with the real Python producer and requires the compiled
browser consumer to equal the Python result without modifying either input.

A frozen local comparison on 2026-11-07 used baseline `64676724b`, actual Vite
bundles of `core/turn-state.ts`, and producer-generated patches. Eight alternating
before/after pairs called the full `reduceTurnState` with identical snapshots
and verified output digests and unchanged inputs. Batch medians were:

| Input and fixed invocation count | Before | After |
|---|---:|---:|
| 4,096 rounds, one round / three operations, 5,000 reductions | 149.83 ms | 77.95 ms |
| 4,096 rounds, 32 rounds / 96 operations, 1,000 reductions | 378.81 ms | 35.94 ms |

The respective before/after ranges were 136.97–153.64 / 74.98–83.22 ms and
348.69–455.10 / 32.43–43.02 ms. Single-text and eight-round reducer cohorts had
overlapping ranges, so they establish no small-input speed claim. These clocks
cover synchronous reducer work, not transport, rendering, paint or whole-page
latency. Real Chromium stream-to-DOM, reader/focus preservation and terminal
behavior remain covered by `test_visual_turn_pipeline_performance`.
The same frozen bundles and producer fixtures in Chromium 148.0.7778.96 gave
181.55 / 26.55 ms for 1,000 wide-batch reductions, with ranges 172.50–237.80 /
24.90–52.60 ms across eight alternating pairs. Smaller browser cohorts had
overlapping ranges. The browser journey passed at 64, 512 and 4,096 loaded
Turns. Its Playwright installation expected an absent Chromium build; the
existing `TOFU_E2E_EXECUTABLE_PATH` port selected the installed build explicitly.

Alternatives rejected: a WeakSet draft for every object and array reduced
long-history copies but approximately doubled the tiny direct-helper timings;
array-only identity tracking avoids that broad ownership cost. Tracking all
arrays immediately also allocated a WeakSet for the common one-history batch;
the exact latest-copy path removes that allocation. The retained variant's
eight-round direct-helper diagnostic still added about 0.05 microseconds per
call; the full reducer cohorts above include that work. Copying the whole
projection upfront loses structural sharing; mutating caller-owned arrays
breaks replay and atomic failure. Verify the co-local `projection-patch.test.ts`
and the TurnState/replay suites before changing this ownership boundary.

## Activity occurrence lookup

Problem: chronological activity windows resolved every timeline entry twice
by scanning all content blocks. Long tool histories repeated producer and
occurrence checks during each cold selection, blocking browser input.

Decision: `presentation/activity-anchor.ts` builds invocation-local indexes
by source block ID, tool ordinal and legacy tool-call ID, narrows candidates
by the strongest available selector, and retains the same producer, combined
selector and ambiguity checks. The forward and backward window passes reuse
each resolved occurrence. Indexes are discarded before diagnostic insertion;
they cannot retain stale offsets or cross a projection revision.

On one frozen 2,168-tool-round, 103-activity Turn, five ABBA comparisons of
the complete cold block selector produced identical serialized output and
median 148.16 ms before / 88.46 ms after (ranges 142.97–179.45 / 83.60–97.82 ms).
The same frozen-input ABBA run in Chromium measured 131.30 / 70.60 ms
(ranges 119.00–144.50 / 65.80–89.60 ms), a 46% reduction.
The executable work guard uses 512 blocks and 512 entries: the former path
read block sources 1,048,576 times; the indexed path needs 1,536. Existing
ambiguity, trimmed history, producer scope and compaction-placement cases
remain in `activity-anchor.test.ts`.

Alternatives rejected: caching windows across mutable block arrays risks
stale occurrence offsets; limiting retained activities or tool rounds loses
history; yielding between repeated scans retains the redundant work.

## Incremental Turn projection

Problem: stream events previously copied entity indexes, reselected the whole
conversation and rebuilt a shell fingerprint covering every loaded Turn. Even
a small DOM update repeated work proportional to historical conversation size.
Decision: the reducer owns immutable changes; the view-model selector and shell
reconciler consume the same reducer receipts. Existing scheduling, TurnRuntime,
ConversationSurface, renderer, transport and settlement owners remain in charge.

`core/turn-projection.ts#createTurnProjectionReconciler` retains one immutable
state reference and a Set of lane-member IDs per bound conversation. For a
contiguous reducer receipt with unchanged lane order, it compares only changed
members plus the shell-visible phase. It does not hash a partial transcript.
Missing/reset receipts, lane changes, an invalidated owner key or a missed
transition use the complete existing fingerprint. Revision/count adoption,
transport notices, stale DOM repair and every existing side-effect callback
retain their previous semantics. The legacy stateless adapter remains exact.

The conversation's `_turnProjectionFingerprint` is an opaque invalidation key
on the incremental runtime path; it is neither a content digest nor acceptance
evidence. The memo is published before callbacks so reentrant projection sees
the current owner. `disposeConversation` forgets the bound conversation; the
WeakMap does not retain otherwise unreachable owners. Membership scales with
loaded history, not streamed-event count. An active conversation also need not
scan history to determine whether its transport should remain connected.

Alternatives rejected: rebuilding complete strings repeats linear work;
commutative/probabilistic hashes can hide changes; an additional event log or
mutable transcript duplicates authority; suppressing catalog/terminal callbacks
or delaying correctness checks to improve a timing changes behavior.

The composer callback (`updateSendButton`) runs only for the active
conversation, the only one it projects; every other conversation's stream used
to repaint it several times a second. It runs only when that conversation's
lifecycle changes (a Turn's status, attempt or pending command, the queue, the
transport): content deltas, the bulk of a stream, cannot change Send/Stop.
Repaints write a DOM attribute only when
its value changes (`setStableData` in `renderers/stable-dom.ts`): the composer
controls, the Agent-mode lock, and what the Turn renderer, `RoundOutline` and
tool summaries re-patch on every commit of a live Turn (block, Turn and
tool-panel datasets, part visibility). An equal rewrite still queues a mutation
and restyles the node (2026-10-28 owner report of continuous change in an idle
conversation). Rejected: skipping the re-patch of an unchanged block, because
its outline state (process edge, action state) follows its siblings. Specs:
`composer-send-controls.test.ts`, `turn-projection.test.ts`,
the owning crate's test suite and
`test_unchanged_rerender_rewrites_no_block_attribute` in
the owning crate's test suite.

The retired browser fixture (`turn_pipeline_browser.ts`, archived in Git history) sent valid wire
events through the actual sync coordinator, TurnRuntime, scheduled controller,
selector, rich Markdown renderers and Surface. The real Chromium MutationObserver
records when the expected content reaches DOM. The shipped stylesheet and the
fixture's extracted production renderer CSS both load. It separately records
dispatch work, scheduled render work, hydration-to-first-DOM, a 20-event burst,
terminal state, retained reader node/focus/selection and full DOM/text digests.
Network input alone is synthetic; production owner sources are not rewritten.
The UI shell's catalog/navigation callbacks, backend, network, startup and
physical pixels are outside this fixture. DOM timing is not paint timing.

Run `the test suite -q tests/` with a
working Playwright Chromium. `TOFU_TURN_PIPELINE_OUTPUT=/absolute/directory`
retains raw timings and bundle/style hashes. For paired runs,
`TOFU_TURN_PIPELINE_BUNDLE=/absolute/fixture.js` loads a compatible fixture built
with `scripts/vite_test_bundle.mjs` against a separately prepared source graph;
load its extracted CSS too. Keep the fixture identical, preserve unrelated
changes, alternate baseline/optimized order, and compare DOM/text digests before
interpreting clocks. Timing thresholds are intentionally absent from CI.

Functional guards are `core/turn-projection.test.ts`, the runtime perception and
revision-adoption tests, and the streaming reader/browser suites. A local Node
retained-heap diagnostic with 20 independent 4096-Turn conversations measured
about 203 KB per conversation for full fingerprint strings versus 83 KB for the
memo after an event; forgetting owners released about 82 KB each. This excludes
shared TurnState and DOM memory and is not a browser whole-application budget.

A paired Chromium 151.0.7922.34 fixture (64/512/4096 loaded Turns; 60 measured events after
four warm-ups; baseline → optimized → optimized → baseline) isolates the reducer,
selector, entity-index and shell improvements while preserving concurrent source
changes. Every paired DOM/text digest and renderer/style hash matched. For 4096
Turns, the two baseline/optimized runs measured:

| Client metric | Baseline | Optimized |
|---|---:|---:|
| Event callback to observed DOM p95 | 21.6–22.2 ms | 17.9–18.1 ms |
| Synchronous event dispatch p95 | 4.2–4.4 ms | 0.6–0.7 ms |
| Scheduled selection and DOM work p95 | 4.9–5.6 ms | 1.2–1.5 ms |
| 20-event burst to observed DOM, one commit | 71.8–72.5 ms | 17.7 ms |
| Burst synchronous dispatch work | 68.0–68.6 ms | 5.2–5.3 ms |
| Hydration callback to first mounted DOM | 427.6–432.0 ms | 137.5–141.3 ms |

At 64 and 512 Turns, DOM latency remained around one browser frame (17.7–18.1 ms);
these small-case DOM clocks do not support a large perceived-speed claim. The
separate runtime-shell change reduced the already optimized 4096-Turn burst's
observed dispatch work from about 37 ms to 5 ms. These local diagnostics establish
scope and tradeoffs, not a device-independent latency promise or startup claim.

## Streaming sidebar demand and shell writes

Problem: while any bound conversation streamed, the page did shell work per
event, not per frame, and rewrote DOM it had not changed. A read-only headless
probe of the live Coordinator view (2026-11-09; MutationObserver records keyed
by the nearest identified owner, CDP CPU profile) found `reconcileProjection`
calling `renderConversationList` synchronously for every streamed event of any
conversation, mostly background Workers: 92% of streamed-event dispatch time
and 81% of all sampled page script. Each
call reconciled the Coordinator groups twice and painted them four times,
rewriting their count, running label, `hidden`, `aria-*` and
`data-coordinator-id`, plus the router headers, `#globalRouterEntry` and
`html[data-rail]` (with a `localStorage` write). 99% of attribute records were
equal-value rewrites. Each Surface commit also rewrote 56 chrome attributes
(root dataset, window/block boundaries, transport notice); equal `hidden`
rewrites there and in the agent dock woke the info rail's MutationObserver,
which then forced a layout pass. An equal rewrite still queues a mutation
record for every observer on the page, including browser extensions.

Decision: streamed projections only request the list. `createCoalescedRender`
(`conversation/ui/animation-frame-scheduler.ts`) renders any number of requests
once on the next display frame through the existing frame scheduler, and a
direct `renderConversationList()` settles a pending request; user-driven calls
stay synchronous. Everything a render repaints writes only changed values,
through `setStableAttribute`, `setStableText` and `setStableHidden` beside
`setStableData` (`renderers/stable-dom.ts`): Coordinator groups, Global Router
and Watchdog headers, presence, the rail hint, turn navigation, the context
meter, the agent dock, Surface commit chrome and window boundaries; the info
rail clears an absent class with `toggle(name, false)`, since `remove()`
rewrites the class attribute. A list render reconciles each group once:
`revalidate` only retries a failed inventory read, and the list skips
presence's group refresh (`presenceRefresh({ withoutGroups })`) because it
reconciles the groups against its current view itself.

Alternatives rejected: a timer-interval sidebar throttle is a tuned knob;
skipping renders by Turn projection fingerprint misses status read from
catalog fields and review receipts; memoizing `_convStatusFlags` per
conversation would add a cache whose inputs span several owners.

One read-only comparison ran production and the candidate bundle concurrently
on the same live stream (headless Chromium 151, every write request aborted,
push socket proxied with a ping/subscribe allowlist; same content in both:
1,045 elements added, 735 removed):

| Coordinator view, 181 s, ~1,860 streamed events | Production | Candidate |
|---|---:|---:|
| DOM mutation records per second | 285.0 | 2.2 |
| Mutation records per streamed event | 27.5 | 0.2 |
| Equal-value attribute rewrites | 35,806 | 83 |
| Synchronous streamed-event dispatch | 8,040 ms | 514 ms |
| Main-thread task time per second | 98.4 ms | 61.5 ms |
| Layout (count per second, total) | 6.5/s, 302 ms | 0.27/s, 14 ms |
| Long tasks | 5 (356 ms) | 0 |
| Dispatch + frame + style/layout per streamed event | 5.65 ms | 2.98 ms |
| JS heap retained after forced GC, start to end | 81.3 to 84.4 MB | 80.6 to 84.7 MB |

The remaining sidebar cost is about 2.4 ms per frame render, dominated by
Coordinator-group status for 126 members and the folder rail. These are local
diagnostics on a fast host without extensions; they do not reproduce or explain
the owner's 2026-11-09 tab crash. Specs: `animation-frame-scheduler.test.ts`
(N requests render once; settle; synchronous host),
`coordinator-conversation-group.test.ts`, `global-router.test.ts`,
`router-watchdog.test.ts`, `agent-sidebar-dock.test.ts`,
`round-directory-navigation.test.ts` and `conversation-surface.test.ts`
(an unchanged re-render writes nothing; a streamed delta writes only inside
its own Turn).

An expanded Coordinator group later held 1,112 Worker rows (11,220 of the
page's 21,160 elements). Every sidebar render regenerated all their markup to
compare it — 25–28 ms per expanded render, about 17 renders/s while Workers
streamed — and each relative-time minute label aged by replacing the whole
body (`innerHTML` of 1,121 rows): 155–175 ms per replacement, 8 long tasks
totaling 2.0 s inside a 3 s window (live page, 2026-11-19). The owner reported
the area flashing and the sidebar lagging. Decision: the group renders the
conversation list's bounded row window (50 rows, extended 600 px before the
scroll sentinel) and reconciles rendered rows by conversation id, so a label
or status change writes only that row's leaves and no row loses hover, focus
or its running-dot animation. The body keeps every member reachable by
scrolling; only the mounted DOM is bounded. Rejected: a second per-row
signature registry would duplicate the row renderer's inputs and drift from
it. Specs: `coordinator-conversation-group.test.ts` (bounded page and paging;
an aged label keeps its row node).

Reader state is preserved per commit, not per moved node. Problem: the
remaining long frames of a live Worker view (300 to 430 ms) were forced style
recalculation inside `moveRetainedNodeBefore`, which snapshotted focus and
selection around every moved block. Chromium answers a `Selection` read after
a DOM write with a style update (`rangeCount` computes the visible selection,
even when nothing is selected), so a commit that reordered N blocks forced N
recalculations. Reversing a 31-block Turn on the live 6,050-element page took
425 ms with a read per move and 20 ms with one read before and after.
Decision: `preserveReaderState` (`rich-card-reconciliation.ts`) wraps each
Surface commit (`surface-engine.ts`) with one snapshot taken before its first
write and one restore after it; native moves inside it skip their own
snapshot. Restore returns focus only when a move dropped it to the body, so a
commit that moves focus on purpose is not undone. Moves outside a commit (the
agent dock) and `insertBefore` moves, which also need the descendant scroll
guard, keep per-move protection. Rejected: tracking the selection through
`selectionchange`, an asynchronous second copy of browser state. Same live
Worker stream, production against the candidate bundle (184 s, 1,502 events):
forced style/layout inside long frames 600 to 105 ms, long tasks 13 (1,740 ms)
to 6 (824 ms), worst frame callback 505 to 312 ms, mutation records 230 to 5
per second, dispatch + frame + style/layout per streamed event 10.5 to 6.7 ms.
Spec: `rich-card-reconciliation.test.ts` (12 moves read the selection at most
twice and keep it; dropped focus returns, moved focus stays).

## Per-event work independent of transcript length

Problem: after the frame-coalesced sidebar, Tofu script per streamed event
still grew with the transcript in the isolated stress
(the owning crate's test suite: 200 sidebar rows, a
180-Turn by 12-round Coordinator transcript, 100 deltas/s, measured by
`scripts/` at 6x CPU throttle). Each event of the
active conversation ran full-transcript work it could not change:
`updateSendButton` (a busy scan reflecting over the Turn Proxy, Agent-mode lock
queries), the review, Paper preview, background-evidence, compaction-archive
and swarm-candidate scans. Every bulk or keyed read of the Turn index also
re-hashed its keys through the sharded tree.

Decision: the index owner (`core/entity-record.ts`) keeps a finished record's
values; a value-only edit re-reads only the keys it wrote. The projection owner
re-projects the composer only on lifecycle changes (above). Per-event readers
take the reducer receipt (`update.changes.turnIds`) and reuse their previous
answer when the written Turns keep their inputs by identity; without a usable
receipt they scan everything, so outputs are unchanged. This covers Paper preview,
background evidence and compaction archive ids. Review reads the lane's latest
reviewed reply from its end, `convIsBusy` is cached per published Turn index,
and swarm `compose` reads newest Turns only until its 64 candidates.
Rejected: debouncing these callbacks (a tuned interval); a busy counter kept in
the reducer (a second derived authority where a per-index cache gives the same
answer); per-consumer caches instead of fixing the index's bulk reads (every
other reader would keep re-hashing).

Isolated pair, 2026-11-09 (same host and time, Chrome for Testing 155 at 6x,
60 min; base 6a8931e962, candidate 35073330f0, before the swarm `compose`
change):

| Soak window | Script ms/event, base | Candidate | Frames >= 1 s, base | Candidate |
|---|---:|---:|---:|---:|
| 1-16 min | 33.8 | 20.1 | 3 | 1 |
| 16-31 min | 63.0 | 32.5 | 128 | 1 |
| 31-46 min | 71.4 | 33.6 | 178 | 1 |
| 46-60 min | 73.5 | 34.7 | 177 | 0 |

Over the run, frames >= 1 s went 488 to 5 and the longest frame 2,878 to
1,949 ms. The Tofu share of busy CPU fell from 51% to 36%; post-GC heap and
renderer RSS were unchanged. Task ms per event moved only 134.7 to 128.0 because
both arms stay saturated at 6x (about 900 ms busy per second): engine
(`(program)`) profile time rose as script time fell. At 53 min, `onAttemptEvent`
took 2.2 s instead of 14.4 s of a 60 s profile. A 30 min live read-only A/B on
the owner's Coordinator at 6x (`readonly_proxy.mjs --frontend-dir` for both
arms, base 6a8931e962 against bc308833ef) showed parity (7.6 against 7.2 script
ms per event, identical post-GC heap): that view's windowed transcript did not
grow. Specs: `entity-record.test.ts`, `turn-projection.test.ts`,
`conversation-read-model.test.ts`, `background-command-completion.test.ts`,
`paper/preview-changes.test.ts`, `swarm-presentation-overlay.test.ts`.

## Reference-safe streaming Markdown

**Problem:** blank-line boundaries do not isolate Markdown link definitions.
Reusing an independently parsed prefix can leave early links or images unresolved
when their definitions arrive in a later frame, or lose definitions needed by a
later reference. Comparing against the same stateful streaming renderer can also
produce a false oracle.

**Decision:** `markdown/streaming-prefix.ts` stops the reusable prefix before the
first bracket outside fenced code. Plain leading prose still reuses its existing
HTML; reference-capable content and its definitions parse together through the
normal sanitizer and link-policy pipeline. Inline links, escaped brackets and
inline code may conservatively opt out too. This adds no cache, timer, transport
or storage state. Terminal rendering remains independent of streaming reuse.
**Alternatives rejected:** parsing definitions in a second registry duplicates
parser policy; preserving stale links until settlement violates exact rendering;
disabling all prefix reuse needlessly discards the plain-prose optimization.

Specs: `tests/markdown-streaming-prefix.test.cjs` uses an independent full-render
oracle without terminal calls clearing the candidate between frames, including
late/early definitions, repeated frames, Unicode references, images and changed
sources. The real-browser reader parity/interaction tests cover retained DOM,
selection and typing. No end-to-end latency improvement is claimed by this guard.

## Swarm receipt projection work

Problem: each mirrored agent receipt reparsed every tool output; cross-Turn
receipt propagation also cloned every full projection once per receipt. These
operations ran synchronously before the scheduled Surface commit, so DOM
coalescing alone could not prevent a frozen tab. A recovered production frame
lasted 11.8 seconds; isolated browser replay reproduced a 5.2-second event callback.

Decision: `presentation/agent-message-receipts.ts` collects evidence before
mutation, coalesces exact run/agent/message identities with the existing monotone
merge rules, and indexes senders/run owners once per batch. Output parsing is at
most once per round per batch. `application/swarm-presentation-overlay.ts` enriches
cross-Turn messages in one batch, copying each candidate Turn once per pass,
independent of receipt count. Inputs remain immutable; confirmation, earliest
accepted timestamps, explicit bodies, terminal evidence and run isolation remain
intact. Indexes are call-local and released after projection; no timer, retained
transcript cache, transport or durable state is introduced.

Alternatives rejected: throttling rendering leaves synchronous ingress blocked;
dropping history/receipts loses evidence; caching serialized transcripts retains
large duplicated bodies without removing the repeated work.

Presentation copies are copy-on-write. `rebase`, `compose` and
`selectCandidates` clone, in one batch per Turn, only rounds that rebase or
receipt projection may write (swarm launches and agents, senders, rounds whose
run id comes from tool output); segments, text, signatures and all other rounds
stay shared immutable TurnStore values. Push-frame `update` and `advance` keep a
full deep copy because retained reducers mutate arbitrary projection fields.
Before, every Surface commit's background-agent dock read `candidates` twice and
deep-cloned each assistant projection: 33-80 ms per commit for a 2 MB tool loop,
before first paint and again on every later render. Spec:
`swarm-receipt-pressure.test.ts` (identity sharing, clone count, unmutated input).

The retained dock composition selects these candidates and summarizes activity
once per update, then passes the same values to agent and run-message projection.
Adding run communication had introduced a second candidate read, repeating the
copy-on-write preparation described above. The retained composition specification
now observes exactly one read on a Surface commit (previously two), alongside
the existing switch, disclosure, error and disposal checks. Sharing one input
value costs no additional clone or cache; each typed projection keeps its own
display policy. A cross-update cache was rejected because its ownership and
invalidation would duplicate the canonical presentation owner.

Run communication uses the same one-pass rule. Problem:
`presentation/swarm-messages-projection.ts` rebuilt and merged its complete
receipt/participant output after every historical wave. Decision: one local Map
per run accumulates incoming identities with `mergeMessageReceipt`, then emits
the existing snapshot once. First-seen order, confirmed/unconfirmed precedence,
first accepted timestamps, last participant evidence and exact run isolation
remain unchanged. The Maps expire with the call; no invalidation or retained
cache is needed. Rejected: coalescing only the final array leaves quadratic work
in ingress; the general receipt collector also filters states and therefore
cannot replace this projection's existing admission policy.

The focused specification measures 128 independent receipts across one run:
identity-key construction falls from 8,256 to 128. Alternating production-minified
Vite owner graphs (Safari 15 target, Node 24.14.1;
baseline/optimized/optimized/baseline, nine samples after four warmups) measure
256 receipts at 75.2–78.9 ms versus 1.0 ms, with identical complete output
digests. One receipt stays within 0.03–0.05 ms noise; eight falls from
0.16 ms to 0.06–0.10 ms. Heap growth from a forced-GC start to return is
4.0–4.2 MiB versus 0.8 MiB at 256 receipts; this is a call-return diagnostic,
not a peak-memory measurement. Temporary accumulation remains linear in unique
incoming receipt/participant identities. These are local projection clocks,
not browser paint or network latency claims. Specs:
`swarm-messages-projection.test.ts`, `agent-message-receipts.test.ts` and
`ui/swarm-messages.test.ts`.

Dock assignment matching follows the same input boundary. Problem: every
canonical assignment scanned all activity, and every activity scanned all
assignments and peers again. Decision: `agent-sidebar-dock-projection.ts` resolves
evidence using call-local agent/run and agent/session indexes plus exact activity
scope groups. Indexes only select candidates: the existing producer, attempt,
Turn, worker-stamp and terminal predicates still decide compatibility. Missing
stamps never choose between competing executions; source-order binding and
authority-aware merging remain unchanged. Matching truly ambiguous shared
scopes still examines their complete evidence. Deferred renderer closures are
created outside the resolver, so they cannot retain its temporary index context.
Rejected: reusing an index across calls needs a second invalidation owner;
greedily accepting the first index match would change ambiguity and Stop rights.

At 64 independent assignments/activity rows, including repeated agent IDs across
distinct runs, run-identity reads fall from 20,608 to 128; at 256, from 328,192 to
512. Production-minified paired probes under the conditions above measure 256
rows at 55.1–55.9 ms versus 5.7–5.9 ms. A separate warmed small-input probe
(1,024 warmups, nine batches of 256 calls) places one row within overlapping
0.024–0.031 ms median ranges and improves eight rows from 0.167–0.175 ms to
0.145–0.152 ms. Complete output digests match; 800 deterministic mixed
run/session/producer/worker/terminal cases also match all output and action
availability without mutating inputs. The 256-row call-return heap delta drops
from about 6.5 MiB to 4.6 MiB. A WeakRef/forced-GC diagnostic retains all 128 lazy
row renderers while releasing all 264 Maps created during their projection.
These memory diagnostics do not measure browser-wide or peak allocation.
The isolated owning-module graphs add 300 gzip bytes together; the complete
frontend entry remains within its existing budget. Specs:
`agent-sidebar-dock-projection.test.ts`, `agent-sidebar-dock.test.ts`, the retained
`test_background_activity_chip`, and real Chromium
`test_visual_agent_sidebar_dock` preserve disclosures, focus, exact Stop
authority, switching and disposal in three themes, two languages and two widths.

## Sidebar conversation switch

the owning crate's test suite drives the shipped app
and Chromium against isolated storage. It seeds 2 MB, 0.7 MB and 24-Turn
synthetic histories, clicks each sidebar row cold, changes another conversation
and revalidates the catalog (as busy agents, tab return and reconnect do), then
clicks each row again. It records trusted pointerdown to the committed transcript
DOM and to the next task after that frame, `/sync` requests, long tasks and
long-animation frames, and post-paint Surface commits. With
`TOFU_SWITCH_PAINT_CAPTURED=<dir>` it serves locally captured `/sync`/history
documents (never committed) inside the isolated server's own cursor, revision,
scope and catalog counts. `TOFU_SWITCH_PAINT_OUTPUT`, `_ITERATIONS`, `_PROFILE`
and `_TRACE` retain samples, CPU profiles and traces. Its assertions are work
budgets only: a warm revisit issues no snapshot and residency never remounts
Turns it retired.

Root causes found with CPU profiles, traces and DOM mutation logs:

- Hydration overwrote the shell's catalog Turn count with the tail-window size,
  so every later catalog merge re-armed a full snapshot for each visited large
  conversation; the next click downloaded the window again and re-rendered it
  ([sync contract](contracts/CONVERSATION_SYNC_V3.md)).
- The swarm presentation copies above.
- A tail window that residency had shrunk was re-expanded to the Turn budget on
  every render and retired again by the next residency frame
  ([geometric residency](RENDER_CONTRACT.md#geometric-residency)).

One alternating base/optimized/optimized/base run of the complete change
(Chromium 151, captured 0.75-2.2 MB production snapshots, 6 samples per cell,
medians; the isolated server answered `/sync` in 60-150 ms) measured:

| Switch | Base | Optimized |
|---|---:|---:|
| Warm coordinator (1.2 MB) or 0.75 MB reply, snapshots per click | 1 | 0 |
| Warm coordinator, click to paint | 141 ms | 82 ms |
| Warm coordinator, long tasks within 1.5 s after paint | 218 ms | 0 ms |
| Warm coordinator, Surface commits after paint | 9 | 3 |
| Warm 2.2 MB tool loop, click to paint | 125 ms | 77 ms |
| Cold 2.2 MB tool loop, long tasks within 1.5 s after paint | 60 ms | 0 ms |
| Cold coordinator, click to paint | 304 ms | 300 ms |

The synthetic histories agree (24-Turn warm revisit 81 to 47 ms and one
snapshot to none); cold first paint is otherwise unchanged within run-to-run
noise, where tasks near the 50 ms long-task threshold are counted in some runs
only. A production warm revisit also skips the snapshot read itself, which takes
hundreds of milliseconds to seconds on a loaded server.

After the snapshot response, the cold coordinator profile is dominated by
Markdown for visible blocks (about 40 ms) and the single forced layout of the
new transcript (about 80 ms); schema validation took 4-15 ms per snapshot. With 200 sidebar rows a
catalog reload costs about 30 ms of main-thread work and no long task; no
selection path awaits it or reads the conversation detail
(`GET /api/v4/conversations/<id>`). Production server latency (the snapshot, catalog and
change-suffix reads) is outside this client measurement.

Alternatives rejected: skipping schema validation or cloning less of the wire
snapshot removes a small, contract-owned cost; a browser transcript cache would
become a second authority; spacer virtualization or a guessed smaller first
window changes scroll geometry, and a retired window that never refills could
show a gap after a settled process collapses.

One local paired replay of the same historical snapshot preserved the complete
projection and reduced a full browser event callback from 5,197 ms to 116 ms.
These are diagnostic measurements, not latency guarantees. The synthetic Chromium
fixture adds 148 large tool outputs and 32 mirrored receipts to retained history,
then verifies live updates, a coalesced burst, terminal delivery and reader
focus/selection. Work-count regressions bound transcript copying and parsing
independently of mirrored receipt count, without host-sensitive timing gates.
Specs: `application/swarm-receipt-pressure.test.ts`, the existing message receipt
and swarm authority tests, and
the owning crate's test suite.

## Complete application delivery

the owning crate's test suite now drives the shipped application,
selected disposable storage, ordinary root FIFO, production text coalescer and
v4 SSE. Only provider text is synthetic: 40 paced chunks followed by a 20-chunk
burst, with zero or 256 stored historical Turns. It verifies exact durable and
reloaded content, trusted composer input, retained draft/focus and no hot snapshot
refetch. Passive observers record post-ACK notifications, real SSE frames, DOM
arrival, input-handler-to-animation-frame intervals and supported long tasks.
Nine round-trip clock bounds before and after the run qualify clock alignment.

Run `TOFU_LIVE_PIPELINE_OUTPUT=/absolute/directory the test suite -q
frontend/src` with a verified engine for the configured
backend. `python -m benchmarks.live_pipeline receipt.json` recomputes summaries;
its guard refuses incomplete producer/commit/SSE/DOM evidence or clock drift.
Set `TOFU_TURN_DELTA_RECORD_MS=300` for the retained fixed-window policy control;
set it to `0` to measure eager projection using the existing explicit override.
The default remains 300 ms. Use fresh serial processes in alternating
order, identical built assets/work and complete cleanup. Keep backend cohorts
separate. Failed exploratory runs and their causes remain in the run evidence.

These are instrumented local diagnostics. Notification callbacks can race wake
subscribers; they are not native commit/fsync timestamps. Serialized command and
SSE sizes measure logical transport, not physical WAL/storage amplification. DOM
and animation callbacks do not establish displayed pixels or complete input INP.
The fixture excludes real inference, two-hour workload quality and device-wide
performance admission. Long history is viewport-windowed by the actual UI.

An alternating four-process native embedded experiment on Chromium 151 compared
the fixed window with a candidate default that used root FIFO backlog batching.
All eight browser cases preserved exact content, draft/focus and reload results.
Across zero/256 stored historical Turns, text-to-DOM p95 fell from 297–300 ms to
27–34 ms; post-ACK-notice-to-DOM p95 stayed about 26–32 ms. Each case still made
42 storage commands. Logical command bytes grew from 90,085 to 102,544 (+14%);
SSE bytes grew from about 68.7 to 95.5 kB (+39%). Native WAL
buffer counter deltas grew from 0.39–0.59 MB to 0.75–1.05 MB, and measured
application-process CPU rose from 104–230 ms to 183–506 ms. These process-level
counter windows include background work and do not establish per-command I/O
attribution or stable disk footprint. Input-handler-to-frame p95 stayed below
16 ms, with no observed long task in the measured streaming interval.

Decision: withdraw the candidate default; retain the existing operator override
and this measurement. Alternatives rejected: reporting only the latency win
hides physical write and CPU growth; treating unchanged command counts as equal
storage work misses projection/replay amplification. Further default changes need
controlled concurrency and physical-write evidence alongside the latency result.

Concurrent producer coverage uses `TOFU_LIVE_PIPELINE_CONVERSATIONS=N` (default
1; the diagnostic accepts 1–64). Each participant owns an ordinary conversation,
task, attempt, production coalescer and FIFO. A shared start gate releases the
producers. All completions, delivery receipts and exact persisted bodies are
checked before reporting; CPU measurement ends after every producer is joined.
Only the foreground conversation has the measured browser/SSE subscriber and
the requested historical Turns. This is shared-storage producer contention,
not a claim about N browser clients or N concurrent model invocations.

The receipt retains every participant's production/completion timestamps and
scoped command observations. Summaries require overlapping producer lifetimes,
complete populations, matching content, drained delivery and commands inside
the measured window. Foreground command counts remain separate from cohort
counts; process CPU and WAL deltas cover the whole cohort plus incidental
background/instrumentation work. An absent or unfinished peer cannot silently
reduce the measured cost. Older single-conversation receipts remain readable
without being assigned cohort evidence they did not capture.

A same-build native ABBA diagnostic with eight producers compared 300 ms and
80 ms windows (two samples per arm/history size). Foreground text-to-DOM p95
was 296–315 versus 101–110 ms; input-handler-to-frame p95 stayed below 16 ms,
with no observed foreground long task. At zero/256 historical Turns, median
process CPU rose 23%/14% and WAL-window bytes rose 53%/17%. All participants
completed exact content. The existing coalescer batches more work under load,
so cohort command counts differ even with identical final content.
Decision: retain the default window; 80 ms is a measured latency/resource
tradeoff, not reduced write amplification. Reporting only foreground costs
was rejected because storage/CPU are shared. This small diagnostic does not
admit production capacity or real-model task quality. Matched identities,
raw-receipt digests and per-leg observations are in
`tofu_live_pipeline_concurrency_20261015.json`.


## Provider text and committed projection cadence

The durable Python provider-text entry now shares the existing committed
projection deadline with its bounded text coalescer. The 300 ms projection
policy and 100 ms maximum text window remain. First text and structural/close
flushes retain their original order. The character flush hint uses the existing
transport/progress envelopes rather than forcing every 256-character chunk
through delivery. The policy owner and alternatives are in
[task event delivery](TASK_EVENT_DELIVERY.md#provider-text-cadence).

An actual-code ABBA comparison used four fresh processes, eight concurrent
synthetic producers and one Chromium browser, with identical shipped assets
and verified native embedded storage. Two samples per arm/history retained all
exact content, reload, draft/focus and ordered delivery assertions. Median
results for the complete producer window were:

| Stored historical Turns | Application CPU, before → after | WAL-buffer bytes, before → after | Foreground text-to-DOM p95, before → after |
|---|---|---|---|
| 0 | 629.2 → 380.5 ms (−39.5%) | 3,289,229 → 2,403,797 (−26.9%) | 298.0 → 287.0 ms |
| 256 | 620.1 → 448.1 ms (−27.7%) | 3,788,628 → 2,935,658 (−22.5%) | 306.5 → 299.0 ms |

CPU/WAL include background and instrumentation work. Resource sampling covers
the same application process: peak-minus-start RSS was 27–45 MiB before and
27–30 MiB after, while median peak-minus-start thread growth increased by 6.5
threads in each cohort. The existing coalescer worker is now used by larger
chunks; every producer reported it joined with no pending text or failed emit.
Observed candidate buffer peaks were at most 11,286 characters per producer.
These sampled process values are not allocation attribution or OS high-water
marks. No foreground long task was observed; input-handler-to-frame timing,
first-text observations, raw receipt digests and source/asset identities remain
in `tofu_provider_text_cadence_20261016.json`.

Decision: use aligned batching for this provider-text entry. A size-only 4,096
character candidate increased p95 by about 50 ms and was rejected. One earlier
profile-on window dropped samples and was excluded from cost attribution;
performance pairs ran without that profiler. These small local samples cover
the declared synthetic workload, not production capacity, native model ingress,
real inference, device-wide performance or long-task acceptance.

## Native ingress browser evidence

Problem: the Python synthetic producer does not exercise the native text ACK
or terminal writer, and input during model preparation does not prove input
responsiveness during text delivery. Decision: the same live-pipeline browser
fixture accepts `TOFU_LIVE_PIPELINE_PRODUCER=native` with an explicit verified
`TOFU_NATIVE_TERMINAL_TEST_ARCHIVE`. Its paced loopback HTTP provider feeds real
native clients through `run_native_task`, the canonical text/terminal owners,
selected storage and ordinary v4 SSE/DOM. All participants must retain exact
text hashes, ordered native callbacks, completed delivery and joined clients.
Typing starts after visible partial text and before the complete response;
`streamInputHandlerToFrameMs` excludes input before the provider begins or after
the final DOM observation. Missing overlap cannot produce a responsiveness result.

The fixture's independent archive clients include context preparation and
terminal work. It does not model the public ROOT admission or shared production
NativeHost lifetime. Process CPU includes the fixture; waited-child CPU is a
separate process-wide observation, and sampled parent RSS excludes native-child
memory. An unsettled WAL window remains unqualified. The Python producer is a
regression check, not equivalent work for a native/Python speed comparison.
Native callback counts may differ from HTTP chunk counts; exact concatenated
UTF-8 content, sequence and completion are the invariants.

Alternatives rejected: relabeling direct Python callbacks as native execution,
using final text alone to prove streaming, or copying Python batching settings
before measuring native ACK/lifecycle costs. This evidence changes no native
batching, admission or cancellation policy. Tests: `test_live_pipeline_measure`,
native text/task execution contracts and `test_visual_live_pipeline`.

Two fresh native diagnostic processes each ran eight concurrent producers with
0 and 256 stored historical Turns. All four cases observed partial text before
typing, retained all exact content after reload, and joined all 32 client runs.
Text-to-DOM p95 was 296–312 ms; input-handler-to-frame p95 during streaming was
15.2–15.3 ms, with 38 input samples per case and no observed foreground long task.
The original 300 ms projection policy remains. Source/archive/asset identities,
raw receipt digests and scoped resource observations are in the
`tofu_native_live_pipeline_20261016.json`.


## Native interaction observations

Problem: an input-handler-to-animation-frame clock omits the input queue and
cannot establish the browser's next-render duration. Decision: the same complete
application fixture additionally observes browser Event Timing at a 16 ms
threshold, preserving its 8 ms duration granularity and grouping reported events
by interaction ID. A bounded delayed trusted key calibrates the observer before
the workload; it is excluded from the measured CPU/stream window. Native key
counts must match the trusted composer-key population, and dropped observations,
failed calibration or missing overlap refuse qualification.

Event Timing omits events below its threshold. Reported durations describe that
observed subset; an empty subset remains absent, not zero latency or a complete
INP score. Scroll wheel events are outside Event Timing, so trusted upward/downward
progress and scroll-handler-to-frame observations remain separate. The existing
exact content, durable reload, draft/focus, complete producer population and
selected-store checks still apply. Alternatives rejected: relabeling animation
callbacks as next paint or inserting zero durations fabricates unobserved work;
changing batching/rendering policy would confound the diagnostic extension.
The timing definitions follow the [W3C Event Timing working draft](https://www.w3.org/TR/event-timing/).

The fixture closes the explicitly requested setup dialog through its real close
control before calibration. Scroll progress uses successive observed positions
after the trusted wheel timestamp: content may grow while the pointer moves,
and compositor scrolling may precede the passive main-thread wheel callback.
Neither clock's position is a reliable pre-scroll baseline. Raw failed receipts
remain available; new receipts qualify only after owned fixture cleanup succeeds.

`TOFU_LIVE_PIPELINE_HISTORY=256,4096` selects explicit stored-history populations;
the default remains `0,256`. This does not force every stored Turn into the
viewport or change application pagination. Use fresh processes and frozen assets,
report storage and producer cohorts separately, and retain failed exploratory
runs. These diagnostics exclude physical display latency, field INP, real model
quality, long-task recovery and production-capacity admission. Guard coverage is
the owning crate's test suite; the actual browser producer remains
the owning crate's test suite.

Two fresh native-storage application processes passed the default 0/256-history
cases with eight concurrent Python producers. Each recorded 38 trusted keys;
33–38 interactions per case were reported above the timing threshold. Reported
interaction-duration p95 ranged from 32 to 48 ms; text-to-DOM p95 was 277–288 ms.
All four cases retained draft/focus, exact durable content and owned cleanup;
the history cases also observed trusted upward/downward scroll progress. These
are current-source observations, not an optimization comparison. Source, asset,
receipt identities and failed explorations are retained in the
`tofu_browser_interaction_20261016.json`.

The original 4096-history extension failed owned cleanup in both exploratory
processes: native `conversation.delete` returned `database_resource_exhausted`.
Its former eager event retirement shared the 2000-row identity collector limit.
The earlier collector wrote timing
summaries before cleanup; those scenarios remain failed and cannot qualify the
larger-history boundary. The current collector publishes a qualified summary
only after cleanup. Those historical failures remain failed observations.

Native deletion now pins exact identity sources and delegates bounded event
reclamation to existing maintenance, as specified in
[canonical event lifetime](STORAGE_EVENT_REPLAY.md#deleted-conversation-event-lifetime).
Two fresh application processes using the verified candidate binary/library
passed all six 0/256/4096-history cases with eight concurrent synthetic Python
producers, including exact content, draft/focus, scroll and owned cleanup.
Native regressions separately cover 97 nonempty event ranges, restore, cursor
reopen, identity reuse and partial/final cleanup filesystem faults. A matched
daemon work-count probe with 97 Turns of approximately 64 KiB content measured
6,398,259 collected/decoded blob bytes during old foreground deletion and zero
in the candidate. Deferred cleanup still performs bounded background work;
this is not a whole-system cost or latency speedup claim. Source/build identities,
counts and scope are retained in the
`tofu_conversation_event_retirement_20261016.json`.

## Interaction smoothness across chat, settings and world

Problem: live Chromium profiles and client `browser.main_thread_stall` logs
showed five recurring interaction bottlenecks on the main thread:
1. CSS keyframes and transitions animated layout properties (`width` on
   `.toast-progress` and `.w-loader i::before`, `left`/`margin-left` on
   sheen/progress animations), forcing up to 60 full-page layouts/second even
   while idle or typing.
2. Synchronous Read/Write interleaving triggered forced layouts on chat resize
   (`chrome-geometry.ts` reading scroll state after mutating `--input-area-h`),
   typing (`composer-input.ts` unconditionally setting `height: auto` on every
   keystroke), info-rail tracking (`info-rail.js`), toolbar reflow (`main.js`),
   instant viewport scrolling (`conversation-viewport.ts` toggling inline
   `scroll-behavior`), visibility checks (`turn-render-observations.ts`,
   `mcp-settings-reads.ts`), and `#/world` mount (`world/app.ts` synchronous
   `onResize()` / `syncInsets()`).
3. Opening Settings blocked non-routing tabs (`search`, `network`, `advanced`,
   `feishu`, `translate`) as `inert` for 5–7 s behind upstream subscription
   catalog discovery, eagerly mounted all collapsed provider cards and hidden
   model catalog rows (+4,859 DOM nodes), and left them attached after closing.
4. Conversation switching repeated project-level coordination reads
   (`coordination`, `reports`, `progress`), duplicate cold `project/status`
   enrichment, premature un-anchored `turns/rounds` reads before
   `roundOwner > 0`, warm-revisit `turns/rounds` and task-presentation reads,
   background-activity polls, and synchronous `hljs.highlightAuto()` scans for
   code blocks whose explicit grammar was already being lazy-loaded.
5. Non-startup utilities (`export-images.ts`, `preference-actions.ts`) sat in
   the eager startup bundle, and lazy feature chunks began downloading only on
   `click` rather than on pointer/focus intent.

Decision: structural fixes only (no tuning parameters, TTLs, or debounce
intervals):
- Replace layout-animating keyframes/transitions with GPU-composited
  `transform: scaleX / translateX` (`14-toasts.css`, `01-message-surfaces.css`,
  `05-paper-report-media.css`, `03-paper-reader-responsive.css`,
  `27-world-office.css`) and migrate `14-toasts.css` to strict design tokens.
- Enforce Read-before-Write and skip no-op writes in `chrome-geometry.ts`,
  `composer-input.ts`, `conversation-viewport.ts` (native
  `scrollTo({ behavior: 'instant' })`), `info-rail.js`, `main.js`
  (`_reflowToolbar` signature gate), `turn-render-observations.ts`,
  `mcp-settings-reads.ts` (DOM class check instead of `offsetParent`),
  `world/app.ts` (initial `ResizeObserver` delivery + hidden-panel inset
  short-circuit), and `office-game/engine/stage.ts`.
- Unlock non-routing Settings panels as soon as `loadServerConfig` resolves
  while preserving `subscription_discovery_first` and save readiness gates
  (`core-panel.ts`), skip hidden Models tab DOM builds (`model-catalog-tab.ts`),
  lazily hydrate collapsed `<details class="stg-provider-card-v2">` bodies on
  `toggle` (`provider_render.js`, `reasoning-editor.ts`), use O(1) maps in
  `provider-request-names.ts`, lazy-load MCP icon images (`settings/mcp.js`),
  and clear heavy provider/model DOM trees in `closeSettings()`
  (`save-export.ts`).
- Reuse push-epoch-validated project coordination reads for non-Coordinator
  same-project switches (`presence.js`), deduplicate unchanged cold
  `project/status` enrichment (`project_state.js`), gate `roundDirectoryKey()`
  on `hasRoundDirectoryOwner` (`conversation-sync.ts`, `turn-runtime.ts`) and
  retain revision-matched directory snapshots (`round-directory-navigation.ts`)
  and settled task presentations (`task-time-presentations.ts`), refresh
  background activity view without polling on conversation switch
  (`background-activity.js`, `main_conv_lifecycle.js`), and skip synchronous
  `highlightAuto()` when an explicit grammar is being lazy-loaded
  (`markdown/code-blocks.ts`).
- Lazy-load `export-images.ts` and `preference-actions.ts` off the startup
  bundle (`main.ts` stays at 626.1 KiB gzip under the 628 KiB ceiling) and warm
  lazy domain chunks on explicit `pointerenter` / `focusin` intent without
  blanket idle preloading (`application.ts`).

Alternatives rejected: timed caches or debounce intervals (add tuning
hyperparameters and stale windows); skipping Coordinator chat fresh reads on
entry (breaks messaging-app unread semantics); bypassing `subscription_discovery_first`
for routing reads (violates Settings load lifecycle).

Paired read-only live A/B comparison on 2026-12-01 (headless Chromium against
live `127.0.0.1:15000` via `readonly_proxy.mjs`, baseline `main` `1e8baa0a` vs
candidate `--frontend-dir` + `static/styles.css` overlay):

| Scenario / Metric | Baseline (`main`) | Candidate | Delta |
|---|---:|---:|---:|
| Idle `#/chat` (3 s) — layouts / style recalcs | 165 / 177 | 7 / 43 | -95.8% / -75.7% |
| Composer typing (43 chars) — layouts / layout ms / script ms | 197 / 26.5 / 844 | 49 / 15.4 / 556 | -75.1% / -41.8% / -34.1% |
| Cold conv switch (3× ToFu project) — avg layouts / API reqs | 51.7 / 42 | 30.3 / 28 | -41.4% / -33.3% |
| Warm conv switch (3× ToFu project) — avg layouts / layout ms / API reqs | 33.3 / 20.1 / 21 | 10.3 / 12.4 / 12 | -69.1% / -38.3% / -42.9% |
| Settings open — Search/Config interactive time | 7,224 ms | 441 ms | -93.9% (16.4×) |
| Settings open — DOM nodes added / retained after close | +4,859 / 10,768 | +507 / 6,564 | -89.6% / -39.0% |
| Settings `api` (Providers) tab — layout ms (count) | 187.1 ms (7) | 37.5 ms (2) | -79.9% (5.0×) |
| Settings `advanced` / `preferences` tab — layouts | 14 / 10 | 3 / 4 | -78.6% / -60.0% |
| `#/world` cold boot — layouts / style recalcs / script ms | 39 / 102 / 368 | 19 / 55 / 229 | -51.3% / -46.1% / -37.7% |
| `#/world` 2 s idle — layouts / layout ms | 64 / 17.8 ms | 26 / 7.5 ms | -59.4% / -58.1% |

Specs: `conversation-viewport.test.ts`, `round-directory-navigation.test.ts`,
`task-time-presentations.test.ts`, `project-coordination-surface.test.ts`,
`project-coordination-entry.test.ts`, `world/app.test.ts`,
`tests/application_interactions.test.cjs`, `tests/markdown-rendering.test.cjs`,
the owning crate's test suite, and provider/visual browser
regression suites.

## Settings sub-page, OAuth accounting and progress validation latency

Problem: even after the main-thread smoothness pass, opening Settings and
clicking through sub-pages (`Providers`, `Presets`, `Subscription / Usage`,
`Messaging`, `Skills`, `MCP`, `Tools`, `Preferences`, `Speech`, `Knowledge`)
still stalled for seconds on real workspaces (802 conversations, 86,616 API
rounds, 3 OpenCode Go accounts, Bailian Token Plan, Codex OAuth, and a 162 KiB
coordinator progress board):
1. Backend OAuth & subscription endpoints repeated expensive work on every
   request:
   - `load_provider_templates()` re-read and normalized all 53 JSON templates
     from disk on every call (~35 ms), and `SubscriptionAccounts.directory()`
     invoked `account_provider_for_subscription()` repeatedly while scanning
     offerings in O(N×M) without `token_snapshot()` (~320 ms CPU per
     `/api/v4/oauth/subscriptions` request).
   - `load_subscription_usage()` and `load_account_usage()` rescanned all 802
     conversations (86k+ `apiRounds`) from scratch on every `/api/v4/oauth/usage`
     call, importing `observed_usage_totals` and formatting `time.strftime(gmtime)`
     inside the inner loop (~1.2–1.4 s CPU; 3.5–10 s under live contention).
   - `load_plan_quotas()` and `refresh_plan_supplies()` /
     `refresh_subscription_catalogs()` probed upstream accounts sequentially,
     compounding RTT across accounts and delaying `/api/v4/oauth/status` and
     `/api/v4/oauth/usage/quotas`.
   - `validate_progress()` ran `Draft202012Validator` three times per
     `/api/v4/project/coordination/progress` read on the full 162 KiB task
     board (~68 ms × 3 = ~204 ms CPU).
2. Frontend Settings reads queued and flashed unnecessarily:
   - `openSettings()` launched secondary OAuth/CatPaw reads ahead of
     `loadServerConfig()`'s microtask-dispatched fetch, contending for
     HTTP/1.1 connection slots.
   - Reopening Settings wiped `#stgProviderList`, `#stgModelCatalog`,
     `#stgPresetTable`, `#mcpCatalogGrid`, `#toolsInvBody`, `#prefsStatus`,
     and `#sttStatusBanner` back to `"正在加载..."` despite staged client data.
   - Visiting `Messaging` issued a duplicate `/api/v4/server-config` fetch,
     `Skills` serialized `catalog()` and global `list()` behind
     `/api/v4/project/recent`, and `Knowledge` began downloading its lazy
     presenter chunk only on click.

Decision: structural concurrency, exact invalidation witnesses, and
zero-spinner projection (no TTLs, debounce timers, or arbitrary caps):
- **Stat-witness template/feed caches** (packages/tofu-model-routing/src,
  packages/tofu-model-routing/src): cache parsed templates/feeds keyed
  by exact filesystem `(name, st_mtime_ns, st_size, st_ino)` witnesses and
  return fresh clones (`orjson.loads` with `copy.deepcopy` fallback).
- **Single-pass indexed OAuth directory & request authority snapshot**
  (`packages/tofu-oauth/`, `packages/tofu-front-rs/host/src/routes/`): pre-index
  accounts/accesses/credentials/connections/offerings in one O(N) pass inside
  `token_snapshot()`, derive account namespace directly from the subscription
  spec, and share one `ModelRoutingRepository().get(boundary)` read per
  request via a ContextVar when using the concrete `SubscriptionAccounts`.
- **Per-conversation compiled usage cache & fast date key**
  (`packages/tofu-oauth/`): hoist `observed_usage_totals`, memoize
  UTC day index `(at // 86_400_000)`, compile per-conversation summaries keyed
  by exact conversation metadata witness, and reuse an exact-witness merged
  result (`cache_identity is` check) with a receipt-disjointness fast path and
  exact tuple-level fallback on cross-conversation receipt collisions.
- **Parallel upstream OAuth/plan probes** (packages/tofu-model-routing/src,
  packages/tofu-model-routing/src, packages/tofu-model-routing/src,
  packages/tofu-model-routing/src, `packages/tofu-oauth/`,
  `packages/tofu-front-rs/host/src/routes/`): wrap `oauth_status()` in `token_snapshot()` and
  fan out independent provider/account upstream probes via `ThreadPoolExecutor`
  while keeping authority CAS reconciliation sequential and deterministic.
- **Canonical-digest progress validation fixed point**
  (`packages/tofu-turn-lifecycle/`,
  `packages/tofu-project/`): memoize valid progress documents by
  canonical `orjson.dumps(..., OPT_SORT_KEYS)` `blake2b` digest (guarded by
  `_is_plain_json_value` when `decoded=False`, `decoded=True` for JSON-decoded
  reads).
- **Frontend Settings session reuse, FIFO priority, parallel Skills & zero-spinner reopen**
  (`frontend/src/features/settings/server-config-reader.ts`, `core-panel.ts`,
  `knowledge-tab.ts`, `tools-inventory.ts`, `speech.ts`,
  `frontend/src/features/skills/panel.ts`,
  `frontend/src/features/memory/preferences.ts`,
  `frontend/src/runtime/sections/settings/mcp.js`): retain the settled
  `CoreServerConfig` per `SettingsReadSession` (`{force: true}` for explicit
  post-OAuth refresh), dispatch `loadServerConfig` and
  `refreshSubscriptionCatalogs` ahead of secondary OAuth/CatPaw reads,
  parallelize `skillProjects()`, `catalog()`, and global `list()` in Skills,
  preload `knowledge-presenters` on `pointerover`/`focusin` over the Knowledge
  tab, and project staged data immediately on reopen while fresh reads
  reconcile in place (keeping `settingsTab_preset` `inert` until authoritative
  config/routing settles).

Alternatives rejected: timed/TTL caches for OAuth usage or templates (can serve
stale account state after writes); skipping authoritative Settings re-reads on
reopen (risks stale routing or presets); eager preloading of all lazy tabs on
modal open (wastes bandwidth and CPU for unused tabs).

Paired A/B measurements on 2026-12-01 (backend microbenchmarks on the live
802-conversation / 86,616-round workspace & 162 KiB board; frontend headless
Chromium against live `127.0.0.1:15000` via `readonly_proxy.mjs`):

| Benchmark / Metric | Baseline (`main`) | Candidate | Speedup / Delta |
|---|---:|---:|---:|
| `load_provider_templates()` (53 templates) | 35.09 ms | 4.36 ms | 8.0× |
| `SubscriptionAccounts.directory()` (`/oauth/subscriptions`) | 319.79 ms | 1.17 ms | 273.3× |
| `load_subscription_usage()` (802 convs / 86k rows, 0 changed) | 1,241.01 ms | 0.81 ms | 1,532× |
| `load_subscription_usage()` (802 convs / 86k rows, 1 conv changed) | 1,229.86 ms | 24.81 ms | 49.6× |
| `load_account_usage()` (802 convs / 86k rows) | 495.59 ms | 12.99 ms | 38.2× |
| `load_plan_quotas()` (3 accounts, 300 ms RTT) | 907.08 ms | 321.74 ms | 2.82× |
| `refresh_plan_supplies()` (2 plans, 400 ms RTT) | 855.77 ms | 438.59 ms | 1.95× |
| `validate_progress()` (real 162 KiB board, 3×/read) | 68.08 ms | 0.77 ms | 88.4× |
| Warm-reopen Settings loading spinners (6 sub-pages) | 3 | 0 | -100% |
| Duplicate `/api/v4/server-config` on Messaging tab | 1 | 0 | -100% |
| Skills `catalog` start lag after `project/recent` | 9.6 ms | 0.3 ms | parallel |
| Knowledge chunk download on hover before click | 0 (on click) | 1 (on hover) | preloaded |

Specs: Vitest `frontend/src/features/{settings,skills,memory,voice,world}/`
(44 files, 314 tests); the owning crate's test suite,
`test_settings_tab_activation`, `test_settings_mcp_reads`,
`test_settings_import_oauth_lifecycle`,
`test_settings_plan_accounts_browser`, `test_frontend_skills_panel_design`,
`test_frontend_tools_panel`; the owning crate's test suite,
`test_provider_template_feed`, `test_plan_quota`,
`test_opencode_go_usage`, `test_command_code_usage`,
`test_subscription_catalog_baseline`, `test_speech_routing_lifecycle`;
the owning crate's test suite, `test_oauth_usage_api`;
the owning crate's test suite.

## Wave P1: Compiled Sync Validators, Streaming DOM/Markdown, Layout & Canvas Hot Paths (2026-12-14)

**Problem:** High-frequency streaming, rich card updates, canvas pan/zoom, and
Slide Studio editing still paid avoidable CPU and layout overhead:
1. Every SSE `attempt.event` ran an interpreted JSON-Schema walker over a 135 KiB
   `CONVERSATION_SYNC_SCHEMAS` table and validated `AttemptEvent` twice per frame.
2. `reconcileRichCardHtml` (`frontend/src/conversation/ui/rich-card-reconciliation.ts`)
   scanned all descendants via `querySelectorAll('*')` for `scrollTop`/`scrollLeft`,
   allocated `Array`/`Map`/`JSON.stringify` keys on every unchanged steady-state
   update, re-read `document.getSelection()` even inside enclosing
   `preserveReaderState`, and ran top-down `isEqualNode` across outer wrappers.
3. Streaming Markdown (`frontend/src/markdown/index.ts`,
   `frontend/src/markdown/streaming-prefix.ts`,
   `frontend/src/conversation/ui/renderers/stable-dom.ts`) projected settled
   blocks twice on boundary transitions, re-parsed entire growing tight lists
   from item 0 on every token ($O(L^2)$), and scanned `.outerHTML` across all
   settled `<li>` items on every list update.
4. `commitLatest()` in `frontend/src/conversation/ui/surface-engine.ts` read
   `options.scrollViewport?.scrollTop` immediately after DOM writes on the tail-follow
   hot path (forcing synchronous layout) and scheduled redundant residency frames
   when turn counts had not changed while following the tail; `info-rail.js`
   scanned `nextElementSibling` in $O(N^2)$; `text-blocks.ts` rewrote unchanged
   `className`/`dataset`/`aria-*`/`textContent` attributes unconditionally.
5. `frontend/src/features/office-game/engine/stage.ts` rewrote per-button
   `left`/`top`/`width`/`height` on every camera pan/zoom/inset frame;
   `frontend/src/features/world/diorama.ts` recomputed `roomFurniture(zone)` on
   every draw/light pass; `frontend/src/features/world/life.ts` called
   `ctx.measureText` on every badge frame; `conversation_list.js` scanned
   `conversations` three times in `_renderFolderTabsInner` with `JSON.stringify`
   and leaked `_appendLoadMoreAffordance`'s `IntersectionObserver`; Slide Studio
   (`slide-studio.ts`, `slide-studio-rail.ts`) wiped `railEl.innerHTML` and
   reloaded all $N$ 1280×720 iframes after editing a single slide.

**Decision:** Pure algorithmic and exact-invalidation optimizations with zero
tuning hyperparameters (no debounce/throttle windows, magic caps, or blind TTLs):
- Compile `CONVERSATION_SYNC_SCHEMAS` in `packages/tofu-xtask/src/conversation_sync.rs`
  to direct TypeScript validator combinators with hoisted `RegExp` constants and
  null-prototype property/discriminator dispatch, and validate `AttemptEvent`
  once per SSE event.
- Track user-scrolled elements via a passive capturing `scroll` listener per
  `Document` (plus intrinsic `pre, textarea` checks) in
  `frontend/src/conversation/ui/rich-card-reconciliation.ts`, skip redundant
  `getSelection()` inside enclosing `preserveReaderState`, add a zero-allocation
  in-order `tryReconcileChildrenInOrder` fast path, and short-circuit `isEqualNode`
  on leaves and explicitly keyed items (`depth > 0`) instead of outer wrappers.
- Compute `findStreamingPrefixEnd` before projecting in `frontend/src/markdown/index.ts`,
  add exact tight-unordered-list incremental prefix reuse
  (`findStreamingTightListSplit` in `frontend/src/markdown/streaming-prefix.ts`,
  invalidating immediately on any blank line/nested block for exact loose-list
  parity), and track `_tofuTailOffset` / `_tofuListLiEnds` with cached `<li>`
  serialization in `frontend/src/conversation/ui/renderers/stable-dom.ts`.
- Capture `preWriteViewportTop` before DOM writes and skip no-op tail-follow
  residency frames in `frontend/src/conversation/ui/surface-engine.ts`; pre-index
  per-lane `nextHostByHost` linearly in `frontend/src/runtime/sections/info-rail.js`;
  guard DOM attribute/class/text writes in `frontend/src/conversation/ui/renderers/text-blocks.ts`.
- Keep `.evo-target` buttons in world coordinates and apply a single
  GPU-composited `transform: translate3d(ox, oy, 0) scale(s)` on
  `.evo-stage-targets` in `frontend/src/features/office-game/engine/stage.ts`;
  memoize `roomFurniture(zone)` by exact geometry signature (`WeakMap`) in
  `frontend/src/features/world/diorama.ts` and cache badge text widths in
  `frontend/src/features/world/life.ts`.
- Fuse the 3 folder-tab conversation scans into one linear pass without
  `JSON.stringify` and disconnect `loadMoreObserver` in `_teardownConvVirtual`
  (`frontend/src/runtime/sections/ui/conversation_list.js`).
- Track monotonic per-page revisions (`pageRevs`) in
  `frontend/src/conversation/ui/cinema-director/slide-studio.ts` and update
  buttons/selection/text and only modified slide iframes in-place via
  `syncSlideRailInPlace` in `frontend/src/conversation/ui/cinema-director/slide-studio-rail.ts`.

**Alternatives rejected:** Throttling SSE/markdown/canvas updates or adding
debounce timers (violates zero-hyperparameter rule and adds input/stream latency);
dropping `isEqualNode` on keyed card items (profiled as a 2× regression on
40-card live updates where 39 cards are unchanged); skipping loose-list
invalidation during streaming list reuse (would diverge from CommonMark `<p>`
wrapping).

Deterministic Node v22.6.0 + Vite SSR + JSDOM microbenchmarks and Vite production
bundle measurements (2026-12-14, same host, apples-to-apples):

| Metric / Benchmark | Baseline | Wave P1 | Delta / Speedup |
|---|---:|---:|---:|
| `frontend/src/main.ts` startup JS (gzip) | 627.9 KiB | 482.1 KiB | -145.8 KiB (-23.2%) |
| `application-*.js` startup JS (raw) | 1,851.1 kB | 1,413.0 kB | -438.1 kB (-23.7%) |
| `static/styles.css` critical CSS (gzip) | 224.2 KiB | 211.1 KiB | -13.1 KiB (-5.8%) |
| SSE decode + `AttemptEvent` validate (5,000 events) | 70.58 ms | 11.63 ms | 6.1× faster (-83.5%) |
| SSE decode single-pass production path (5,000 events) | 70.58 ms | 3.67 ms | 19.2× faster (-94.8%) |
| `reconcileRichCardHtml` (100 updates × 40 cards, total incl. 707 ms HTML parse) | 1,221.42 ms | 983–1,044 ms | -14.5% to -19.5% (-35% to -46% JS overhead) |
| Streaming Markdown (50 blocks × 4 tokens) | 248.34 ms | 245.97 ms | linear O(N), zero double-project |
| Streaming Markdown list (100 items × 2 tokens, exact tight & loose parity) | 1,150.48 ms | 220.56 ms | 5.2× faster (-80.8%) |

Specs: `frontend/src/core/conversation-sync.test.ts`,
`frontend/src/conversation/ui/rich-card-reconciliation.test.ts`,
`frontend/src/conversation/ui/renderers/stable-dom.test.ts`,
`frontend/src/conversation/ui/conversation-surface.test.ts`,
`frontend/src/conversation/ui/cinema-director/controller.test.ts`,
`frontend/src/features/office-game/testing/engine.test.cjs`,
`frontend/src/features/world/diorama.test.ts`,
`frontend/src/features/world/life.test.ts`,
`frontend/src/ui/disclosure.test.ts`, and `cargo test -p tofu-xtask`.

<!-- Evidence note: former docs/evidence/ artifact snapshots cited here were retired from the tree; cited JSON artifacts remain recoverable from git history. -->

## Wave P2: Sidebar Status/Formatter Memoization, `turn-blocks` Streaming Prefix Reuse, Linear Sidecar Merge & `WeakMap` Dock Signatures (2026-12-24)

**Problem:** Structural audit of sidebar rendering and active-Turn view-model
selection (`frontend/src/`) identified five remaining quadratic or repeated
hot-path allocations during live streaming and large-sidebar updates:
1. `frontend/src/features/coordinator-conversation-group.ts` constructed a fresh
   `new Intl.RelativeTimeFormat(...)` for every non-running member on every
   render pass and called `ports.status(c)` twice per member (`rankedMembers()`
   and `updateRow()`).
2. `frontend/src/runtime/sections/ui/conversation_list.js` recomputed
   `_convStatusFlags(c)` repeatedly for the same conversation across coordinator
   groups, mission filters, status hashes, and virtualized row reconciliation
   within a single `renderConversationList()` frame.
3. `frontend/src/conversation/presentation/view-model/turn-blocks.ts` rebuilt
   every settled `ConversationBlockViewModel` object from scratch on every
   streaming `content`/`thinking` delta, breaking `Object.is` identity for prior
   settled blocks and forcing downstream diffing work proportional to total
   Turn block count.
4. `frontend/src/conversation/presentation/view-model/projection-sidecars.ts`
   injected inline sidecar blocks using `blocks.findIndex(...)` + `blocks.splice(...)`
   in a loop ($O(I \times B)$).
5. `frontend/src/agent-sidebar-dock-projection.ts` built per-round revision
   keys via `JSON.stringify([source, agent])`, which triple-serialized `agent`
   and full `round.toolContent` payloads on every dock update.

**Decision (zero tuning hyperparameters; exact identity invalidation):**
- Memoize `Intl.RelativeTimeFormat` by normalized `document.documentElement.lang`
  and pass `precomputedStatus` from `rankedMembers()` into `updateRow()` in
  `coordinator-conversation-group.ts`.
- Add a synchronous frame-scoped `_renderPassStatusFlags` `Map` bounded strictly
  by `try/finally` inside `renderConversationList()` in `conversation_list.js`
  (regenerating `frontend/src/runtime/app-runtime.js`): unlike a cross-frame
  cache spanning multiple owners (previously rejected above), this map lives
  only for one synchronous render pass so it cannot go stale across frames.
- Add `streamingPrefixMemo` (`WeakMap` keyed on the immutable
  `turn.projection.segments` array reference) in `turn-blocks.ts`, reusing all
  prior settled `ConversationBlockViewModel` objects by exact `Object.is`
  identity across streaming text/thinking tail deltas (guarded cleanly when
  translations, `proposedPlan`, coalescing boundaries, or tail-block presence
  change, preserving exact `resumable: false` output parity).
- Replace `findIndex` + `splice` in `projection-sidecars.ts` with a single
  $O(B + I)$ bucketed merge pass preserving exact tie-break order.
- Replace `JSON.stringify([source, agent])` in `agent-sidebar-dock-projection.ts`
  with `WeakMap`-cached `cachedAgentSignature(agent)` + lightweight
  `assignmentRevisionSignature(round, agent)` without serializing `toolContent`.

**Alternatives rejected:** Cross-frame TTL caches for sidebar status flags
(risks stale status across owners and violates Principle 5); skipping
`turn-blocks` validation on translation/plan toggles (would render stale
translated or proposed-plan blocks).

**Specs:** `frontend/src/conversation/presentation/view-model/turn-blocks.test.ts`
(proves exact `Object.is` preservation on settled prefix blocks across live
streaming text/thinking deltas and clean invalidation on translation/plan
changes), `frontend/src/features/coordinator-conversation-group.test.ts` (proves
single `ports.status` invocation per member per render),
`frontend/src/agent-sidebar-dock-projection.test.ts` (proves stable revision
keys without `toolContent` serialization and exact change detection), plus
`npm run check:runtime`, `npm run typecheck`, and `make test-frontend`.
