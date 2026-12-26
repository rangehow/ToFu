# Conversation rendering contract

Internal machine briefs carrying explicit execute relay instructions show the localized brief label and keep the verbatim payload in technical details. Swarm summaries omit the courier header. This presentation rule never classifies a human message as a machine brief.

> **Cutover note (2026-12-07):** this contract now names the current browser
> owners. The Python rendering sections were removed with the Python tree on
> 2026-12-04; historical layout decisions remain in Git.

The conversation surface renders the server's v3 snapshot plus ordered changes.
That snapshot is the authority; the browser never creates a second message
array, attempt state machine or settlement path. Presentation models are
explicit and keep stable Turn, attempt and tool-call identities so replay and
reload are deterministic.

## Current owners

| Concern | Owner |
|---|---|
| Conversation domain, reducer and presentation models | `frontend/src/conversation/domain/`, `presentation/`, `application/` |
| Conversation surface, viewport and windowing | `frontend/src/conversation/ui/conversation-surface.ts`, `conversation-viewport.ts`, `surface-windowing.ts` |
| Tool cards, groups, checklist/timer/motion cards | `frontend/src/conversation/ui/tool-cards/`, `tool-groups/`, `checklist-card/`, `timer-card/`, `motion-card/` |
| Turn context rail | `frontend/src/conversation/ui/turn-context-rail/` |
| Rich responses | `frontend/src/rich-response/` |
| Turn review | `frontend/src/features/turn-review/` |
| Retained runtime sections (shrink-only) | `frontend/src/runtime/sections/` |
| Styles and design tokens | `frontend/src/styles/application/`, `styles/settings/` |
| Generated runtime/styles | `npm run generate:runtime`, `npm run generate:styles` |

The architecture contract is
`contracts/frontend_conversation_architecture_v1.json`; the sync wire contract
is [CONVERSATION_SYNC_V3.md](contracts/CONVERSATION_SYNC_V3.md).

## Two-zone geometry

A conversation keeps the reply column and the per-Turn context rail as two
zones. The shell reserves the rail track once a conversation has shown a rail
(tri-state latch), never from which Turns happen to be mounted. Opening a
conversation keeps the two-zone geometry even before the first rail-bearing
Turn paints. The composer keeps its left-edge lock.

The rail belongs to the Turn's context snapshot; it is not hoisted to a
conversation-level panel. A missing input Turn may be requested while the
reader is in its first reply Turn. Residency never retires the nearest mounted
rail host above a resident Turn.

## Grouped reply zones

A Turn's reply is grouped into stable zones: reasoning disclosure, prose,
tool panel and outstanding/review controls. Each round's reasoning block is
retained by the view model; the mounted disclosure joins them by first-member
identity so reader state survives repaints. Tool rows share one text edge and
one outcome column.

A system intervention is rendered as its own note or card, never injected as
model prose. A pending, streaming, terminal, failed, cancelled, superseded or
restored state stays distinguishable; completion is never inferred from a
missing DOM node.

## Compact action reading (2026-10-27; Execution Sheet 2026-12-22)

One structured scannable line per tool call inside the non-reparenting Execution Sheet:

- unified 20px category-tinted icon micro-tile (`read`, `search`, `edit`, `run`,
  `web`, `agent`, with dedicated glyphs for `read_file`, `list_files`, `glob`,
  `apply_patch`, `delete_file`, `move_file`, `git_*`, `code_symbols`, `poll`, `kill`);
- structured intent typography (verb + muted directory + primary filename +
  `Lstart-end` range pill, or command executable + args, or flattened batch
  summary), one line on desktop and clean ellipsis truncation on phones; full
  text in the tooltip and evidence pane;
- trailing metadata lane (`COMPACTED` tonal chip + hover-only debug/fold
  controls) preceding one aligned outcome slot and disclosure caret column;
- running steps carry primary ink and a 3px left accent rail; failed steps carry
  a 3px error rail, error chip, and inline failure reason;
- the closed header shows activity and a direct error filter. Opening it reveals
  round counts and category filters (`read`, `run`, `edit`, `other`) without reparenting
  mounted leaves; parallel bursts of 3+ consecutive settled read-only calls in
  one model round fold seamlessly inside the same sheet with target previews.

Check evidence belongs to the individual call, not a Turn-wide verdict in the
header, file summary or footer. Unchecked edits retain the verification action.
The footer reports confirmed reasoning depth only; a request is not proof of use.

Command rows render only recorded command evidence: native live/history
arguments or a recoverable display query. When an ACP history/live round carries
only a prompt-only title (`$`) or a serialized argument preview, the row shows
an explicit unavailable-details note instead of a bare `$` prompt or raw
argument JSON, and any recorded output stays visible.

A routine `send_agent_message` row collapses to its first authored line.
Failed and unconfirmed sends open by default, and the fold stays reader-owned
across receipt repaints. Type ramp: 15px prose at 1.65, 14px tables, 13px rows
and evidence, 12px metadata; code/tables at 1.5 line height, 800px measure.

## Registered tool cards

The `research_document` progress card loads on demand. It matches the task
in a complete response to the request and displays the paper status
independently of lookup success. A blocked run keeps its gate problems,
quoted results and proposed experiments visible as distinct groups.
Quotes are escaped literal text. Only a nonempty claim with quoted results
counts as a finding. A missing quote gets its own group, even if the author
gave the claim a strong rating. The comparison, metric and falsifier remain
under the untested hypothesis. Draft titles and the opening rationale have
a separate disclosure so proposed support, differences from prior work and
scope limits cannot add to the count of findings. The review setup describes
the chosen model pairing and makes no assertion that a review took place.

Some failed stages stop before writing a list of errors. The card keeps a
provider hint alongside distinct stage errors and falls back to the recorded
failure reason when neither is available. Region restrictions carry the same
label on the visible status and the accessible issue marker. The delivery
badge requires a completed stage, delivered status and destination without a
reported error. Partial snapshots retain their normal artifact reader.

## Reasoning

A readable reasoning summary is shown in the single reply-level disclosure.
An encrypted/opaque reasoning block is never rendered as text. Multiple rounds
merge into one disclosure while the view model keeps the per-round chronology.
A finish-tag-only reasoning state is labelled as finished without a summary;
it does not fabricate prose.

<a id="finish-tag-reasoning-mapping"></a>
### Finish-tag reasoning mapping

The provider finish tag and the presence/absence of a readable summary map to
one of: summary available, finished without summary, truncated, or refused.
The mapping is presentation policy, not a second completion authority. A
provider error or a stream that ends mid-block shows the terminal error, not a
fake reasoning summary.

## Repaired and rejected tool calls

A repaired argument set is rendered with its repair provenance; the reader can
open the canonical arguments and see that they were repaired. A rejected call
shows the admission/authority reason and keeps the original arguments in
evidence. Neither state is silently converted into a successful result or a
plain error message.

## Rich responses and published assets

A rich-response block is validated against its generated contract before
render. Published images, audio, video and document previews use the
owner-scoped URL from the artifact/media owner; the renderer does not inline a
private path or a credential. An unavailable asset shows a typed placeholder
and keeps the text/tool evidence.

<a id="native-rich-responses-and-published-assets"></a>
### Native rich responses and published assets

Native response documents are parsed once by the rich-response owner and
projected into stable block identities. Published assets are content-addressed
or owner-scoped; a stale/deleted asset is an explicit unavailable state, not a
broken image with no explanation.

<a id="turn-evidence-ledger-and-side-by-side-media"></a>
### Turn evidence ledger, streaming citations, and side-by-side media (2026-12-13)

**Problem:** inline prose citations (`[[cite:blockId/sourceId]]`) previously
required the model to copy every source title, URL, and excerpt into a trailing
`tofu-ui` JSON fence, inflating output tokens, delaying citation activation
until stream completion, and creating URL-hallucination risk. Multi-image
replies also stacked vertically with heavy per-image disclosure chrome.

**Decision:** dual-channel tool execution populates a Turn-scoped
`TurnProjection.evidenceLedger` (`contracts/conversation_sync_v3.yaml`:
`sources[]` with `S1..`, `media[]` with `M1..`) before the model streams prose.
`frontend/src/rich-response/evidence-presenter.ts` projects `[S#]` handles into
streaming numbered superscript citation chips (backed by native `<dialog>`
excerpt previews with zero remote favicon/preview fetches), renders a Turn-level
Sources section whose header trigger opens a native right-docked `createDrawer`
Sources panel and whose horizontally scrolling source cards show the domain
monogram, domain and title (card click opens the same excerpt preview), and renders inline
`![[M1,M2]]`, unembedded Turn media, `image_gallery` blocks, and multi-image
Markdown paragraphs (`p.md-image-only[data-image-count]`) as responsive
side-by-side grids or horizontal snap strips with shared Lightbox zoom.
Each media component owns image sizing and borders on desktop and mobile.
Single Turn images fit their frame without cropping. Media Studio owns result
metadata; batch slots own their loading state and retry control.
Turn media hidden until load must not depend on viewport intersection. Published
assets expose a download link while loading and on failure, independent of decode.

The text renderer cancels pending citation and media mounts when replay
withdraws evidence or replaces the answer. Retiring the block closes its
source preview or drawer even if the reply never loaded a rich card.

**Alternatives rejected:** forcing the model to emit JSON citations or HTML
layouts wastes frontier output tokens and pollutes subsequent turns; fetching
remote third-party favicons leaks reading activity and fails offline/intranet
deployments; deriving inline citations solely from `toolRounds[].results` breaks
when lazy history projection strips large tool payloads.

## Projection and DOM rules

- Edit behavior in `frontend/src/`; never patch `app-runtime.js`,
  `static/styles.css` or any `*.generated.ts` by hand.
- A retained runtime section may only inject ambient dependencies; it may not
  own new domain state or publish a private owner onto `window`.
- DOM identity follows Turn/attempt/tool identity, not array position.
- Teardown removes listeners, observers and timers; a disposed surface cannot
  write to a newer conversation.
- Accessibility: focus order, disclosure semantics, keyboard activation and
  screen-reader labels are part of the contract, not a visual afterthought.
- Localization: user-visible copy comes from the i18n catalog; a layout must
  tolerate the longest supported translation.

## Continuous history reading

The reader mounts history from scroll demand, not from a fixed Turn count.
While less than 1.5 viewports (plus recent travel, capped at four) of rendered
content remain ahead, the surface mounts the next estimated range, re-measures
once, and stays within one paging batch per frame. A gesture toward earlier
content requests the next remote page while less than twelve viewports of
loaded content remain above.

Only content entirely beyond three viewports is retired, and only with growth
or when content extends a viewport past that. Passes without reader demand only
retire; they never mount or fetch. A tail window retired by residency keeps its
start across later renders. Explicit paging (`showEarlier`, `showLater`,
`revealTurn`, latest) keeps whole-range semantics.

<a id="geometric-residency"></a>
### Geometric residency

Residency is position-based, not a fixed count. A disposed surface remembers
its retired main-lane range (first/last Turn id, bounded cache) so a revisit
with the same newest Turn mounts that range instead of mounting and retiring
the whole budget. A different newest Turn or a range that no longer reaches the
prefetch distance falls back to the budget. Residency never retires content
within the prefetch distance; growth stops instead.

Without layout (no attached viewport or zero-size boxes) scroll demand is
inert. Programmatic scroll correction is used only when the browser did not
move the viewport or left the reader more than half a viewport away.

## Navigation and composer

Opening a conversation, following a Turn link, or restoring a branch keeps the
authoritative graph and the selected Turn. A navigation operation owns its
request identity; a refused navigation names the reason and does not mutate the
local graph. The composer sends only through the conversation command owner;
it does not write a local pending message that the server never accepted.

## Vetoed answers have one owner

A vetoed/refused answer is rendered from the canonical refusal event. The
renderer does not invent a second error message, retry the model, or hide the
refusal behind a generic failure. The refusal's code, scope and recovery hint
come from the owning server contract.

## Verification

```sh
npm run check:frontend
npm run test:unit -- frontend/src/conversation
npm run typecheck:modules
```

Browser/visual changes also run the relevant browser harness under the owning crate's test suite and
the visual gate. A change to a generated runtime section or stylesheet runs the
matching `npm run check:runtime` / `check:styles` before the browser gate.
