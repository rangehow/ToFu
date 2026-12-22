# Tofu design system

Status: **100% design-system token purity landed** (token layer + full component
catalog + strict style gate with **0** legacy allowlist entries and **0**
frozen `legacyTokenSha256` exemptions). This document is the authority
for the design-token contract and the shared-control catalog; the living
preview is designs/ui-gallery/ (retired to git history).

## Why this exists

The pre-system frontend grew 2,506 hand-written margins/paddings with no
spacing scale, ~15 independent button implementations (`myday-add-btn`,
`opt-btn`, `orch-btn`, `paper-upload-btn`, …), and 2,736 hard-coded hex
colors bypassing the theme tokens. Every new project on the Tofu base
re-inherited that vacuum: misaligned elements and one-off ugly controls.
The design system removes the vacuum instead of policing taste:

- **Tokens** (`00-design-tokens.css`) make spacing/typography/geometry a
  fixed vocabulary — misalignment becomes unrepresentable.
- **The UI kit** (`30-ui-kit.css` + `frontend/src/ui/`) provides one
  implementation per control, consumed through factories.
  Native folds use `createDisclosureSummary` in DOM code (license details)
  or `<summary class="ui-disclosure">` in markup (blocked downloads).
  The shared chevron follows the native open state.
- **The gallery** (designs/ui-gallery/ (retired to git history)) makes every control inspectable in
  all three themes at desktop and mobile widths, with structural and
  contrast proofs (`verify`, `capture`).

## Architecture

```
00-design-tokens.css   vocabulary: space/type/color/geometry/motion/z
30-ui-kit.css          controls, tokens only, .ui-* classes, zero [data-theme]
frontend/src/ui/       TS factories — the ONLY app-facing entry (index.ts)
designs/ui-gallery/    kitchen-sink page + capture/verify scripts + previews
```

Composed FIRST/LAST in `frontend/src/styles/application/manifest.json`;
both ship inside `static/styles.css` like every other section.

## Token contract

Token names are a stable contract: add freely, **never rename or remove**.
New feature CSS consumes tokens only — no raw hex colors, no raw px
margins/paddings (gate: phase 3).

| Scale | Tokens | Notes |
|---|---|---|
| Spacing | `--space-0`…`--space-16` (4px base) | margins/padding/gaps; theme-invariant |
| Font size | `--font-size-xs`…`--font-size-4xl` | consolidated from the legacy 9–16px half-step sprawl; `--font-size-base` (15px) is the conversation prose step only |
| Leading/weight | `--leading-*`, `--weight-*` | tight/title/body; regular→bold |
| Conversation measure | `--conversation-reading-measure` = 800px | Shared `--msg-measure` authority for prose, composer and rails, inside the 700–800px reading contract. The context track is reserved per conversation once any of its Turns shows a rail. With a pinned project sidebar visible, the capped reading grid, composer, welcome stack and scroll control anchor beside the sidebar (surplus stays to the right, never stretching the measure); a collapsed sidebar, drawer/mobile widths and non-chat workspaces keep the centered column. The composer keeps its left-edge lock on the same grant. |
| Conversation process | `--conversation-process-*`, `--conversation-flow-gap`, `--conversation-prose-gap`, `--conversation-leading-*` | 15px prose (1.65), 14px tables, 13px rows and evidence, 12px metadata. A grouped reply's calls sit in one tool-panel paper card: one 28px row per call with its tool glyph, a one-line intent in secondary ink and one outcome at a shared end column (quiet telemetry, a bare check for routine success, a chip only for an exception); folds, anchors and carets on hover/focus; no duplicate header identity in any state; every round's reasoning merges into one disclosure in the same activity card: the reasoning and tool headers share full-width rows, glyph tiles and trailing chevrons, and expand independently. Native evidence controls retain keyboard/touch behavior. |
| Tool rows | `--tool-row-intent-ink(-live)`, `--tool-row-meta-ink`, `--tool-row-ok-ink`, `--tool-row-glyph-ink(-live/-attention)` | The one role vocabulary for every tool family's call row, aliased onto the palette per theme. `23-reading-tool-summary.css` draws every row from it; the panel adds only the card. Accent = liveness on the glyph; telemetry and routine outcomes share the meta ink. Retune tool rows here, never per family or per theme selector. |
| Control height | `--control-h-sm/md/lg` = 28/34/42 | one height ramp → rows align by construction |
| Motion | `--motion-fast/base/slow`, `--ease-*` | collapses to 0.01s under reduced-motion |
| Z-index | `--z-dropdown`…`--z-tooltip` | new code only; native `<dialog>` needs none |
| Color (legacy, kept) | `--bg-*`, `--text-*`, `--border*`, `--accent*`, `--radius*`, `--shadow`, `--error-*` | defined per theme in 01/10/11 files |
| Feedback (new) | `--success-*`, `--warning-*`, `--info-*` (`-text/-bg/-border`) | text ≥4.5:1 on primary/secondary surfaces; Inspector browser proof includes tinted evidence |
| Chrome | `--backdrop`, `--focus-ring`, `--font-ui`, `--text-on-accent` | per-theme values |
| Code typeface | `--font-mono` | shared monospace stack for source and tool evidence |
| Status chip | `--chip-{ok,warn,err,info,neutral}-{color,bg,border}` | per-theme blocks (01 dark / 10 light / 11 tofu); skins every status pill (`.ptool-badge-*`, `.sw-card-role`, `.sw-note-reason-*`). Class names are stable aliases; re-skin = retune 15 values/theme. Tofu unifies on the kinako/azuki casts (the old one-off khaki override in 18 was removed). |

Problem: light feedback inks cleared the primary canvas but missed AA on secondary/tinted evidence. Decision: darken the existing three text roles; retain fills/borders. Rejected: feature-specific raw syntax paints or lowering the 4.5:1 floor. Inspector contrast is verified on actual browser backgrounds.

Theme values live in per-theme blocks at the bottom of
`00-design-tokens.css`. Geometry (spacing/type/control heights) is
theme-INVARIANT by design; the tofu theme's distinct body typeface may
shift text-flow container heights and text-bearing control widths by ±1px —
asserted scope of that exception: `verify` check #2.

The warm dark palette (V5, 2026-10-27) replaces the dark violet/green accents
with charcoal `#24221f`, cream `#f0e7d8`, warm secondary `#b9ae9c` and coral
error `#e4a193`. Tofu's coral error text is `#9E4838`: the previous `#B05B48`
measured 4.21:1 on the paper receipt canvas, below the shared 4.5:1 text floor.
The deeper ink retains the existing error fill and border roles. Light/paper palettes remain independent. The V5 sizing (18px
rows, two-line 64px headers, 960px measure) is superseded by compact action
reading. `23-reading-tool-summary.css` owns the shared one-line action row
and the reasoning fold; existing specialized sheets own evidence bodies.
`ui/tool-summary.ts` uses the shared identity projection to keep the full
intent and exact tool target in the native intent's tooltip, including lazy
hydration, without inserting a duplicate header line;
`ui/round-outline.ts` owns only reader expansion/search over the immutable
ordered projection. Rationale is in
[RENDER_CONTRACT.md](RENDER_CONTRACT.md#compact-action-reading-2026-10-27).

### Conversation typography

Problem: chat content selected unrelated type sizes and font stacks; task
items competed with prose, and headings jumped directly to 28px.
Decision: `--conversation-font-size-*` in `00-design-tokens.css` is the shared
CSS interface. Reading owners and checklist/wait cards consume semantic roles:
body 16px, operational content 13px, metadata 12px, captions 11px, tables 14px,
and h1/h2/h3–h6 22/18/16px. Use `--font-ui` for natural language and
`--font-mono` for code; theme changes select the face, not the size hierarchy.
Task states use regular/semibold weights, glyphs and strike-through without
increasing size. Text inherits the task row's font and wraps long paths.
Alternatives rejected: isolated task overrides leave the next card inconsistent;
a blanket font reduction loses the distinction between answers and process.

### Ghost tokens (discovered in the wild, deliberate decisions)

- `--success-color`, `--text-muted`, `--text-quaternary`: used with
  fallbacks, never defined — left untouched (fallbacks keep winning).
- `--success-border`: used WITHOUT fallback by `.branch-approve-btn`
  (silently broken since introduction). Now defined by the token layer;
  the button finally renders its designed intent, mirroring
  `.branch-reject-btn`'s `--error-border` usage. This is the single
  deliberate legacy-visual change of the spike.
- `--text-on-accent`: centralized as `#fff` (identical to every existing
  ghost fallback → zero visual change). Remaining legacy debt is the LIGHT
  accent (pre-existing primary-button paint, reported as WARN by
  `capture`); deepening it changes shipped product surfaces and needs a
  product call, not a spike call. Tofu no longer owes this: its accent was
  deepened to `#8F5126` on 2026-10-20, which also fixed accent-as-text
  (4.35:1 → 5.5:1 on the ground) and puts white labels at 6.2:1.

## Component catalog

Application code uses ONLY the factories in `frontend/src/ui/index.ts`;
it never hand-writes `ui-*` class strings. (Static design prototypes under
designs/ (retired to git history) may write markup directly — they are the kit's documentation,
not application code.)

`createButton(options, ownerDocument?)` and the existing menu-row primitive `createMenuItem(entry, ownerDocument?)` default to the browser document; independent list popups reuse menu-row controls without creating a second control family.
Mounted surfaces pass their container's `ownerDocument` so controls remain in
that DOM realm (including embedded views and isolated test documents); styling
and native keyboard behavior are identical.

Shared buttons honor native `hidden`: author display rules must not restore
invisible retry/reload actions to layout or the keyboard focus order.
| Control | Markup / factory | Status |
|---|---|---|
| Layout: stack / row / grid / toolbar | `.ui-stack` `.ui-row` `.ui-grid` `.ui-toolbar` (+`--tight/--loose/--between/--wrap`) | ✅ |
| Button | `createButton` — primary/secondary/ghost/danger × sm/md/lg | ✅ |
| Icon button | `createIconButton` — aria-label required; `pressed` exposes an on/off toggle through `aria-pressed` | ✅ |
| Field (label+hint+error) | `createField`, `setFieldError`; `size: 'sm'` is the compact inline row (label beside a `--control-h-sm` control, hint/error below) | ✅ |
| Text input / textarea | `.ui-input` | ✅ |
| Select | `.ui-select` wrapping native `<select>` | ✅ |
| Dialog | `createDialog` on native `<dialog>` (focus trap, Esc, backdrop from the platform); `open()` mounts a detached dialog on `<body>` until it closes | ✅ |
| Drawer | `createDrawer` — right-docked `<dialog>` variant | ✅ |
| Card / badge | `.ui-card`, `.ui-badge` (+feedback variants) | ✅ |
| Checkbox / radio / switch | `createChoice` on native inputs | ✅ |
| Tabs | `createTabs` — roving tabindex, arrows/Home/End, automatic activation | ✅ |
| Dropdown menu | `createDropdown` — menu semantics, full keyboard map, outside-click | ✅ |
| Tooltip | `.ui-tooltip-anchor[data-tooltip]` — CSS-only, hover + focus-within | ✅ |
| Toast | `toast(...)` — bounded aria-live region (max 4), auto-dismiss | ✅ |
| Alert | `createAlert` — 4 feedback variants, dismissible | ✅ |
| Table | `.ui-table` (+`__cell--num`) — presentational markup | ✅ |
| Spinner / skeleton | `createSpinner`, `createSkeleton` | ✅ |
| Progress | `createProgress` — determinate + indeterminate | ✅ |
| Divider | `hr.ui-divider` / `--vertical` — margin:0, parent stack owns spacing | ✅ |
| Empty state | `createEmptyState` — icon/title/description/action | ✅ |

Tabs preserve native `hidden` even when a panel uses a layout primitive such
as `.ui-stack`; inactive panels leave layout and keyboard navigation. Tab labels
retain one line in their existing horizontal scrolling container on narrow screens.
The strip stays inside its dialog or split-pane bounds; keyboard and pointer
scrolling reveal off-screen labels without scrolling the whole dialog.

### Native dialog backdrop ownership

Problem: modal and drawer factories duplicated the same gesture logic.
Decision: the kit's internal `dialog-backdrop.ts` binds one implementation to
each native dialog. Dismissal requires press and release outside the current
box; selecting text across its edge, an unpaired click, or a release on its
border keeps it open. Gesture state stays local to each element, and an inside
press needs no layout read on release. The factories retain their own close
callbacks and promise-settlement ordering. Sharing their whole lifecycle was
rejected because dialog actions and drawer dismissal have distinct results.
`dialog.test.ts` covers both controls, changing geometry and independent mounts.

### Project workbench dialog appearance

`createDialog({ appearance: 'project', ... })` is the opt-in native project
shell. `--project-*` tokens supply the ink frame, paper/header surfaces and gold
accent in Tofu; dark/light retain their palettes. Geometry is theme-invariant.
The kit owns descendant field/button treatment; feature CSS owns only layout.
Default dialogs and Settings chrome are unaffected. Native focus trapping,
Escape and backdrop dismissal remain the only modal behavior owner.

Problem: a generic cold/hairline dialog did not match the established CO-PILOT
workbench. Decision: extend the existing factory/kit with semantic tokens.
Rejected: adding legacy `.modal` classes or feature-level `.ui-*` overrides
would duplicate chrome authority and couple native dialogs to legacy skins.

An open native `<dialog>` owns Escape. Problem: the document-level shell
shortcuts (`application-shell/interactions/shortcuts.ts`) closed the Settings
overlay underneath and `preventDefault()`ed the keydown, which cancels the
dialog's platform close request and strands it on screen. Decision: the shell
handles no Escape while any `dialog[open]` exists; every dialog owner opens
with `showModal()`, so an open dialog is always the topmost layer. Rejected:
stopping propagation inside each dialog misses keydowns targeted at `<body>`
(Chromium's modal focus cycle can land there) and must be repeated by every
dialog owner.

### Settings status colors

Settings status colors follow the Settings surface. Problem: Settings retains
its paper background in dark chat, but inherited dark-page success, warning and
information colors could fall below 4.5:1 there (the Database Running badge was
2.06:1). Decision: `styles/settings/00-status-colors.css` binds the shared status
roles to existing Settings ink, paper, gold and danger tokens at `.settings-panel`.
Success and information use quiet ink; warnings and failures keep distinct
accent treatment. This also covers OAuth feedback and field errors. Alternatives
rejected: per-badge color overrides would repeat the same surface mismatch;
changing the global dark palette would alter chat to repair a local surface.
The Database browser contract measures all four status roles across all themes
and retains its actual text, keyboard and narrow-layout checks. Database's
required-index badge also pairs Settings ink with Settings paper; inheriting a
dark chat background behind that ink had produced 1.15:1 contrast.

### Settings density and copy

Problem: Settings accumulated explanation instead of controls. Everyday
switches folded into disclosures left General mostly blank, while other tabs
repeated one sentence as description, hint and empty state, narrated
implementation details, and drew diagrams that controlled nothing.
Decision: every tab passes the same audit (designs/ui-gallery/ (retired to git history)
and its checklist): everyday controls on the first screen, at most one short
hint per control, no implementation narration or decoration, one visual
vocabulary, one language per locale. Disclosures hold only rarely used or
bulky groups. Alternatives rejected: a character budget enforced by a test
(an arbitrary threshold that cannot judge redundancy) and per-tab restyling
without a shared checklist, which is how the tabs drifted apart.

### Adding a control

Three artifacts land together, or the control does not ship:

1. Factory in `frontend/src/ui/` (one module per family, native elements
   first — add TS only for what the platform lacks).
2. Styles in `30-ui-kit.css` (tokens only; no `[data-theme]` selectors;
   `.ui-*` scoped).
3. Gallery entry in designs/ui-gallery/index.html (retired to git history), then regenerate
   `previews/` and run `verify`.

## Usage rules for feature CSS

- New feature CSS consumes tokens for ALL color/spacing/type values.
- Feature CSS must not restyle `.ui-*` classes; extend the kit instead.
- Ghost tokens must not be introduced: a `var(--name)` without a fallback
  that is defined nowhere is a latent bug (see `.branch-approve-btn`).

## Style gate and budgets

`npm run check:styles` = composed-sheet sync check + `scripts/check_style_tokens.mjs`:

- Every CSS file NOT on the script's explicit legacy allowlist is gated:
  PostCSS parses declarations: no hex colors, no `rgba()/hsla()` paints, no raw px in
  margin/padding/gap/inset properties (0 exempt, including signed/fractional and logical values), and `30-ui-kit.css`
  additionally bans `[data-theme]` selectors (themes adapt via tokens).
  `00-design-tokens.css` is exempt from the color rules — defining colors
  is its job. A newly added file is gated automatically; the allowlist
  only shrinks.
- A byte-moved legacy owner may declare `legacyTokenSha256` in the ordered
  style manifest. Only identical bytes keep their old declarations; any edit
  returns the owner to strict tokens. Do not refresh a digest to admit new raw
  values. Migrate the edited owner and remove its digest. This replaces an
  open-ended giant-file exemption with closed copies; generated CSS is excluded.
- Budgets: `static/styles.css` ≤ 1,500,000 B (minified critical CSS via
  `esbuild` in `scripts/compose_frontend_styles.mjs`; settings styles are
  lazy-loaded as a Vite chunk via `frontend/src/styles/settings/settings.generated.css`).

## Phase-4 token sweep (landed)

A value-identical codemod normalized the legacy sheets in one pass:

| Substitution | Count | Identity guarantee |
|---|---|---|
| standalone scale-step px in margin/padding/gap/inset → `var(--space-N)` | 2,293 | tokens are theme-invariant, same px |
| whole-value scale px in `font-size` → `var(--font-size-*)` | 1,156 | same px |
| exact hex == token inside the matching `[data-theme]` block → `var(--token)` | 29 | same value in that scope; unthemed rules untouched (per-theme vars differ) |

Evidence (designs/ui-gallery/migration/ (retired to git history)): welcome + settings surfaces in
all three themes screenshotted before/after; pixel drift ≤0.01% on 5/6
surfaces and 0.33% on settings-tofu, which equals that surface's
dynamic-content noise floor measured by an identical-code control run
(0.34%) — i.e. zero codemod-induced drift.

Residual long tail (tracked debt, shrinks via the gate going forward):
~3,486 off-scale spacing values (10/14/6/2px…), ~470 off-ramp font sizes
(9–12.5px half-steps), ~1,199 themed one-off hex colors (largely the tofu
theme's warm palette extensions), ~1,139 unthemed hex colors. These need
per-component design decisions — snap-to-scale changes pixels — so they
land through normal feature work with gallery review, not blind codemods.

## Migration policy

New code is held to the token gate; legacy files are allow-listed and the
allow-list only shrinks. The value-identical sweep above is done. Control-
level replacement of legacy markup (each `*-btn` family, settings forms,
legacy modals → ui-kit factories) continues per component with gallery
review: when touching a feature, migrate its controls to
`frontend/src/ui/` factories in the same change.

## Agent-driven development ("一句话起项目")

The installed `tofu-design-system` skill package (owner-installed like the
other retired `.agents/skills` development guides) routes any "build me a new
project/page" request (翻译项目、企业项目、new feature UI) into this
workflow, so an agent lands on the kit instead of a blank stylesheet:

1. Clone designs/ui-gallery/scaffold.html (retired to git history) (app shell built only from the
   kit; rebrand = retune token values, zero markup change).
2. Controls come from `frontend/src/ui/` factories exclusively; new shared
   controls land as factory + `30-ui-kit.css` + gallery entry together.
3. Feature CSS is tokens-only; `npm run check:styles` (token gate + size
   budgets) is the definition of done.
4. "Not ugly" is machine-checkable: `verify` (structural/behavioral) +
   `capture` (three-theme screenshots + WCAG contrast). The agent posts
   `previews/*.png` for user review instead of claiming quality.

New-project checklist: scaffold cloned □ factories only □ no raw hex/px □
gallery updated □ verify+capture green □ screenshots posted.

## Conversation reading grammar

**Problem:** a flat list of equally styled prose and disclosures makes a mixed
chronology read like logs. Uniform spacing alone cannot distinguish the user's
brief, the assistant's work, and its eventual answer. A separate card for every
operation creates the opposite problem: too many competing boundaries.

**Decision:** compose each Turn as an editorial reading sequence. Human input is
a compact, right-aligned note; assistant identity is a small accent mark and
byline. Authored narration stays open on the page. A reply's calls share one
rounded paper card under its tool-panel header (`23-reading-tool-panel.css`);
without calls, consecutive operational leaves form one quiet run. Narration,
deliverables and the current page/window boundary interrupt that run. The `RoundOutline` derives start/middle/end/single decoration from the
mounted sequence without regrouping, reparenting or creating disclosures. Its
small map is replaced on each bounded projection. Accepted WorkUnits keep their
own delivery surface, as do artifacts and other durable content.

`23-turn-reading-system.css` owns these boundaries. The shared process slot,
label column, type scale and evidence inset live in `23-reading-process.css`
and `23-reading-execution.css`. Tool identity is leading; disclosure is trailing.
That trailing caret is a pseudo-element of the disclosure ROW, never inline text
inside the wrapping label: a label-suffix caret is ordinary inline content, so a
full last line pushes it alone onto the next line. As a row-level flex item it is
atomic — it cannot wrap, and multi-line labels keep one caret at the row's end.
Reasoning, search/read results, context, checklists, programs and fallback tools
use the same row rhythm. Code/output controls remain independent, with selectable
intent. The program summary keeps recorded activity, counts and semantic receipts;
arbitrary return-value previews live in expanded evidence. Failure/attention
receipts remain visible. Routine success is quiet; pending actions retain their
own controls and status.

Tofu is a **paper room**: a warm washi ground (`--bg-primary #F7F1E6`,
`--bg-secondary #F1EADC`) with near-neutral paper sheets (`#FFFEFA`) stepped up
on top, warm ink, and one roasted-caramel accent (`--accent #8F5126`). Warmth
lives in hue, not in chroma; saturation is reserved for the two filled marks
(New Chat's plus, the Send button). **Problem:** the palette had drifted to a
cool grey-white canvas statistically indistinguishable from the light theme
(#F8FAFC vs #f4f2ed), so Tofu read as "light with an orange accent"; an earlier
iteration had over-corrected into a beige canvas plus a yellow gradient CTA. The
first warm pass then over-corrected a second time: every surface sat at OKLCH
C 0.024–0.043 with the hue pinned at 85–88°, so the whole viewport was one cream
field with no neutral anywhere — reported as "too warm and uncomfortable", which
is the eye finding no resting point rather than a hue complaint. It also put a
full-viewport gradient (top-left highlight → caramel falloff) under every pixel,
and left `--text-tertiary #9A8F79` at 2.78:1 on the ground. **Decision:** warm
in HUE at low chroma — ground C 0.016, panels ≤0.020, sheets near-neutral (C
0.005) so exactly one surface is clean; the ground is FLAT (no ambient ramp);
sheets step up in L by ~0.04 over the ground; and every ink role clears AA
(`--text-tertiary #7F7360` 4.1:1, `--accent #8F5126` 5.5:1 text / 6.2:1 with a
white label). Depth is ONE hairline plus a soft warm shadow — never per-side
bevels. **Rejected:** a saturated yellow CTA (competes with the conversation), a
uniform ivory wash (no hierarchy), an ambient full-screen gradient (low-frequency
luminance ramp reads as unevenly lit and leaves no flat field), a cream-on-cream
ramp at high chroma (the stained-screen effect above), and embossed 2px bevels on
popovers (read as a foreign plastic object inside an editorial UI).

One chip family owns every composer control (`.preset-toggle`,
`.submenu-trigger`, `.search-mode-toggle`): 32px tall, 10px radius, transparent
at rest, caramel wash on hover, paper fill when open, no offset shadow. The
model selector is a *field* (paper fill + hairline, brand hue confined to its
12px glyph); the rest are *actions*. Menus and the model picker share one
floating sheet: 14px radius, one hairline, layered warm shadow, 10px rows, and
a single-select state of caramel wash plus a 2px left spine — the same grammar as
a selected conversation row. Capability toggles are independent and often on
together, so an "on" toggle keeps the wash and its filled seal but no spine,
consecutive toggle rows sit one `--space-1` apart, and every toggle shares the
theme's on-state (no per-capability hue). **Rejected:** flush toggle rows with
spines (concurrent rows fused into one slab whose stacked spines read as a curly
bracket) and dropping the wash ("on" would show only at the row's far edge).
New Chat is a paper slip with a leading filled caramel plus; the label stays left-aligned and keyboard focus stays visible.
Message actions retain their icon shelf, localized accessible names and native
tooltips; Review keeps its visible label when present on turns with recorded
acceptance-review state/criteria (ordinary assistant turns omit it to keep
everyday chat uncluttered). Shared controls remain keyboard and
touch accessible.

The assistant byline, narration, process labels, localized **Answer** title and
answer text share `--conversation-reading-inset`; the avatar occupies the gutter
instead of shifting a separate grid column. For at least three direct Markdown
headings the answer toolbar carries a bounded **On this page** menu (at most 32
headings). When a rich card loads, the menu follows the prose sections on both
sides of the card. Card titles and headings inside quotes stay out of the menu.
Up and Down open the outline at either end and move between entries.
Home and End jump to the first and last entries while the outline is open.
Escape closes it and returns focus to the summary. Activating an entry
focuses the current heading and replay retains menu focus.
The first answer heading is 28px on desktop / 22px on phones, with 16px prose.
The Answer title identifies settled authored content and never declares success.
During generation every content block keeps the narration treatment,
regardless of translation progress. Only authoritative Turn settlement enables
the answer title, hierarchy and bilingual disclosure.

**Grouped reply card (2026-10-31) & Execution Sheet redesign (2026-12-22).** Problem (owner report): tool lists accumulated uneven row styling across tool families (`read_file` with `reads`/`paths` fell back to bare `"Read file"` with no parameters and a generic wrench icon, `COMPACTED L1` sat ahead of the title, multi-line batch URLs broke row alignment, read-only exploration bursts fragmented the card, and all tool calls shared one flat chrome with no quick category/error filtering). Decision: keep the non-reparenting sibling keyed-block sheet (`23-reading-tool-panel.css`, `23-reading-tool-summary.css`, `--tool-row-*` / `--tool-cat-*` tokens in `00-design-tokens.css`) and elevate it into an interactive Execution Sheet:
- A tinted sheet header (`--tool-row-sheet-header`) with status-aware glyph tile (wrench while running, check when settled, alert on errors) and interactive category/error filter chips (`读取 / 命令 / 编辑 / 其他 / 错误`) implemented via pure CSS sibling selectors over `data-tool-bucket` / `data-action-state` with zero DOM reparenting.
- Every tool row aligns on one 20px category-tinted icon micro-tile (`read`, `search`, `edit`, `run`, `web`, `agent`), structured verb + muted directory + crisp filename + subtle `Lstart-end` range pill (`tool-row-presentation.ts`, `tool-summary.ts`), inset hairline row dividers, a trailing metadata lane (`COMPACTED` tonal chip + quiet hover controls), and a single right-aligned outcome + disclosure caret column. Active and failed rows carry a 3px left-edge status accent rail clipped smoothly to the card corners.
- Parallel read-only bursts of 3+ consecutive settled calls inside one model round fold seamlessly inside the same continuous sheet (`RoundOutline`), surfacing target previews while keeping 1–2 call steps directly visible; active filters unfold matching calls automatically.
- `packages/tofu-tasks/src/tool_display/start.rs` and `tool-header-presentation.ts` unify `read_file` (`path`, `paths`, `reads`, `start_line`/`offset`/`end_line`/`limit`) and `search_tools` (`describe`/`names`/`query`) formatting for both fresh and historical transcripts.
Alternatives rejected: a wrapper element around tool blocks (reparents live leaves during streaming/windowing); heavy multi-line per-call boxes (re-fragments long tool lists); folding 2-call pairs (created extra fold rows in screenshot feedback).

**Calm tool rows (2026-11-01).** Problem (owner report): the rows still
repeated themselves in the accent. A running step printed its exact identity
("run_command cd /mnt/…") in caramel beside an intent that already said what
ran, and every routine call carried a tinted mono pill ("31 tok", "1 result")
whose Tofu info cast was the same `#7A441F` as the warning chip, so telemetry
read like a warning. Control was diffuse: one command status was skinned by
six stylesheets, and the panel re-pilled what the shared summary flattened.
Decision: the accent marks liveness only, on a running step's glyph. Telemetry,
counts and status words are metadata in one quiet ink at text contrast, in the
UI face with tabular numerals; a routine success is a bare check. Chip chrome
is reserved for failures, warnings, skips and refusals, so a chip always means
"look here". The 2026-11-11 owner follow-up removed the remaining header
identity element entirely: the native intent tooltip and evidence retain exact
identity without another line on open or failed steps.
`23-reading-tool-summary.css` owns this outcome grammar for every
family, `23-reading-tool-panel.css` only the card and glyph column, and both
read the `--tool-row-*` roles in `00-design-tokens.css`. Alternatives
rejected: recolouring the panel's pills (keeps a chip on every row, so a chip
stops meaning anything); retuning `--chip-info-*` (also skins swarm roles and
notes outside tool rows); dropping telemetry (token cost is evidence readers
use); dimming metadata to `--text-tertiary` (3.4–4.0:1 on the light and Tofu
panels, below text contrast). Spec: the owning crate's test suite
(three themes, 1180/390px, including a one-token retune).

**Command labels (2026-11-12).** Problem (owner report): a command call
without a `description` shows its command as the intent, and rows opening with
the same `cd /mnt/…` were cut at different points, because word wrapping ended
the clamped line at the first space or hyphen that fit, while the shared prefix
hid what each command did. Decision: the label is the first line after any
leading `cd <dir>` setup and breaks anywhere, so it fills the row; the command
pane keeps the exact text. Alternatives rejected: requiring `description` (the
owner keeps it optional so headless calls never fail on it); skipping only a
`cd` into the project root (the presenter does not know the root, and any
leading `cd` is setup). Spec:
the owning crate's test suite.

The context rail uses the same paper/ink palette and readable 12px facts,
with one section anatomy for every fact (2026-11-01 owner report: each piece
of the rail was styled on its own). The identity line carries the
brand mark, the model in primary ink and effort as the rail's one accent pill;
run modes are neutral pills. Every other section is a heading (an uppercase
tertiary label, a count pill and, at its end, the disclosure) above its facts:
tools as quiet chips with their registry glyph (MCP chips show the server
beside a plug glyph, the full label in the tooltip), workspace roots as
monospace fact lines with folder or lock glyphs, each ending with its branch
after a colon (`tofu:main`), and the
checklist as a thin progress bar, its live edge in primary ink, then the rest
of the plan in order (completed items fade, blocked ones stay in the error
ink). Sections are separated by whitespace, not rules; the background-agents
section joins the same heading voice and lists each agent the way the
checklist lists items: a state glyph in the tool rows' outcome inks, what the
agent does in at most two lines (primary ink while live), then its state word,
round count and quiet monospace ID. All values come from the rail's
`--tctx-*` vocabulary in `23-reading-context-rail.css`, built on the shared
tokens. The disclosure stays at the heading while entries expand below it.
A branch is written after its root, `root:branch`, in the root's own line
(2026-11-01 owner follow-up: a branch line with its own glyph under the roots
spent a line and a glyph on a fact of the root above it). Capture records each
root's own branch; snapshots recorded before that collapsed roots on one
branch into the first root, which alone shows it. A turn without roots shows
no branch. Each name is one line-breaking unit: a pair too long for its line
breaks only after the colon (`your-username/tofu:` over
`eval/opencode-glm53-tb21`), and a name wraps inside itself only when it
alone is wider than the line; the root keeps a column for its colon, so the
colon never starts a line. **Alternatives rejected:** branch lines closing the
workspace list (the previous form); a separate Branch section (split one
workspace fact in two); a branch pill beside the path (a second chip style
inside a fact line); a branch-only Workspace section for root-less turns (their
branch is the live fallback or an inactive project's saved path, never a
workspace the turn ran in); `<wbr>` after the colon in one text run (every
hyphen in a branch is also a break, so 1100-1160px panes showed
`eval/opencode-` over `glm53-tb21`); only the branch as a unit (a root that
exactly fills a line pushed the colon to the start of the next).
Four initial tool chips and three paths form the preview; all remaining facts
are reachable by click or keyboard. The rail remains out of message flow;
its card is sticky within its round's track, never taller than the pane,
and scrolls within itself when its facts outgrow the pane.
Populated rail hosts sit above later transparent Turn boxes so real pointer
clicks reach the controls. The compact context line remains available when
the pane cannot grant a rail track. Alternatives rejected: a boxed card per
rail competes with the prose it annotates; per-tool colours compete with
status semantics; hairlines between sections tripled the rail's lines without
adding structure.

Visual references reviewed: [Linear Agent](https://linear.app/docs/linear-agent)
for quiet activity and content hierarchy; [Cursor's agents workspace](https://cursor.com/blog/cursor-3)
for outcome emphasis and inspectable detail; [Raycast's redesign](https://www.raycast.com/blog/the-new-raycast)
for coherent control geometry and restrained surfaces. These inform Tofu's
composition, not its brand, content order or interaction authority.

**Alternatives considered:** regrouping all tools or reasoning loses causality;
a flat disclosure list lacks hierarchy; independent cards fragment the stream;
a permanent second column reduces prose width and fails on phones. Adjacency
surfaces and an explicit answer destination preserve one responsive reading
column, stable leaves, reader choices and existing lazy owners. A floating
inspector preserves answer geometry without permanently reserving another
column. A brand-neutral palette was rejected because Tofu's warmth is a product
constraint. No duplicated
transcript, additional timers, transport or animation loop is introduced.

the owning crate's test suite mounts the real selector, Surface,
Markdown and tool presenters, then also places the same Surface in application
shell markup. It checks chronological boundaries, label alignment, actual-surface
contrast, 320/390px wrapping, native keyboard disclosure, replay focus and history
settlement in three themes. Shell captures verify layout only; live-app boot is
owned by the existing conversation-reading shell test. Reviewed images live in
designs/ui-gallery/previews/*.png (retired to git history).
the owning crate's test suite checks real pointer and keyboard
expansion, stationary controls, complete facts, pane containment and narrow-pane
fallback in three themes and both languages. Its live-shell case checks the
actual adaptive rail grant, prose width and composer left-edge alignment.
Grouped-turn-layout, intent-first
and program-surface suites own neighboring interaction and lifecycle contracts.

## Verification

- *python3 designs/ui-gallery/* (retired to git history) — structural checks (height
  ramp, theme-invariant geometry, 320px overflow, dialog/drawer focus trap
  and dismissal paths, tabs roving tabindex, dropdown keyboard map, toast
  region bounds, alert dismiss, progress, tooltip reveal, field error
  wiring, focus ring, token contract resolution in all three themes).
  The gallery locally restores document scrolling on phones because application
  viewport containment clipped its long captures; the check verifies footer
  scrolling and actual footer pixels in the full-page PNG without changing
  production shell styles.
- *python3 designs/ui-gallery/* (retired to git history) — regenerates
  `previews/{desktop,mobile,dialog}-{tofu,dark,light}.png` +
  `contrast-report.json` (feedback text ≥4.5:1 gate; legacy on-accent
  cases WARN), and refreshes `previews/rich-components-*.png` and
  `previews/dynamic-*.png` by running the visual tests that render them.
- `npm run check:styles` — composed stylesheet stays in sync.
- `npm run typecheck` — factories type-check under the repo tsconfig.
- *python3 designs/ui-gallery/ <out>* (retired to git history) — screenshots and a
  copy inventory for every Settings tab, reviewed with the checklist in
  designs/ui-gallery/README.md (retired to git history) ("Settings audit").

**Test-rendered previews.** Problem: the rich-response and dynamic-surface
visual tests screenshotted straight into the tracked `previews/`, so every
suite run dirtied the checkout and unreviewed rendering drift was later swept
into unrelated commits. Decision: visual tests write screenshots only to their
`tmp_path`; `capture` is the one writer of the tracked copies, running those
tests under a temporary the test suite root and failing if a preview is missing or
produced twice. Alternatives rejected: an environment switch that lets tests
write `previews/` keeps a test as the writer of shipped files; copying images
by hand from the test suite's temporary directories has no stable, reviewable owner.

## Calm editorial chrome & three-theme parity

**Problem:** Across Tofu, Dark, and Light themes, the application had accumulated
four competing visual eras: Settings and Onboarding hardcoded light `--s-*`
tokens (blinding white cards in Dark mode) alongside legacy teal `#0c8a80`
toggles and SNES/3D-bevel Tofu overrides; the Topbar surfaced low-value ops
widgets (neon `OPTIMIZER` pill, sidebar bug icon) at primary hierarchy; empty
chats showed a duplicate `添加项目` control and dead
`上下文 — / 轮次 —/—` placeholders; Paper Reader's Dark mode kept an old
midnight-purple aurora palette while its Tofu landing mixed 3D tan buttons with
flat accent buttons; and visual iteration required booting the full backend.

**Decision:**
- Extend `00-design-tokens.css` with unified `--surface-*`, `--shadow-*`,
  theme-aware `--s-*`, and `--s-toggle-{track,thumb}` tokens across all three
  themes (preserving Tofu's warm washi paper `#F7F1E6`/`#FFFEFA` + `#8F5126`,
  deepening Light's `--accent` to `#4F46E5` for AA contrast, and grounding Dark
  in warm charcoal `#24221f`/`#1c1b18` + parchment `#d9c3a1`).
- Retire hardcoded light overrides, teal toggles, spinning purple Search glow,
  neo-brutalist comic bevels, SNES cartridge modal skins, and Paper Reader's
  midnight-purple / 3D-tan theme overrides so every surface inherits one flat
  editorial grammar.
- Keep `#netLatencyBadge` directly in `.topbar` so connection quality is visible
  without opening a menu; the debug toggle lives in the sidebar header. The
  Daily Optimizer badge, panel, and status popover were removed entirely.
- Auto-collapse idle `.conv-status-strip` via CSS `:has()` whenever
  `#projectBar[data-active="false"]` and `#turnNav[data-empty="true"]`, and
  hide `.paper-pdf-toolbar` automatically when `#paperPdfViewer > .paper-landing`
  is mounted.
- Add designs/ui-lab/ (retired to git history) (`index.html` + `audit`): a pure-static visual
  workbench that captures 30 scenes (chat desktop & 390px mobile, composer,
  topbar, settings, settings sub-panels including Local Deploy hardware/fit/state
  cards and `.btn-danger`, onboarding API form, context cards, paper reader,
  world empty, dialogs) across `tofu`, `dark`, `light`, and 390px mobile without
  booting the backend, producing screenshots plus machine-readable contrast,
  luminance, overflow, provenance, `app-runtime.js` byte size, and CSS-debt JSON.
- Eliminate all 83 `check_style_tokens.mjs` violations in
  `14-conversation-context.css`, retire 10 stylesheets from `LEGACY_ALLOWLIST`
  (28 → 18, including deleting dead 0-byte `settings/05-remote-devices.css`,
  retiring glossy 3D `.btn-danger` in `07-settings-providers-onboarding.css`,
  and migrating `settings/08-local-deploy.css` to full three-theme parity with
  `--s-done` / `--warning-*` / `--error-*` status pills), and migrate 18
  `legacyTokenSha256` application stylesheets (composer toolbar/capability/footer/
  controls/workflows, update log/steps, preview/file-change/project modals, tool
  row/search/terminal/command styles, tooltips) to strict design tokens (raising
  strictly gated CSS files to 141 and dropping unchanged legacy copies to 46).
- The new-chat shell centers the brand, composer and workspace shortcuts on
  one reading measure. The shortcuts carry only destination labels. Extension
  setup appears as a secondary action while the devices projection calls for it.
  Existing conversations dock the composer along the transcript measure.
- The Settings sidebar supplies labels and groups to a native section picker on
  narrow screens. The active panel controls selection in both views, including
  when a feature opens a specific Settings section directly.
- Deepen Tofu `--info-text` to `#335E7A` (5.45:1 AA on `--info-bg`), finish
  dark-mode parity across Settings sub-panels, `.stg-field` inputs/labels, and
  the Log Clean banner (retiring 48 lines of Tofu-only `.log-clean-*` overrides
  in `11-tofu-theme-foundation.css`).

**Alternatives rejected:** A full big-bang CSS rewrite breaks existing visual
contracts and drifts past the `1,500,000 B` stylesheet budget; keeping separate
per-theme override blocks in `11/12/13-tofu-theme-*.css` and
`04-paper-reader-themes.css` caused the multi-era drift in the first place;
keeping `.welcome-browser-install__action` as a primary accent fill created a
competing CTA below the Launchpad; removing `#debugToggle` from the DOM would
break keyboard and diagnostic flows; refreshing `legacyTokenSha256`
digests to hide raw hex colors would defeat the style-token ratchet.

## UI/UX & LLM-maintainability overhaul (2026-12-07)

**Problem:** Four compounding issues degraded both visual craft and LLM velocity:
1. Dark-mode contrast broke on cream-accent primary buttons (`color: #fff` on `#e6d6c3`, ~1.65:1), Settings capability/OAuth pills, and Memory/My-Day modals stuck on light cream `--tf-*` tokens (`lum 0.939` in dark theme).
2. Competing Tofu-theme overrides in `11`/`12`/`13-tofu-theme-*.css` silently defeated `39-shell-polish.css` (restoring Neo-Brutalist 3–4px ink frames, 6–10px offset shadows, and purple `.stream-phase` banners), while `static/styles.css` sat at 98.4% of its 1,500,000 B cap due to double-shipped deferred CSS (`33-project-coordination.css`, `34-working-facts.css`) and eagerly bundled Paper Reader CSS.
3. Power-user Agent Harness ergonomics lacked a unified Command Palette (`⌘K`), glanceable reasoning effort in the composer pill, live Settings tab filtering, and Escape/keyboard parity across dialogs and `[role="button"]` rows.
4. Visual regression tooling referenced retired Python scripts (`audit` / `ui_inspect`), and `lit-html` surfaces under `frontend/src/surfaces/` had no declarative adapter over `30-ui-kit.css`.

**Decision:**
- Fix dark-mode contrast and modal parity via shared semantic tokens (`--text-on-accent`, dark `--success-text`, `--project-frame-width: 1px`, calm editorial borders/shadows), confine model brand tints in `.preset-toggle` to `.ps-icon`, migrate 7 additional frozen-SHA stylesheets (`08-app-dialogs`, `08-timer-panels`, `09-tool-approval`, `09-guidance-question`, `10-light-chrome`, `14-memory-shell`, `14-memory-panel`) to strict tokens, and delete competing Tofu overrides plus dead `08-scheduler-panel.css` (`legacyTokenSha256`: 46 → 37).
- Move `00-design-tokens.css` to index 0 of `application/manifest.json` and move `33-project-coordination.css`, `34-working-facts.css`, and the 7 Paper Reader stylesheets into `deferredSections` statically imported by their lazy TS owners, reclaiming ~141 KB of critical startup CSS (`1,476 KB` → `1,335 KB`, 89.0% of budget).
- Add a lazy declarative `lit-html` Command Palette surface (`frontend/src/surfaces/command-palette/`, `⌘K`), live Settings sidebar filter (`features/settings/tab-filter.ts`), composer `#presetEffortBadge`, `[role="button"]` Enter/Space activation in `action-registry.ts`, and `frontend/src/ui/lit.ts` declarative `.ui-*` helpers (kept out of `ui/index.ts` to protect `BUILD_MAIN_MAX_KIB`).
- Ship a pure-Node headless Chromium CDP visual & WCAG audit harness (`scripts/ui_lab_audit.mjs`, `npm run audit:ui`) replacing the removed Python scripts, with expanded `agent-harness` and `modals-parity` UI Lab scenes.

**Alternatives rejected:** Raising the 1.5 MB CSS budget would mask double-shipped deferred sheets; re-exporting `lit-html` helpers from `ui/index.ts` would pull `lit-html` into the startup chunk; patching dark mode with `[data-theme="dark"]` overrides inside feature sheets would recreate the cascade war instead of fixing tokens.

### Wave 2 follow-through (2026-12-08)

- **Critical CSS budget & Tofu cascade cleanup:** Extracted Paper enhanced report & podcast/video studio styles from `05-paper-report-media.css` into strict-token deferred `05-paper-report-studio.css` (`features/paper.ts`), extracted `.cost-popover` into strict-token deferred `05-cost-popover.css` (`features/cost-popover.ts`), deferred `19-project-brain.css` (`features/project-brain.ts`) and `02-update-{shell,steps,log}.css` (`features/utility-panels.ts`), and removed the competing Tofu `.preset-toggle` font/brand override in `13-tofu-theme-composer-tools.css` that distorted Latin kerning (`static/styles.css` 1,335 KB → **1,255 KB**, 83.7% of cap).
- **Agent Harness strict-token migration:** Migrated 27 additional frozen `legacyTokenSha256` stylesheets (all 11 deferred Paper/PDF preview sheets plus 16 critical Agent Harness sheets: unified diffs, interactive stdin/command controls, code execution, tool timelines/search cards, human guidance choices/input/batch, turn activity, project roots, browser bridge, log-clean banner, and animations) to semantic design tokens (`legacyTokenSha256`: 37 → **10**; strictly gated files: 150 → **178**).
- **Keyboard-first ergonomics:** Fixed Command Palette runtime action dispatch via `application.ts` (`selectTheme`, `selectThinkingDepth`, Office World, Devices), synced `#presetEffortBadge` live on depth changes, and shipped a lazy declarative `lit-html` Keyboard Shortcuts reference (`frontend/src/surfaces/shortcuts-help/`, `⌘/` or `?`) built on `frontend/src/ui/lit.ts`.

### Visual craft, zero-ghost-token gate & three-theme AA syntax pass (2026-12-13)

**Problem:** Six visual/maintainability regressions remained across themes and startup CSS:
1. 57 fallback-less `var(--*)` declarations (23 unique ghost tokens across 26 files — e.g. `--space-7` breaking `settings/09-dropdown.css` padding, `--accent-border`, `--bg-code`, `--text-muted`, `--error`) silently evaluated to `initial`/guaranteed-invalid without any build gate.
2. Code-block syntax highlighting shipped `highlight.js/styles/github-dark.css` eagerly in Vite's startup CSS while competing theme overrides in `10-light-foundation.css`, `11-tofu-theme-foundation.css`, and `13-tofu-theme-composer-tools.css` left low-contrast syntax tokens and dead `.code-block-wrapper` selectors in `39-shell-polish.css`.
3. Residual V1 dark-shell overrides in `18-artifacts-knowledge-library.css` (cold `#1f1f27` borders, purple `.conv-item::before`, wasted `backdrop-filter: blur(12px)` on opaque `.topbar`), Neo-Brutalist hard shadows in Local Knowledge/My Day/Settings My Context, dead `.folder-dialog*`/`.fpp-*` rules, and duplicate `@keyframes` (`fadeIn`, `spin`, `pulse`, `tofuCursorBlink`) created cascade drift; Settings dark/light had dark-on-dark `rgba(61,54,44,*)` text and low-contrast `--s-ink` on `--s-gold`.
4. Sixteen core shell/sidebar/composer/code/swarm/diff/settings controls lacked `:focus-visible` outlines, hot controls used `transition: all`, and pulsing indicators animated `box-shadow` on the main thread without full `prefers-reduced-motion` pauses.
5. Demand-only panels (Local Knowledge workbench, Artifacts panel/library, My Day modal shell, and `07-settings-providers-onboarding.css`) still shipped inside eager `static/styles.css`.

**Decision:**
- **Zero-ghost-token gate:** Added cross-file PostCSS `ghostTokenViolations` to `scripts/style_token_policy.mjs` + `scripts/check_style_tokens.mjs` (covering all 216 authored CSS sheets under `frontend/src/` with a closed allowlist of 19 runtime-written JS custom properties; unit-tested in `tests/style_token_policy.test.cjs`), defined shared semantic tokens (`--accent-border`, `--font-serif`, `--artifact-canvas-bg`, `--bg-code`) once in `00-design-tokens.css`, and fixed all 57 ghost references (57 → **0**).
- **Three-theme WCAG AA syntax highlighting:** Defined `--syntax-{ink,keyword,entity,constant,string,builtin,comment,tag,meta,add-ink,add-bg,del-ink,del-bg}` in `00-design-tokens.css` for Dark (`#1c1b18`, min 5.75:1), Light (`#eceae4`, min 5.41:1), and Tofu (`#EAE1CE`, min 5.52:1); removed `highlight.js/styles/github-dark.css` from `frontend/src/vendor-runtime.ts`; unified `.hljs*`, `.md-content pre`, `.code-header`, `.copy-btn`, `.code-collapse-btn`, and `.apply-btn` in `39-shell-polish.css`; migrated `10-light-foundation.css` and `14-conversation-branches.css` to strict tokens (`legacyTokenSha256`: 11 → **9**).
- **Shell, Settings & motion hygiene:** Purged the retired V1 override block, dead `.folder-dialog*`/`.fpp-*` rules, opaque `.topbar` / `.stg-rnp-overlay` `backdrop-filter`, and Neo-Brutalist hard shadows; promoted Tofu `--text-tertiary: #6B6452` (4.91:1 AA) and `--chip-ok-color`/`--s-done: #3B6B32` (5.40:1 AA); aligned Settings dark/light contrast (`var(--text-on-accent)` on `--s-gold` pills, `--s-done` status tokens in `settings/00-status-colors.css`); added unified `:focus-visible` outlines, explicit property transitions, compositor-only `opacity`/`transform` keyframes, and a `prefers-reduced-motion` pause block in `39-shell-polish.css`.
- **Deferred feature CSS:** Extracted strict-token `21-local-knowledge.css` (`features/settings/knowledge-tab.ts`), `18-artifacts-panel.css` (`features/artifacts.ts`), moved the My Day modal shell into `16-my-day-goals.css` (`features/myday.ts`), split `.btn-sm`/`.cost-tag*` into critical `07-cost-tags.css`, and deferred `07-settings-providers-onboarding.css` (`features/settings.ts`, `surfaces/onboarding/index.ts`), shrinking `static/styles.css` from `1,163,709 B` (`235.8 KiB` level-9 gzip) to **`1,084,160 B`** (**`222.0 KiB`** level-9 gzip, `-79.5 KB` raw / `-13.8 KiB` gzip) and shrinking `LEGACY_ALLOWLIST` from 18 → **16** (183 strictly gated files).

**Alternatives rejected:** Allowing fallback-less undefined custom properties on legacy files would let silent `initial` bugs persist; keeping `highlight.js/styles/github-dark.css` with per-theme overrides duplicated CSS across startup and theme sheets; leaving `07-settings-providers-onboarding.css` critical forced every chat load to parse ~17.5 KB of Settings/Onboarding modal rules.

### Tactile controls, unified Settings studio & live composer fixes (2026-12-14)

**Problem:** Live visual inspection across all 19 Settings tabs and 3 themes (`tofu`, `dark`, `light`) exposed four systematic craft failures:
1. Six independent toggle switch styles (`.stg-toggle`, `.ui-switch`, `.memory-toggle-switch`, `.kb-switch`, `.auth-src-switch`, `.pp-switch-track`) and four inconsistent range sliders (including a bloated `24px`-thick `.depth-slider` whose dark-mode thumb collapsed into a dark void) broke visual cohesion.
2. Settings subpages mixed 2005 skeuomorphic gold/red gradients (`06-settings-modal-shell.css`, `04-search-network-advanced.css`), Neo-Brutalist dashed borders (`07-access-matrix.css`, `tools-inventory.css`, `02-mcp-apps.css`), modal width jumps (`preferences` resizing to 1180px), double select chevrons (`devices`), and hardcoded `#fff`/`#fffef5`/`rgba(26,24,20,...)` paints that broke Dark mode.
3. Moving `02-image-toolbar.css` and `09-cinema-studio.css` into `deferredSections` stripped `.ig-toolbar`/`.cinema-toolbar` of an initial `display:none` rule in critical CSS, leaking raw unstyled browser buttons into the live chat composer; `.preset-toggle` lacked `max-width:100%`, causing `#presetEffortBadge` to overlap `#chatModeToggle` when the Conversation Dock opened.
4. `designs/ui-lab/index.html` did not load the deferred Settings & Composer stylesheets, leaving UI Lab `settings` captures unstyled.

**Decision:**
- Defined shared tactile switch tokens (`--switch-{track-off,track-off-hover,track-border,track-inset,track-on,track-on-hover,thumb,thumb-on,thumb-shadow}`) and precision slider tokens (`--slider-{track,track-inset,fill,thumb-bg,thumb-border,thumb-shadow,thumb-halo,dot,dot-on}`), plus `--s-canvas`/`--s-card-hover` per theme in `00-design-tokens.css`; unified all six toggle families and all four range sliders (including `6px` precision `.depth-slider` rail + `18px` ringed luminous thumb, keeping `--depth-thumb-size` contract intact).
- Migrated `06-settings-modal-shell.css` off `legacyTokenSha256` to 100% strict design tokens (`legacyTokenSha256`: 9 → **8**), standardized Settings onto one non-jumping `min(1040px, 94vw)` shell (`212px` sidebar rail + recessed `--s-canvas` + elevated `--s-white` cards), upgraded `.theme-preview` into miniature workspace cards, eliminated all remaining skeuomorphic gradients/hardcoded light fills across Settings subpages, structured `general`/`advanced`/`preset`/`devices` panels into cohesive `.settings-card`/`.devices-card` containers, and fixed double chevrons on `.settings-panel .ui-select > select`.
- Restored critical `.ig-toolbar,.cinema-toolbar{display:none}` in `02-composer-toolbar.css`, added `max-width:100%` on `.preset-toggle` / `.preset-toggle-wrapper` in `39-shell-polish.css`, and linked the deferred Settings/Composer stylesheets in `designs/ui-lab/index.html`.

**Alternatives rejected:** Adding per-tab `[data-theme="dark"]` overrides would perpetuate cascade drift; keeping modal width jumps for `preferences` caused jarring flicker when switching tabs; copying `02-image-toolbar.css` back into critical CSS would regress startup CSS size when a single 1-line `display:none` rule in `02-composer-toolbar.css` solves the leak cleanly.

### 100% design-system token purity & Agent Workbench UX upgrades (2026-12-14)

**Problem:**
1. Twenty-four legacy stylesheets (`16` entries in `scripts/check_style_tokens.mjs` `LEGACY_ALLOWLIST` + `8` frozen `legacyTokenSha256` copies in `frontend/src/styles/application/manifest.json`, totaling `2,522` raw hex/`rgba()`/`px` violations) still bypassed strict token enforcement, fragmenting Dark/Light/Tofu palettes across `01-shell-navigation.css`, `11-tofu-theme-foundation.css`, and Settings panels.
2. Core agent workbench surfaces lacked intra-line word-level/syntax diff highlighting, a dedicated lazy-loaded Files Changed Review Drawer, keyed in-place `[data-node-id]` DAG & Swarm DOM reconciliation, category-filtered `⌘K` palette & `?`/`⌘/` shortcut matrix coverage, and a segmented context-budget bar with live telemetry burn-rate readouts.

**Decision:**
- **100% strict token purity (`LEGACY_ALLOWLIST`: 16 → 0, `legacyTokenSha256`: 8 → 0, violations: 2,522 → 0):** Consolidated base Dark `:root` and Tofu `[data-theme="tofu"]` token definitions into `00-design-tokens.css` as the single color-definition authority across all three themes, added micro-spacing scale tokens (`--space-0-5`…`--space-5-5`), semantic diff tokens (`--diff-{add-word,del-word,gutter-ink,hunk-bg,hunk-ink}`), and segmented context-bar tokens (`--ctx-seg-{system,cached,history,headroom}`) with WCAG AA contrast, migrated all 24 remaining legacy stylesheets using chroma-aware AST mapping + bg/fg collision auditing, and emptied both `LEGACY_ALLOWLIST` and `legacyTokenSha256` so 100% of authored CSS under `frontend/src/` is actively gated by `npm run check:styles`.
- **Agent Workbench UX upgrades (zero startup bundle bloat):**
  - *Syntax & word-level diff + lazy Files Changed Review Drawer*: Added `frontend/src/conversation/presentation/diff-highlight.ts` (O(N log N) Patience-anchored word/line diff with lexical syntax coloring and native `<details class="bdiff-hunk-fold">` `-U3` context folding, preserving `code.textContent` verbatim) and a lazy-loaded `lit-html` `<dialog>` drawer (`frontend/src/surfaces/diff-review-drawer/`, triggered from file-change receipts, `⌘K`, and `⌘⇧D`) with path filtering, jump list, and one-click path copy.
  - *Keyed live DAG & Swarm observability*: Upgraded `project-coordination-canvas.ts` (`CoordinationCanvasElement.update()`), `project-coordination-board.ts`, `rich-card-reconciliation.ts`, and `streaming_swarm_panel.js` (`data-node-id`, `data-depends-on`, `_patchSwarmPanelDOM`) to reconcile `[data-node-id]` cards and `[data-edge-key]` SVG edges in place with live state pills, real elapsed durations, and connected-edge highlighting.
  - *Full-catalog `⌘K` Command Palette & Keyboard Shortcut Matrix*: Upgraded lazy `command-palette` with category tabs (`Tab` cycling), acronym scoring, query match `<mark>` highlighting, active-theme state, and Diff Review Drawer / Compact Context entries (removing arbitrary list-length caps); expanded lazy `shortcuts-help` into a 3-section matrix (`⌘/` and `?`).
  - *Segmented Context Budget Bar & live burn-rate readout*: Extended `context-meter.ts` and `context-bar.js` with a 4-part segmented track (System+Tools, Cached Prefix, Conversation History, Remaining Headroom) plus live `tok/s` and `$cost` readouts driven strictly by real turn/round telemetry (hidden when absent; zero invented numbers).

**Alternatives rejected:** Keeping a permanent legacy allowlist or refreshing `legacyTokenSha256` digests leaves unbounded drift; eagerly bundling the Diff Review Drawer into `main.ts` would regress the startup gzip budget; synthesizing fake `tok/s` or system-prompt splits when providers omit usage fields would mislead operators.

### Calm Editorial token purification, full-tree CSS gate & WCAG AA elevation (2026-12-15)

**Problem:**
1. `scripts/check_style_tokens.mjs` only audited `styles/application/` and `styles/settings/`, letting feature-colocated CSS under `frontend/src/features/`, `frontend/src/surfaces/`, and `frontend/src/conversation/ui/` bypass token enforcement. Meanwhile `00-design-tokens.css` carried 43 `--legacy-hex-*`/`--legacy-rgba-*` aliases, 15 sheets contained ~299 fractional `calc(var(--space-1) * <decimal>)` spacing bypasses, and dark mode used 31 inverted-glow shadows (`color-mix(in srgb, var(--text-primary) ...)`).
2. Live Chromium contrast measurements caught three WCAG AA failures on Paper Reader surfaces (Tofu selection toolbar `1.54:1`, Dark primary generate button `1.66:1`, Tofu Q&A user bubble `2.39:1`) alongside sub-3:1 interactive control borders across themes.
3. Theme overlays drifted far beyond token overrides: `04-paper-reader-themes.css` grew to 30.8 KB / 639 lines of duplicate light/tofu paint rules, `01-shell-navigation.css` kept a pixel-font brand mark, `10/11/12/13` retained RPG hard shadows, dashed stitched borders, and Neo-Brutalist/Kintsugi holdouts, and `15-queue-mobile-my-day.css` relied on 103 `!important` overrides.
4. Feedback and overlay primitives were fragmented across two separate Toast implementations (`ui/toast.ts` vs `runtime/sections/core/toast.js`), five ad-hoc skeleton shimmers, and two separate Slides editor shells (`features/slides/` vs `cinema-director/slide-studio.ts`).

**Decision:**
- **Full-tree CSS token gate & alias purge:** Extended `scripts/check_style_tokens.mjs` and `scripts/style_token_policy.mjs` (tested in `tests/style_token_policy.test.cjs`) to audit all 221 hand-authored CSS files across the entire `frontend/src/` tree and ban fractional `calc(var(--space-1) * <decimal>)` expressions and `--legacy-hex-*`/`--legacy-rgba-*` aliases; purged all 43 legacy aliases from `00-design-tokens.css`, replaced all 299 fractional calc bypasses with scale tokens, and replaced all dark-mode inverted-glow shadows with semantic `--shadow-{card,popover,modal}` and `--backdrop` tokens.
- **WCAG AA & 1.4.11 elevation:** Added `--border-control` across Dark, Light, and Tofu themes (≥ 3:1 non-text contrast for inputs, selects, and secondary controls) and converged `04-paper-reader-themes.css` from 639 lines (30.8 KB) to 39 lines (~1.5 KB) of pure semantic tokens, raising Paper Reader measured ratios in Chromium to Dark `12.12:1` / `9.27:1` / `11.18:1`, Light `14.76:1` / `6.29:1` / `11.21:1`, and Tofu `14.84:1` / `6.23:1` / `12.23:1`. Removed pixel-font brand typography, RPG hard shadows, dashed stitched borders, and Neo-Brutalist/Kintsugi holdouts from `01/10/11/12/13`, and reduced `!important` count in `15-queue-mobile-my-day.css` from 103 to 3.
- **Single-source Toast, Skeleton, and Slide Dialog primitives:**
  - Introduced `frontend/src/ui/i18n-port.ts` (`setUiTranslator` / `uiTranslate`, bound once in `application.ts`) so pure `frontend/src/ui/*` modules stay free of Vite `?url` imports and remain directly testable in plain Node (`tests/context_meter.test.cjs`).
  - Consolidated `runtime/sections/core/toast.js` onto the accessible `frontend/src/ui/toast.ts` authority (`action`, clickable conversation-jump `onClick`, 7-language close label, `ui/toast.test.ts`), and fixed `showLanguageSyncFailure` in `application.ts` to pass `options.action` instead of appending after the close control.
  - Migrated Paper recommendations, My Day goal board, and Memory panel skeletons onto `createSkeleton` / `.ui-skeleton` in `frontend/src/ui/feedback.ts` and deleted dead `.chat-skeleton` / orphan `@keyframes skeletonShimmer` rules.
  - Created shared accessible native `<dialog>` shell `frontend/src/ui/slide-editor-shell.ts` (`.ui-slide-dialog`) adopted by both `features/slides/` and `cinema-director/slide-studio.ts`.

**Alternatives rejected:** Keeping per-directory allowlists for `features/`/`surfaces/` CSS would let new raw paints bypass the gate; importing `frontend/src/i18n` directly inside `frontend/src/ui/` broke Node-native unit tests via Vite `?url` specifiers; maintaining two Toast implementations duplicated aria-live announcements and diverged visually across themes.





