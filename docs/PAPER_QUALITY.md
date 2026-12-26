# Paper quality gate and review dossier

Authority record for the Track D paper tooling: `packages/tofu-paper/`
(source/PDF quality gate), `packages/tofu-paper/` (review dossier +
scaffold builders), `packages/tofu-core-rs/src/tools_catalog/` (schemas), and
`packages/tofu-tasks/` (agent handler: `paper_check`,
`paper_review`, `paper_scaffold`). The build-side authority stays in
[`PAPER_BUILDS.md`](PAPER_BUILDS.md); this document owns everything that
answers "is the paper ready to submit" rather than "does it compile".

## Problem

A paper that compiles can still be unsubmittable: figures no `\ref` ever
mentions, hard-coded `Figure~3` numbering, captions without terminal
punctuation, skipped heading levels, missing graphics files, leftover TODOs,
non-embedded fonts (a hard IEEE/ACM requirement) and low-DPI raster art.
Paperpal sells exactly this gate; Tofu users need a LaTeX-native, free,
local equivalent, plus a structured way to ask the agent "review my paper"
that is rigorous instead of a vibe check.

## Decision

- **Rules are vendored as code, table-driven** (`_SOURCE_RULES` in
  `checks`), scanning the comment-stripped LIVE source tree with the
  same symlink-refusing bounded readers as paper discovery. The rule subset
  is TeXtidote/chktex-inspired but implemented as small pure functions over
  one parsed source model, so the gate runs with zero external dependencies
  and identical results on every host. Undefined citations/references are
  delegated to `citation_audit.audit_citations` (only its
  `undefined_citation`/`undefined_reference` rows join the gate) so .bib
  parsing and log-key dedupe stay single-sourced.
- **Input-tree expansion and declared bibliography resolution.** Source
  scanning (`expand_entry_sources`, used by `paper_audit` and
  `run_source_checks_dir`/`paper_check`) expands `\input`/`\include`/
  `\subfile` recursively relative to the main file with cycle prevention, and
  resolves bibliography files from `\bibliography{...}`/`\addbibresource{...}`
  (comma-separated multiple `.bib` files, optional `.bib` suffix; sibling
  `.bib` files only when none are declared) instead of hard-coding `refs.bib`.
  Venue conformance reconstructs the expanded logical document order before
  checking ACL Limitations placement and bibliography ordering, so a
  `\section*{Limitations}` supplied through `\input` before
  `\bibliography{references}` is not misreported, while a Limitations section
  placed after the bibliography or before Conclusion still errors.
- **PDF-level checks ride the retained build**, never a recompile: the PDF- **PDF-level checks ride the retained build**, never a recompile: the PDF
  is copied to a bounded temp file through the scheduler cache lease and
  probed with `pdffonts`/`pdfimages` when poppler-utils is installed
  (`shutil.which` guard, ≤30 s timeout, no shell, ≤1 MiB captured output).
  Page count comes from the build's own SyncTeX, same as the build handler.
- **The review is a dossier, not an LLM call.** `build_review_dossier`
  deterministically assembles a NeurIPS-style rubric, the paper's key
  content sliced to `max_chars` (abstract/introduction/conclusion in full,
  section heads + first paragraphs, all captions, the .bib entry list), a
  claims-audit protocol (supported / unsupported / overstated /
  contradicted), and a mandated prioritized revision plan. The CALLING
  model fills it in, keeping review authority, language, and judgement with
  the model the user is already talking to; the builder stays pure,
  testable, and free of hidden model hops.
- **The scaffold is a text proposal.** `build_scaffold` renders
  `main.tex` + `sections/<slug>.tex` stubs as text for the user to confirm;
  files are created only afterwards via the normal journaled write tools.
- **Layout overflow is judged by TeX, causes by the source.** TeX writes an
  `Overfull \hbox`/`\vbox` record only past the document's own tolerance
  (`\hfuzz`/`\vfuzz`, 0.1pt in the LaTeX kernel), so every record is an
  overflow by the document's own contract and is reported with no further
  threshold: `packages/tofu-paper/src/build_runner/` parses the final log once;
  `paper_build` diagnostics carry each box as an `overfull_hbox`/
  `overfull_vbox` warning, and the document pipeline's render gate refuses
  any. The venue registry (`packages/tofu-research/`) records no
  overfull tolerance for any venue, so none is invented here.
  The source rule `_check_length_specs` explains likely causes in width
  arguments (tabular `p/m/b` columns, `tabular*`/`tabularx` widths,
  `minipage`/`\parbox`, `\includegraphics[width=]`): a width that is not a
  TeX dimension (`p{5}`, `p{0..05\textwidth}`, `p{2ptt}`) is a
  `length_malformed` error; a factor above 1 of a line-width register
  (`\textwidth`, `\linewidth`, `\columnwidth`, `\hsize`) is a
  `length_exceeds_line` warning, because one box wider than its line
  overflows by construction. Known false positives: a table scaled or
  rotated outside its float, or a locally redefined register; inside a float
  that uses `\resizebox`/`\scalebox`/`adjustbox`/`sideways` the row drops to
  info. Calc/`\dimexpr` arithmetic is left to TeX and the log. Origin: a
  number formatter rewrote `p{0.05\textwidth}` as `p{5\textwidth}` (a
  2,400pt overflow) and every gate passed.
- **Papers built outside the build service** (a project Makefile) run
  `scripts/ tex-check <main.tex> --log <build/main.log>`
  (`run_tex_checks`): the length rows plus one row per overfull box and any
  TeX error in the log. A missing log or a log that stopped on an error is
  an error row, never a pass; exit 2 on any error or warning row. File
  attribution follows the log's open-file stack and TeX reports a
  paragraph's lines when it ends, so a range can start in an `\input` file
  already closed (reported under the parent file).
- **Proactive layout defaults (structural prevention):**
  - `packages/tofu-research/src/research/venue.rs` emits `FLOAT_HYGIENE_PREAMBLE` (`\topfraction=0.9`, `\bottomfraction=0.8`, `\textfraction=0.07`, `\floatpagefraction=0.85`, `\dbltopfraction=0.9`, `\dblfloatpagefraction=0.85`, without altering venue margins/geometry) in **all** `frame_main_tex` official conference frames as well as `frame_fallback_ccfa_tex`, and `packages/tofu-paper/src/review.rs::build_scaffold` includes the same 6 float-fraction declarations.
  - `packages/tofu-research/src/research/figures.rs::wrap_figure_float` caps `adjustbox` with `max totalheight=0.58\textheight,keepaspectratio` for `figure*` (`0.62\textheight` for `figure`) so generated floats cannot exceed LaTeX2e's default `0.70` `\dbltopfraction`/`\topfraction` minus caption reserve and stall the float queue.
  - `packages/tofu-research/src/research/figures.rs::render_booktabs_table_tex` demotes `wide: true` tables with `<= 4` total columns (row label + metrics) to single-column `\begin{table}` so generated tables stay slit-free with `\rowcolor` and never form skinny centered poles in `table*`.
- **Human-readability & layout QA gates** (`packages/tofu-paper/src/tex_diagnostics.rs`, delegated into `run_pure_source_checks`, `build_runner/audit.rs` as advisory warnings, and `document_engine.rs` `booktabs_table_quality_audit` / `audit_pdf_visual_geometry`, plus mirrored section-level checks in `packages/tofu-research/src/research/writing_craft.rs`):
  - `main_body_zero_figures` (`error`, blocking): emits when the main body (before `\appendix`, `\begin{appendix}`, or `\label{tofu-pipeline-body-end}`) has 0 figures while the appendix contains `>= 1` figure or body prose meets the 4-page CCF-A depth baseline (`1,280` words, matching `writing_craft::audit_manuscript_depth`).
  - `oversized_double_column_float` (`error`, blocking): emits when a `\begin{figure*}[opts]` lacking `[p]` specifies explicit `height`/`totalheight` exceeding `\dbltopfraction - 0.08` (default `0.70 - 0.08 = 0.62`), or (`check_wide_figure_pdf_heights`, invoked by `run_source_checks_dir` and full `project_overview`) includes a PDF whose `/MediaBox` aspect ratio plus caption overhead exceeds `\dbltopfraction * \textheight` — preventing a single tall `figure*[t]` from stalling the entire double-column float queue until `\clearpage`/EOF.
  - `appendix_figure_dump` (`warning`): emits when main-body figures sit below the CCF-A Best Paper IQR lower bound (`5`, from `docs/CCFA_CORPUS_ANALYSIS.md`) while the appendix holds `>= 3x` as many figures.
  - `skinny_table_layout` (`warning` in `paper_check`/`project_overview`; `error`/blocking in `booktabs_table_quality_audit` -> `paper_audit`): flags full-width `table*` (and `\onecolumn` `table`/`longtable` inside a two-column document) whose `tabular` has `<= 4` narrow columns (complement of `booktabs_table_quality_audit`'s `>= 5` wide-table bound) with no wide `p`/`m`/`b`/`X` column, no `\textwidth`/`\linewidth` span (`tabularx`/`tabular*`/`\resizebox`/`\extracolsep{\fill}`/`adjustbox{width=}`), and fewer than 2 side-by-side `minipage`/`subtable`/`tabular` blocks.
  - `consecutive_skinny_tables` (`warning` in `paper_check`/`project_overview`; `error`/blocking in `booktabs_table_quality_audit` -> `paper_audit`): flags adjacent narrow tables separated only by whitespace/float-control macros or a bridge of `<= 25` words (median sentence length in `docs/CCFA_CORPUS_ANALYSIS.md`), recommending side-by-side `minipage`s or a merged comparison table.
  - Table readability audit delegation (`table_readability_rows` in `packages/tofu-paper/src/table_readability.rs`, reusing `packages/tofu-paper/src/document_engine.rs::booktabs_table_quality_audit_in_project`): `run_pure_source_checks` (and therefore `paper_check`, `project_overview`, submission readiness, and `build_runner/audit.rs`) audits inline `table`/`table*` floats from the entry closure plus direct `tables/*.tex` sources outside appendix paths/body and emits every authoritative finding as an advisory `warning` row with file/line. This closes the parity gap with `paper_audit` for `table_excessive_decimal_precision`, `table_slash_cramming`, `table_multi_method_rows`, `table_repeated_estimate_unit`, `table_microscopic_cramming`, `table_mid_schema_switch`, `table_vertical_rules`, `table_missing_booktabs_rules`, `table_missing_adjustbox`, `table_resizebox_scaling`, `table_missing_label`, and `table_caption_punctuation` without adding a submission blocker, rounding source values, or changing `paper_table` preview output. The existing `audit_table_decimal_precision` exemptions for tiny values/errors (`< 0.01`), two-decimal tie-breakers, and appendix precision are unchanged.
  - Compiled-PDF bbox layout rules (`audit_pdf_layout_from_bbox_xml` / `lonely_float_page_rows` over `pdftotext -bbox-layout`, stripping running headers/footers and monotonic ICML/ACL review line-number columns): `lonely_float_page` (`error`, blocking `audit_pdf_visual_geometry` / `paper_compile` `clean_qa`, non-final float-only page holding 1 float occupying `< 50%` of usable text height — LaTeX2e's default `\floatpagefraction` — accounting for textless raster figures via `\@fptop`/`\@fpbot` vertical centering), `skinny_rendered_table` (`warning`, full-width/one-column table whose centered body renders `< 50%` of `\textwidth` with wide blank margins), and `deferred_body_figures` (`error`, blocking, 0 rendered figures through References because LaTeX deferred oversized `figure*` floats into post-reference pages before the appendix).
  - `writing_craft::lint_academic_prose` additionally flags bureaucratic audit-log/checkout bookkeeping phrases (e.g., `committed snapshot`, `snapshot sha256`, `macro invocations`, `in this checkout`) outside appendix/reproducibility/limitations/ethics sections, and `section_writing_blueprint`, `ccfa_critique_checklist`, and `review::DOSSIER_RUBRIC` codify human-reader narrative & layout discipline.
- All three tools are **read-only** (no write partition, no approval gate);
  the handler reuses `paper_build`'s document resolution and receipt lookup.

## Reader-first comparisons

A valid build can still obscure a claim. Section drafting and revision favor direct sentences, essential assumptions and one comparison per table. Keep adverse results and material costs visible. Link full derivations and secondary measurements in the appendix rather than dropping evidence. The prose lint checks Unicode and TeX em dashes and symbol-heavy formal statements before the appendix, not a global equation quota.

Wide booktabs comparisons flag repeated timing units on uncertainty estimates. Move the unit to the header and define the uncertainty once. Figure authoring and blind review check panel gutters and usable axis width at print size. Finer ticks alone do not spread the data. The PDF graphic audit also checks vertical strokes of open vector annotations against numeric labels. It cannot infer occlusion from raster pixels or certify layouts without a rendered proof.

## Alternatives considered

- **Subprocess TeXtidote/chktex**: extra install for every user, Java/
  Perl runtime weight, and output formats that drift between versions.
  Vendored rules are deterministic, unit-testable, and cover the exact
  academic-QA subset we need; the trade-off is a smaller rule corpus, which
  the table-driven structure is designed to grow.
- **A second model call inside `paper_review`** (server-side reviewer
  subagent): doubles latency and cost, hides the review criteria from the
  user, and splits authorship of the critique away from the conversation.
  The dossier keeps one visible reviewer and makes the protocol explicit.
- **Mandatory poppler**: rejected; poppler is an optional probe. A missing
  tool degrades to one info row ("check unavailable"), never a failure —
  font embedding remains the user's responsibility, the row says so.

## Bounds

- Source scan: ≤256 files, ≤4096 walked entries, 8 MiB total across the
  tree, per-file cap `source_file_bytes`; ≤64 rows per run, ≤16 per rule.
- PDF probe: temp copy ≤256 MiB; each probe ≤30 s, ≤1 MiB output; ≤8
  non-embedded font rows, ≤16 low-DPI rows.
- Dossier: `max_chars` default 24000, hard-capped with a truncation marker;
  scaffold: ≤32 sections, titles ≤120 chars, slugs deduplicated.

## Failure modes

- Malformed TeX (unbalanced braces, truncated environments): rule scanners
  degrade locally; one failing rule is skipped, the rest of the gate still
  reports. The gate never changes the build verdict.
- Missing/again-inaccessible sources, busy artifact cache, absent PDF:
  one info row each (`pdf_unavailable`); the handler notes when no
  successful retained build exists and points at `paper_build`.
- `\includegraphics` targets built from macros or URLs are not statically
  resolvable and are skipped rather than mis-flagged; `\graphicspath`
  directories are honored only inside the project root.
- Sections delegating to `\input` children suppress the single-subsection
  heuristic instead of guessing across files.

## Paper-centric project overview & Fast-Read Guide

**Problem:** Paper-iteration projects previously rendered the same task-board chrome as general coding projects, forcing the user to dig through logs or manually open files to see the manuscript's rendered state, figures, or the fastest path to understand what changed and what still blocks submission.

**Decision:**
- `packages/tofu-paper/src/project_overview.rs` provides a pure-Rust, symlink-refusing, read-only scanner (`analyze_paper_project` and `analyze_paper_project_summary`) that auto-detects paper-centric projects without any manual toggle. Candidate discovery reads only a bounded 64 KiB header per `.tex` file, skips `SOURCE_SKIP_DIRS` consistently on both Git and filesystem walks, extracts clean single-line titles across `\icmltitle{...}` (including multi-line definitions inside `\twocolumn[...]`), `\title[short]{...}`, and `\icmltitlerunning{...}` (stripping comments, `\\[...]`, `\thanks`/`\footnote`, and nested formatting macros), excludes standalone figure classes (`standalone`, `preview`, `tikzposter`), fixture/auxiliary/style/template/supplementary/backup/archive/scratch trees, and bundled official venue style-guide examples (`example_paper.tex`, `acl_latex.tex`, etc.), and deduplicates copies with the exact same normalized title (keeping the highest-ranked canonical path while preserving distinct explicit-venue editions such as ICML `paper/main.tex` alongside ACL `paper/acl2027/main.tex` in separate canonical directories). It expands the entry's `\input`/`\include`/`\subfile` tree, resolves compiled PDFs/logs/SyncTeX and retained `paper_build` hints (the host projects `paper.document.current` from `receipt.status`, `receipt.completed_at`, and the immutable `document.pdf` artifact on the v4 build route into both overview and project-summary scans), parses title/authors/venue/abstract/sections/figures/tables/citations, merges deterministic source/citation/layout checks with `paper_review`/`paper_check` receipts and recent Git/mtime diffs, reports `excluded_aux_count` (and additive `papers: Vec<PaperBriefSummary>` on `PaperProjectSummary`), and emits a 5-step `reading_guide` (`problem_and_claims`, `method_and_figures`, `results_and_tables`, `recent_iteration`, `open_review_items`) carrying section and source coordinates plus optional page hints. The PDF page can be estimated when SyncTeX has no mapping. Resolved `\includegraphics` inputs and standalone figure-directory files are recorded in the watch manifest, and their mtimes participate in `pdf_is_stale`, so a figure-only edit invalidates both caches and flags the rendered PDF as stale without requiring a round-trip parse change.
- **Declared submission entry (`entry_tex`) and scan scope:** `.tofu_paper_meta.json` may declare `entry_tex`, a normalized POSIX `.tex`/`.ltx` path resolved relative to the metadata file's directory (project-root relative when the metadata sits at the project root). The path must stay inside the project root with no absolute/`.`/`..` segments, symlinks, or escapes; `paper_frame` writes `entry_tex: "main.tex"` beside its generated venue metadata. Declared entries are authoritative: the overview keeps every declared entry, chooses a declared entry as `primary_manuscript_id` ahead of compiled legacy siblings, analyzes only that entry and its input closure (plus `.bib` references from that tree or its directory), and never lets sibling edition trees or mirror/copy directories contribute errors, duplicate labels, figure paths, warnings, or verdict changes. A metadata file declaring `entry_tex` applies only to that entry, so a root declaration cannot overwrite a legacy edition's venue. Multi-paper projects still list every distinct declared target and every genuinely distinct explicit-venue paper. `paper_check`/`paper_review`/`run_source_checks_dir` resolve the same declared entry (or explicit `path`) and scan only its entry closure rather than recursively walking an entire project root.
- The scanner keeps complete TeX math spans intact through cleanup and sentence selection. Section bodies start after the closing brace of the heading. Floats contribute captions through the gallery and stay out of the section excerpt. The first step links to the source of the abstract when that supplies the excerpt. A method requires a matching heading or a figure. Missing evidence is shown explicitly.
- The results step needs a matching section or an actual table. A conclusion alone leaves it empty. A PDF without TeX sources has no source-check verdict, so `passed_checks` stays false even when a review provides a score. Both the project showcase and Paper Mode distinguish this unverified state from a passed source check. Blockers and warnings take precedence over an empty check list. A source check does not establish experimental reproducibility.
- Switching or reloading a manuscript invalidates its report, review, rebuttal, Q&A, viewer and derived caches through the library selection revision. A refresh can replace PDF bytes at the same URL or remove the compiled PDF entirely: reopening the overview reloads the viewer when the refreshed revision (`compiled_at_ms`, page count, PDF path, stale flag) differs, destroys the old viewer and shows the source-only landing when `pdf_url` disappears, and both the project showcase's Page-1 thumbnail cache and Showcase/Fast-Read figure PDF thumbnail caches are versioned by the manuscript revision (including paper hash) rather than only the URL, so replaced PDFs and figure resources get fresh previews. Late observer callbacks and hydration results cannot update the new selection.
- `packages/tofu-front-rs/host/src/routes/paper/project_overview.rs` publishes the authenticated overview routes registered in `packages/tofu-api-contracts/src/route_registry/paper_and_research.rs` and `contracts/api_v1_paths/`:
  - `GET /api/v4/projects/{project_id}/paper-overview` (deterministic `ETag`/`304 Not Modified`, owner/tenant authorization seam)
  - `GET /api/v4/paper/projects` (active paper-iteration project summaries for the Paper Mode quick-switcher)
  - `GET /api/v4/paper/project-asset` (path-confined, symlink-refusing PDF/figure/source serving with MIME allowlist, `X-Content-Type-Options: nosniff`, SVG sandbox CSP, and HTTP `Range` 206 support)
  - `POST /api/v4/projects/{project_id}/paper-submission-override` (records/clears one manuscript's user `force_submit` override; never alters the honest verdict)

## Submission readiness verdicts and force-submit override

**Problem:** The paper project showcase showed compile state, check counts and review scores as separate fragments, so the user could not see at a glance whether each paper in a multi-paper project is realistically submittable to its target venue, what the simulated review said, what blocks submission, or what to do next. A deadline-sensitive user may still choose to "force submit" (投炸弹), but that choice must be recorded explicitly without rewriting the honest red/amber score.

**Decision:**
- `packages/tofu-paper/src/project_overview.rs` projects one `submission_readiness` record per manuscript (`PaperManuscriptOverview.submission_readiness`, plus per-manuscript `PaperBriefSummary.verdict` / aggregated `PaperProjectSummary.verdict` in the compact project list). It carries target `venue`/`year`, `verdict` (`green|amber|red|unknown`), `reasons`, `blocking_gaps`, `next_actions`, `gate_summary`, `venue_policy`, `simulated_review` and `user_override`. `PaperProjectSummary.verdict` is the worst verdict across all manuscripts in the project (`red > amber > unknown > green`) via `aggregate_submission_verdicts`; `unknown`/empty verdicts never pass, a `green` claim with blocking gaps is downgraded to `amber` (`effective_submission_verdict`), and the fast summary path and full-overview `summarize_paper_project` agree. Completeness blocking errors (missing appendix / experiment evidence, body fill, section anatomy) survive the general blocking-gap budget so they are never omitted from `blocking_gaps` or `next_actions`.
- Every verdict is deterministic from existing gates, with no invented numbers: source/LaTeX/review blocker and warning counts (`check_health`), the pinned venue-policy gate (`tofu_research::research::venue::audit_venue_conformance` on `.tofu_paper_meta.json` venue/stage/paper_type + TeX sources and compile log), and the `paper_review` receipt/cached review (`review_score`, `review_summary`, `decision`, weaknesses). `simulated_review` is always `simulated: true` and names its source (`paper_review_receipt` or `cached_paper_review`).
- Verdict rules: `unknown` when no evaluation signal exists (no source checks, no review, no venue gate); `red` on any blocking check error, compile error, venue-policy error, or `reject`/`borderline_reject` review decision; `amber` when evaluated and not red but warnings exist, the venue policy failed/unverified, no target venue is set, or the review requests changes/needs confirmation; `green` only when source checks passed with zero blockers and warnings, the venue-policy gate passed cleanly, and the review does not request revision. A missing target venue or missing venue gate is never green.
- User override persistence is `.tofu/paper_submission_overrides.json` (schema `tofu.paper.submission-override/v1`), keyed by manuscript id with `{force_submit, reason, updated_at_ms}`. `POST /api/v4/projects/{project_id}/paper-submission-override` requires a non-empty reason for `force_submit: true` and clears an entry when `force_submit: false`; the overview watches this file so its cache invalidates on change. The override is surfaced as `user_override` and added to `reasons`/`next_actions`, while `verdict` stays the honest gate-derived value.
- Frontend reads the verdict verbatim: `frontend/src/features/paper/project-paper-presenter.ts::submissionVerdictState` maps only the backend `verdict` (missing/unknown → unknown, never green). `project-paper-showcase.ts` renders a readiness pill beside the paper title/hero, a readiness panel in Checks & Review with reasons, blocking gaps, next actions, the simulated-review summary and weaknesses, and a confirm-then-reason force-submit action (clearing is available once recorded). `recordPaperSubmissionOverride` in `project-overview-client.ts` posts the override and invalidates the overview cache before the refresh.

**Alternatives considered:** Computing red/green in the browser from `check_health` duplicates gate logic and drifts from `paper_audit`; mapping an arbitrary numeric acceptance probability invents data the gates do not produce; rewriting the verdict to green on force submit would hide the real score. `force_submit` therefore records intent and reason only.

**Alternatives considered:** Requiring a manual project-type flag adds friction and goes stale; generating reading guides via an LLM hop on every project open adds latency, cost, and nondeterminism compared to deterministic manuscript extraction backed by SyncTeX and check receipts.

## Figure 1 concept/hero contract

**Problem:** The opening-figure prompt copied linked result excerpts into the
opening visual and defaulted to a two-path `paradigm_contrast`. Figure 1 nodes
filled with metric numbers, bullet lists and sentence text, crowding the single
column and reading as a generic diagram instead of an intuitive paper hero
figure. Missing examples and numeric label piles passed the outline gate.

**Decision:** `concept_hero` (aliases `worked_example`, `hero_example`) is the
default Figure 1 spec in `research_document.rs` (`outline_sys`), the Paper
Studio workflow guide, and the `paper_figure` tool description. Its contract in
`packages/tofu-research/src/research/figures.rs` requires:
- `concrete_example`: one concrete, everyday or playful scenario (rendered as
  the figure header), never empty, numeric, bulleted or sentence-like.
- `stages`: the owner-required 3–6 semantic stages, with the first `role`
  `input`, the last `output` and middle roles `process`.
- per-stage `short_label`: one short concrete noun phrase or verb naming the
  visible object or action; labels with any digit, bullet/list entry, multi-line
  block, sentence punctuation or colon are rejected as numeric piles/lists.

`figures::worked_example_errors` is called by `render_worked_example_tex`,
`render_figure_spec_json`, and `document::opening_figure`, so both the resident
outline gate (`research_document.rs` retry prompt includes these errors) and
Paper Studio's `paper_figure` refuse an invalid hero spec before rendering.
Metrics and experimental results stay in charts and captions; empirical `bar`
specs still pass result-number provenance checks. Constraints are expressed by
contract fields and semantic structure, not tuning thresholds: digits, bullets
and sentence punctuation are structurally disallowed, and the only numeric
bounds are the owner-required 3–6 stage count.

**Alternatives considered:** Word-count or label-length caps would be magic
tuning hyperparameters; structural rejection of numerical piles, list syntax
and sentences enforces the same intent without them. Keeping
`paradigm_contrast` as the Figure 1 default preserves the dense two-path
comparison that motivated the complaint; it remains accepted for genuine
two-path mechanism contrasts.

## Figure quality audit gate

**Problem:** Figure depth and house-style rules existed, but paper readiness and
the document render gate only carried the advisory pgfplots audit; a paper with
an unreadable, caption-dependent, prose-heavy, narrow/top-aligned/cramped-panel,
tiny-font, inconsistent-palette, or unverified figure could still be green.

**Decision:** `packages/tofu-research/src/research/figure_depth_audit.rs`
provides `audit_figures_with_style`, projecting per-figure `FigureAuditInput`
through `audit_figure_style` / `audit_figure_depth_with_style`. Every finding
(depth rules, `large_prose_block`, `caption_dependent_meaning`, `narrow_panel`,
`top_aligned_panel`, `cramped_panel`, `font_below_house_style`,
`palette_not_house_style`, label budget) and every missing presentation fact
(`prose_chars`, `caption_dependent`, `panel_width_fraction`,
`panel_gutter_cm`, `panel_vertical_alignment`, `font_size_pt`, `palette`) is a
blocking error in `blocking_errors`; missing facts are marked `unverified`,
never guessed. Empty figure sets are also unverified. Cross-figure palette
inconsistency is reported as `palette_not_house_style`.

`packages/tofu-paper/src/project_overview.rs` projects the same summary into
`SubmissionReadiness.figure_audit`; any blocking error, failed gate, or
unverified figure metric forces the submission `verdict` to `red` (never green)
and contributes to `blocking_gaps` / `next_actions`. The overview extracts
vector figure facts (node prose, self-contained labels, minipage widths,
alignment, gutters, font size, palette) deterministically from TeX; external
PDF figures accept a validated hash-bound
`<main_dir>/reports/figure_measurements.json` sidecar or a SHA-256-bound
`.tofu/figure_audits.json` receipt (the sidecar wins when both are valid; the
receipt is a fallback because it has no per-row checksum); raster or unmeasured
figures stay unverified.

`packages/tofu-core-rs/src/engine/serve/research_document.rs` builds the
`FigureAuditInput` for every generated figure from its typed spec plus explicit
`presentation` facts, extends the persisted `figure_audit` output with
`style_audit` / `records` / `blocking_errors` / `unverified` / `depth_style_findings`
(and treats pgfplots errors/warnings as blocking), and copies every blocking
error into `layout_errors` before the render gate, so `final ok=false` and the
run can never be delivered green. Presentation facts are excluded from the
opening-figure unsourced-number claim check.

**Verification:** `tofu-research` `gate_tests` cover clean verified figures
(pass), all bad-figure findings (fail), inconsistent palettes (fail), missing
presentation facts (unverified + blocking) and empty figure sets (unverified).
`tofu-core-rs` `figure_quality_gate_*` behavior tests cover a clean verified
generated figure (`passed`), a bad figure (`failed` with every finding code,
including palette mismatch and `layout_errors` blocking), and missing
presentation facts (`unverified` + blocking).

### Measured PDF figure sidecar contract (pinned 2026-12-21)

**Problem:** External matplotlib/PDF figures still lacked a contract for an
already-measured, hash-bound quality JSON sidecar, and four ambiguities blocked
interoperable producers (path base, `source_pdf` base, metric semantics, and
checksum canonicalization).

**Decision:** `packages/tofu-paper/src/figure_measurements.rs` validates
`<main_dir>/reports/figure_measurements.json` (schema
`tofu.paper.figure_measurements/v1`) and
`project_overview::audit_overview_figures_with_receipts` projects verified
`.tofu/figure_audits.json` receipts (`figure_audit_receipt.rs`, schema
`tofu.paper.figure-audits/v1`, emitted by `paper_figure` in `paper_studio.rs`
or external paper workflows) and validated sidecar rows into the same figure
audit gate as TikZ figures. The receipt reader validates the strict schema
(`deny_unknown_fields`, all fields required, value ranges, strict relative
paths), requires the receipt `figure_label` to
exactly match an actual TeX float `\label` (label-mismatched or partial
multi-graphic receipts fail closed; a complete multi-graphic float merges every
graphic's receipt only when all receipts bind the same float label and agree
on `role`/`palette`, aggregating measured defects with boolean OR for
`edge_clipped`/`t2i_assisted` and summed overlap counts so a defect on any
non-first graphic still blocks), hashes only the requested live PDF bytes
(rejecting symlinks, traversal, and suffix lookalikes), and maps measured
defects (`text_overlaps`, `graphic_overlaps`, `edge_clipped`, `t2i_assisted`)
into `FigureAuditInput` findings (`text_overlap`, `graphic_overlap`,
`edge_clipped`, `t2i_assisted`). The machine-readable pins live in
`contracts/paper_figure_measurements_v1.json`, guarded by
`packages/tofu-paper/tests/paper_figure_measurements_contract.rs`:

1. **Fixed path (single path only):** `<main_dir>/reports/figure_measurements.json`,
   where `<main_dir>` is the directory containing the manuscript entry `.tex`.
   For Paper A (`paper/main.tex`) the only accepted path is
   `paper/reports/figure_measurements.json`. There is no repo-root fallback:
   `<canon_root>/reports/figure_measurements.json` is ignored, and a missing,
   symlinked, unreadable, schema-invalid, checksum-invalid, hash-stale, or
   unbound sidecar keeps figures unverified (fail-closed).
2. **Path bases:** both top-level `manuscript` (`paper/main.tex`) and row
   `source_pdf` (`paper/figs/out/q_curve.pdf`) are repo-root-relative POSIX
   paths. `source_pdf` must equal the resolved primary (first)
   `\includegraphics` asset of the bound float; both `figure` and `figure*`
   floats are accepted, and a multi-graphic float binds its primary graphic.
3. **Metric semantics:** `prose_chars` >= 0; `panel_width_fraction` in `(0, 1]`;
   `panel_gutter_cm` >= 0, where `0.0` is the single-panel / not-applicable
   sentinel and composites report the minimum **internal** (within-image)
   inter-panel gap in cm (not the inter-image gap); `panel_vertical_alignment`
   is `center|top|bottom` with `center` used for aligned multi-panel figures
   and for single-panel figures; `font_size_pt` is a number > 0 equal to the
   **minimum** effective printed font size in points; `palette` is lowercase
   snake_case with Okabe-Ito spelled `okabe_ito`
   (`editorial|okabe_ito|nature|acl`). Single-panel `panel_gutter_cm: 0.0` is
   accepted as not-applicable by `audit_figure_depth_with_style`, while small
   positive gutters still raise `cramped_panel`.
4. **Checksum canonicalization:** `checksum_sha256` is 64 lowercase hex of
   SHA-256 over the UTF-8 bytes of the row JSON object with `checksum_sha256`
   removed, serialized as compact JSON with object keys sorted
   lexicographically, no whitespace, shortest round-trip floats
   (`serde_json` `float_roundtrip`), and standard minimal string escaping
   (ASCII never `\u`-escaped). Reference vector (row without checksum):
   `{"figure_label":"fig:q-curve","measured_at":"2026-12-20T00:00:00Z","measurement_method":"pymupdf-drawings-and-text-spans","measurement_tool":"pymupdf","measurement_tool_version":"1.24.10","metrics":{"caption_dependent":false,"font_size_pt":7.5,"palette":"editorial","panel_gutter_cm":0.353,"panel_vertical_alignment":"center","panel_width_fraction":0.904,"prose_chars":88},"source_pdf":"paper/figs/out/q_curve.pdf","source_pdf_sha256":"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"}`
   -> `c3d2bc4e936650efb1cfbbe4b097dd4eb8744a96017fd016eb32aa427ec4d140`.
   The knowledge-restored draft row `fig:decomp`
   (`reports/figure_measurements_draft_20261221.json`, claimed
   `a46f3bade19e3ba5fb83c217526786c7ba98b42cac0946b0e95cfe3271132a8c`) reproduces
   the same canonical JSON and checksum (`contracts/paper_figure_measurements_v1.json`
   `draft_cross_check`, asserted by the contract guard test).

Rows require `figure_label`, `source_pdf`, `source_pdf_sha256`,
`measurement_tool`, `measurement_tool_version`, `measurement_method`,
`measured_at` (RFC3339 UTC, zero offset), `metrics`, and `checksum_sha256`;
unknown or self-reported keys (`verdict`, `status`, `passed`, `verified`) are
rejected. Validation is Rust-only (no Python runtime dependency) and consumes
only persisted deterministic JSON; it hard-binds each accepted row to the live
PDF SHA-256 and rejects duplicate labels, vector floats, main_dir-relative
`source_pdf`, wrong `manuscript`, checksum mismatch, and stale bytes. When both
a validated sidecar row and a `.tofu/figure_audits.json` receipt exist for the
same float, the **sidecar wins**: the receipt only binds `asset_sha256` and
carries self-reported measurement values with no row-level checksum, whereas
the sidecar also carries a canonical row checksum and manuscript binding.
Receipts remain a hash-bound fallback for figures not covered by a valid
sidecar; neither format's self-reported numbers can prove measurement
provenance by themselves.

**Verification:** `tofu-paper` unit tests in `figure_measurements.rs` cover the
checksum reference vector, strict schema/self-report rejection, metric bounds,
UTC validation and missing/symlink/repo-root-only fail-closed behavior;
`project_overview::tests::pdf_figure_measurement_sidecar_verifies_and_fails_closed`
covers valid sidecar verification (no `figure_quality_unverified`, green), and
`figure`/`figure*` and primary-graphic binding, and missing, repo-root-only,
main_dir-relative `source_pdf`, wrong hash, bad checksum, wrong `manuscript`,
self-reported verdict, and stale-PDF rejection;
`tofu-research` style tests cover the `0.0` single-panel gutter sentinel versus
`cramped_panel` for a small positive gutter and the measured defect findings.
Receipt negative tests cover unknown/missing fields, invalid schema values,
symlinks/traversal/suffix lookalikes, label mismatch (including an adversarial
`fig:TOTALLY_OTHER` receipt with `text_overlaps=9/graphic_overlaps=9/edge_clipped=true/t2i_assisted=true`),
defect blocking, partial multi-graphic floats, multi-graphic defect
aggregation (including defects on the non-first graphic), role/palette
mismatch fail-closed, main_dir-before-root order, and sidecar-over-receipt
precedence.

## Multi-model CCF-A panel gate, content-addressed figure receipts & T2I hybrid workshop (2026-12-21)

**Problem:** Real research manuscripts using external matplotlib/SVG/hybrid PDF
figures were permanently marked `figure_quality_unverified` -> `red` by
`project_overview::audit_overview_figures` because it only parsed inline
`\begin{tikzpicture}` bodies; `paper_audit` omitted `mutool` graphic overlaps,
`paper_depth`, and `figure_depth_audit`; cached Paper Mode reviews omitted
`review_decision` (forcing permanent `amber`); and no review path enforced
unbiased multi-model CCF-A acceptance or non-linear rollback / restart-from-scratch.

**Decision:**
- **Content-addressed figure audit receipts (`packages/tofu-paper/src/figure_audit_receipt.rs`)**:
  `paper_figure` (`render_spec`, `render_svg`, `render_html`, `inspect`) measures
  compiled figures with Poppler (`pdftotext -bbox-layout`), MuPDF
  (`mutool draw -F svg` graphic overlaps), and pure-Rust PNG edge-clipping QA,
  persisting SHA-256-bound entries to `.tofu/figure_audits.json`
  (`tofu.paper.figure-audits/v1`). `inspect` records the declared canonical
  role (`concept_hero`, `method_diagram`, `result_chart`, `other`) or compatible
  figure-kind alias instead of coercing hints to `result_chart`; omitted hints
  keep the legacy `result_chart` default. `project_overview::audit_overview_figures_with_receipts`
  verifies the live on-disk asset's SHA-256 and exact TeX float label before
  trusting any receipt; mutated, unlabeled, or unmeasured assets fail closed as
  `unverified`.
- **Organic T2I + pure-vector figure workshop**: `figures.rs` adds
  `illustrated_hero`, `illustrated_contrast`, `annotated_graphic`, optional
  `visual_asset`/`hero_visual_asset` on `concept_hero`, and
  `build_t2i_illustration_prompt` (strict zero-text constraint harmonized to
  palette hexes). `tofu-media-studio` adds pure-Rust `prepare_paper_illustration_png`
  (border white flood-fill + tight content crop) and adapter support for
  `background` / `aspect_ratio`. `paper_figure` wires `generate_illustration`,
  `render_svg`/`render_html` (`figure_render.rs` with auto-inlined workspace
  PNG data URIs), `inspect`, and workspace asset staging under `openin_any=p`.
- **Unbiased multi-model CCF-A panel & non-linear iteration (`packages/tofu-research/src/research/iteration.rs`, `packages/tofu-core-rs/src/engine/tools/paper_panel.rs`)**:
  `paper_panel_review` auto-selects distinct creator/model families via
  `StorageProviderResolver::resolve_diverse_review_panel_routes` (excluding the
  author model when independent routes exist, attaching contact sheets to
  vision-capable reviewers), grades against official CCF-A venue scales,
  writes SHA-256-bound `.tofu/paper_panel_review.json` + `.tofu/paper_iteration_ledger.json`,
  and routes non-linearly (`polish_writing_and_layout`, `upgrade_figures_and_visuals`,
  `expand_survey_and_positioning`, `run_experiments_or_deep_analysis`,
  `reframe_novelty_and_method`, or `restart_from_scratch` archiving the generation
  with a post-mortem). `paper_novelty_audit` combines OpenAlex + arXiv taxonomy
  queries with independent-model `novelty_engine` adversarial prosecution.
- **22-Paper CCF-A Best/Outstanding/Oral Publication-Craft & Anti-AI-Slop Gates (`contracts/paper_craft_exemplars_v1.json`, `docs/PAPER_CRAFT_EXEMPLARS.md`, `packages/tofu-research/src/research/exemplar_study.rs`)**:
  - `exemplar_study::audit_publication_craft` derives every threshold directly from 22 real 2024–2026 ICML/NeurIPS/ICLR/ACL Best/Outstanding/Oral papers (zero arbitrary tuning knobs), blocking: oversized/cluttered abstracts (`>261` printed words via `count_printed_abstract_words` which counts math tokens, `>12` numbers, `>2` `\textbf`, any `\texttt` or p-value, `>10` inline `$...$` spans), experiment-log numeric recitation prose (`>12/100w` body or `>22/100w` Experiments, `>12` inline `->`/`\to`, `>=3` repeated numeric-range slogans), spacing cramming hacks (`\textfloatsep < 8pt`, `\arraystretch < 0.90`, `>=6` negative `\vspace`), inline/external table cramming (`\scriptsize`/`\tiny`, `A/B` multi-method rows, `>16%` slash cells, mid-table schema switches), crushed `(1)(2)(3)+(i)(ii)(iii)` conclusions, and squeezed `<0.85\textwidth` `figure*` floats.
  - `paper_audit` (`packages/tofu-core-rs/src/engine/tools/paper_studio.rs`) now extracts all inline `\begin{table}`/`\begin{table*}` blocks from non-appendix sections into `booktabs_table_quality_audit_in_project`, reads `depth_audit["total_body_words"]`, runs `audit_publication_craft`, checks that EVERY main-body `\includegraphics` graphic carries a fresh SHA-256 receipt in `.tofu/figure_audits.json`, and promotes `figure_style_audit.blocking_errors` (including `ai_slop_kpi_dashboard`, `unicode_math_hack`, `fake_qualitative_axis`, `unformatted_ascii_math`) to blocking `errors`.
  - `paper_panel_review` (`packages/tofu-core-rs/src/engine/tools/paper_panel.rs`) attaches crisp 4-page-per-sheet high-res sheets covering ALL main-body pages (Pages 1–9) plus up to 8 figures to vision reviewers and the Senior Area Chair, supports `action='study_exemplars'` (22-paper contract + optional pure-Rust arXiv `.tex` e-print craft study), hard-blocks `accepted_ccfa` on any blocking craft, figure-coverage, or figure-style error, and emits `rebuild_contract.json` + `.tofu/paper_exemplar_dossier.json` on `action='restart_from_scratch'`.
- **Unified readiness & prose lint**: `project_overview.rs` projects verified
  `.tofu/paper_panel_review.json` into `SubmissionReadiness.multi_model_panel`,
  fixes `apply_manuscript_review` decision extraction, and feeds `.aux` into
  `compute_venue_gate`. A panel receipt is version- and venue-bound: it applies
  only when its `pdf_sha256` matches the live PDF, the source is not newer than
  that PDF (`pdf_is_stale=false`), `manuscript_rel_path` identifies the current
  manuscript, its venue matches the resolved target family/year, and its
  consensus decision is recognized and internally coherent (accepted requires a
  positive normalized decision, unbiased multi-model independence with ≥2
  models/families, empty gaps, zero fatal flaws, zero rejecting reviewers).
  Four-digit and two-digit/apostrophe editions (`ICML 2026` / `ICML'26`,
  `AAAI 2027` / `AAAI-27`) normalize to the same year, and `meta.year` supplies
  the target edition when the venue label omits it; a stale venue year never
  verifies. Unknown decisions, wrong-manuscript/legacy empty-identity receipts,
  and stale receipts never verify; full and summary analysis apply the same
  review fields, including the panel-overridden `review_score` on the compact
  project summary. `writing_craft::lint_academic_prose` additionally flags
  leaked lab-notebook tags (`[MS1]`, `[AUD §4]`), repo `file:line` references,
  and oversized `>261` printed-word or `\textbf`-spammed abstracts.

## Model & dataset frontier currency gate (`contracts/experiment_frontier_v1.json`, 2026-12-23)

**Problem:** Agents routinely selected main-experiment models solely from stale local disk caches (e.g., mid-2024 `Qwen2.5-7B`, `Meta-Llama-3.1-8B`, `Gemma-2-9B`) and legacy-only benchmarks (`HotpotQA` 2018 + `MuSiQue` 2022) when targeting 2026–2027 CCF-A venues, even though newer same-size open-weight generations (`Qwen3`/`Qwen3.5`, `Gemma-3`/`Gemma-4`, `Ministral-3`, `Olmo-3`) and contemporary peer benchmarks (`ToolHop`, `FRAMES`, `BrowseComp`, `MCP-Bench`) were publicly available. Because `pre_writing_gate` counted families without checking release generations, `paper_audit` emitted it only as passive telemetry, and `paper_panel_review` neither audited currency deterministically nor instructed reviewers to penalize stale models/datasets, stale experiments sailed through to `accepted_ccfa = true`.

**Decision:**
- `contracts/experiment_frontier_v1.json` (guarded by `packages/tofu-paper/tests/experiment_frontier_contract.rs`) is the single machine-readable authority for official model lineage release dates/supersession and benchmark vintages/modern peer complements, overlaid dynamically with live peer-paper models and datasets extracted from `.tofu/peer_experiment_frontier.json` and `.tofu/paper_novelty_audit.json`.
- `tofu_research::research::pre_writing_gate` upgrades `audit_pre_writing_readiness` to 6 pillars, adding **Pillar 6: Model & Dataset Frontier Currency** (`pre_writing.superseded_main_backbones`, `pre_writing.peer_model_lag`, `pre_writing.legacy_only_benchmarks`). Scanning strips LaTeX comments, `Related Work`, `Limitations`, `Future Work`, `Ethics`, and bibliographies so citing a modern model or dataset in Related Work or deferring it to Future Work cannot bypass the gate; non-LLM papers with 0 detected LLM models do not false-positive.
- `paper_audit` (`paper_studio.rs`) and `paper_panel_review` (`paper_panel.rs`) hard-block (`ready_for_submission = false` / `accepted_ccfa = false`, routing `next_action = run_experiments_or_deep_analysis`) on any `currency_blocking_gaps`, inject the deterministic currency report into reviewer and Senior Area Chair prompts, and explicitly instruct reviewers to penalize superseded backbones and legacy-only benchmark suites.
- `paper_novelty_audit` writes `.tofu/peer_experiment_frontier.json`, `research_survey_map.rs` / `research_pipeline.rs` extract `models_and_scales` alongside `evaluation_tasks`, `novelty_engine::extract_assumption_landscape` aggregates `peer_models_and_scales`, and Foundry protocol drafting (`records_action::draft_messages`) mandates checking recent peer papers' models and datasets before freezing a protocol.

**Alternatives considered:** Relying solely on LLM reviewer prompts failed in production (reviewers still awarded 10/10 to 2024 models on 2018/2022 datasets). Relying solely on a static model list would rot in future years; combining the versioned contract with live peer-paper frontier extraction from `paper_novelty_audit` and survey `method_matrix` keeps the gate deterministic today and self-updating across future conference cycles.

## Paper pipeline reliability hardening (2026-12-23)

**Problem:** Production ACL 2027 runs exposed four silent failure modes across the paper quality tools:
1. `paper_panel_review(action="blind_figure_check")` did not filter candidate reviewers by `model_supports_vision` and ignored the `used_vision` flag, allowing a text-only model to grade figures blindly (`1.0/10`) after silently dropping the attached PNG.
2. When a vision-capable reviewer returned `ProviderOutcome::Completed { text: "" }`, `paper_panel::call_resolved_model_json` fed an empty snippet into `json_repair` without the original manuscript prompt, causing models to return valid `1.0` placeholder JSON stating `"no manuscript was provided"`, and `local_cli` failover lacked the same placeholder guard.
3. `paper_domain::http_get_bytes` built a bare `ureq::AgentBuilder` that bypassed `HTTPS_PROXY` / `HTTP_PROXY` (causing OpenAlex/arXiv lookups in `paper_novelty_audit` to return `0` hits in proxied environments), and `run_paper_novelty_audit` allowed an empty-retrieval prosecutor to emit `collision_severity = "fatal"`.
4. `pre_writing_gate::audit_pre_writing_readiness` scanned raw `data/*.json` strings verbatim, so third-party paper titles (e.g., an audited arXiv corpus containing `"MMLU-Pro"` in a paper's title) falsely triggered `pre_writing.legacy_only_benchmarks`.

**Decision:**
- `paper_panel.rs`: `blind_figure_check` filters HTTP candidates strictly by `model_supports_vision`, rejects any verdict where `used_vision == false` or `is_missing_image_placeholder` matches, and returns an explicit error instead of a bogus `1.0` when no vision auditor succeeds.
- `paper_panel.rs`: `call_resolved_model_json` retries empty vision completions once as text-only with the full `user_prompt`, never enters `json_repair` with empty text, widens `json_repair` draft context to 16,000 chars with a dedicated repair system prompt, and enforces `is_missing_manuscript_placeholder` across both HTTP and `local_cli` failover paths.
- `paper_domain.rs`, `paper_panel.rs`, `novelty_engine.rs`: route `http_get_bytes` through the shared network authority (`tofu_core_utils::network_auth::sync_http::SyncHttpClient`, honoring `ProxyEnvironment`), add a relaxed 4-keyword OpenAlex fallback query plus local `.bib` neighbor fallback (`retrieval_degraded: true`), and downgrade prosecutor `fatal` collisions under degraded retrieval to `inconclusive`.
- `pre_writing_gate.rs`: sanitize nested record-array free-text fields (`title`, `abstract`, `raw_text`, `prompt`, `response`, `bibtex`, etc.) in `data/*.json` via `sanitize_json_for_empirical_currency` before scanning for benchmark/model currency signals.

**Alternatives considered:** Leaving proxy routing per-tool (violates `docs/NETWORK.md` shared network authority); disabling `data/*.json` scanning entirely (would miss real model/benchmark declarations in experimental result summaries); filtering only `1.0` scores in `paper_panel_review` (would hide genuine `1.0` scientific rejections instead of detecting missing-manuscript/missing-image placeholders specifically).

## Dual-channel visual figure jury & autonomous 4-stage figure workshop (2026-12-23)

**Problem:** Single-shot figure authoring and disconnected `blind_figure_check` (single-model `break`, ignored `aesthetic_restraint_10`, and `.tofu/blind_figure_audit.json` never enforced in `paper_panel_review` or `paper_audit`) allowed mediocre or paper-misaligned figures through whenever static overlap checks passed.

**Decision:**
- Added `contracts/paper_figure_exemplar_pack_v1.json` (Qiguang Chen first-author visual style pack + empirical dual-channel visual jury bars, guarded by `packages/tofu-paper/tests/paper_figure_exemplar_pack_contract.rs`) and `tofu_paper::figure_visual_audit_receipt` (`.tofu/figure_visual_audits.json`, SHA-256-bound and tamper-checked by recomputing judge consensus).
- Upgraded `paper_figure` (`action="workshop"|"exemplar_pack"|"export_pptx"|"visual_audit"`) and `research_document`'s `visuals` stage to run the zero-human-intervention 4-stage workflow (divergent K-candidate generation -> Qiguang-Chen-anchored visual redraw -> independent multi-model Vision Jury region-level `PartSelectionPlan` synthesis -> dual 0-raster vector `.pdf` + native editable OOXML `.pptx` export via `tofu_media_studio::slides::figure_pptx`).
- Upgraded `paper_panel_review(action="blind_figure_check")` to run multi-model dual-channel visual auditing (blind 15s comprehension + aesthetic craft + paper-grounded faithfulness + exemplar alignment) and wired `.tofu/figure_visual_audits.json` as an auto-executed, hard-blocking acceptance gate in `paper_panel_review(action="review")` (and blocking on failed/stale receipts in `paper_audit`). See `docs/PAPER_FIGURE_WORKSHOP.md`.

## Paper Production Pipeline v2: Scientific Bar, Adversarial Proof Stress-Test, Four-Way Source Resolution & Strategic Pivot Advisor (2026-12-24)

**Problem:** Multi-round production ACL 2027 runs exposed four end-to-end pipeline bottlenecks that wasted expensive 4-model panel rounds even after layout, craft, visual jury, and model/dataset currency gates all passed:
1. **Late discovery of formal counterexamples**: Manuscripts with `\begin{theorem}`/`\begin{proposition}` went straight from drafting into 4-model panel reviews, discovering small-graph or numeric counterexamples (disjoint chains, shared-child roots, absolute vs. relative attenuation, single-edge layer shifts) one round at a time.
2. **Pre-writing causal & iso-cost blind spots**: `pre_writing_gate` verified model/dataset currency (Pillar 6) and ablation counts, but did not check before drafting whether efficiency/latency claims reported actual execution costs (wall-clock latency, tokens, FLOPs), whether a named headline mechanism tied a trivial substitute (e.g., uniform FIFO), or whether all external baselines were custom reimplementations without official fidelity checks.
3. **Silent `source_value_count = 0` in four-way reconciliation**: `paper_studio::run_paper_audit` resolved `source_files` only against `workspace` rather than trying `project_dir` first, silently ignoring `NotFound`, while `paper_panel::run_paper_panel_review` hardcoded `&[]` for source blobs so reviewers and the Area Chair always saw `source_value_count: 0`; JSON `[0, 1]` ratios also did not automatically ground `×100` manuscript percentages.
4. **No strategic separation between craft debt and scientific stalls**: When a paper cleared every craft, figure, and currency bar yet stalled on novelty or causal attribution, `paper_panel_review` returned generic `run_experiments_or_deep_analysis` without distinguishing proof repair, thesis re-anchoring, baseline/iso-cost verification, or algorithmic redesign.

**Decision:**
- **Pillar 7 Scientific Bar (`tofu_research::research::pre_writing_gate::audit_scientific_bar`)**: Upgrades `pre_writing_gate` to 7 pillars (and scans 1 nested level under `data/` and `results/`). Blocks efficiency/latency claims lacking non-abstract execution-cost metrics (`scientific_bar.efficiency_claim_without_execution_cost`) and surfaces actionable warnings/prescriptions for inert named mechanisms tying FIFO/uniform (`scientific_bar.inert_named_mechanism`) and reimplementation-only external baselines (`scientific_bar.reimplemented_baselines_only`).
- **Adversarial Formal Theorem & Proof Stress-Test (`tofu_research::research::proof_audit`, `paper_audit(action="verify_proofs")`)**: Extracts every `\begin{theorem|proposition|lemma|corollary}`, linked inline/Appendix `\begin{proof}`, and `\begin{algorithm}` block with a prose-invariant `claims_sha256`. Runs an independent adversarial mathematician model (`paper_panel::run_adversarial_proof_verification`) targeting 2–5 node/numeric counterexamples, assumption sufficiency, and theory-to-algorithm alignment, persisting `.tofu/proof_audit.json`. Verified counterexamples hard-block both `paper_audit` and `paper_panel_review`.
- **`project_dir`-first Four-Way Source Resolution (`paper_studio::resolve_paper_source_path`, `load_paper_source_blobs`, `metric_reconcile::collect_source_numeric_values`)**: Resolves `source_files` under `project_dir` first (confined to `workspace`) with explicit `reconcile.missing_source_file` warnings, auto-discovers `.tofu/metrics_lock.json` or `data/**/summary*.json` in both `paper_audit` and `paper_panel_review`, and indexes both `v` and `v * 100.0` for unit-interval JSON ratios.
- **Deterministic Strategic Pivot Advisor (`tofu_research::research::iteration::diagnose_strategic_pivot`)**: Classifies non-accepted panels into `proof_repair_first`, `craft_visual_or_currency_first`, `thesis_reanchor_to_proven_driver`, `baseline_fidelity_and_isocost`, or `algorithmic_breakthrough_required` using only gate outcomes and panel flaw evidence (zero magic thresholds), surfaced in `paper_panel_review` and persisted into `rebuild_contract.json` on `action="pivot"|"restart_from_scratch"`.

**Alternatives considered:** Adding a separate top-level `paper_verify_proofs` tool would bloat the tool surface instead of extending `paper_audit(action="verify_proofs")` beside `lock_metrics` and `pre_writing_gate`; hard-blocking missing `.tofu/proof_audit.json` on legacy/offline runs without LLM credentials would break offline unit suites, whereas warning on missing/stale receipts and hard-blocking any verified counterexample enforces soundness without breaking offline determinism.

## Paint-order occlusion, fill-rule holes, and fail-closed unverified geometry (2026-12-25)

**Problem:** Legacy `mutool draw -F svg` overlap checks compared axis-aligned graphic bounding boxes against `pdftotext` word boxes without paint order, fill rules, or glyph/stroke geometry. A white patch/legend painted after a label was missed whenever its box contained the word; rotated labels were measured as bloated AABBs; text cut by a `\clip` region or page edge was invisible; `O`/ring inner holes were triangulated as ink (double-counting overlap area and flagging fills, text, or short strokes inside a hole); a visible stroke whose edge crossed glyph ink but whose centerline missed was under-reported; overprinted glyphs merged into one text run escaped cross-glyph checks; slanted/curved strokes, gradient/pattern paints, and masked paints were silently skipped; and a failed/unsupported `mutool` parse either returned `None` or dropped the bad page.

**Decision:** `tofu_paper::document_engine::parse_mutool_svg_graphics` parses the `mutool draw -F svg` paint stream structurally: composed `<g transform>`/group opacity/clip/mask stacks, clipPath shapes flattened to polygons, `<use data-text>` glyphs resolved through `<defs>` `<path>` or `<g>` outlines, and every painted element assigned a shared paint-order index. `audit_pdf_graphic_overlaps` is paint-order, fill-rule and visible-ink aware:
- **Fill-rule holes (`fill_rule` / signed triangles)**: nested contours are classified per contour (even-odd nesting depth; non-zero ancestor winding) into `+1` filled / `-1` hole triangles, and intersections multiply signs so holes are not ink and overlap area is never double-counted (`ratio=2` gone). Glyph `<use fill-rule>` falls back to the glyph definition (default nonzero), and clipped containment uses the same rule.
- **Occlusion / text-graphic (`graphic_text_overlaps`)**: solid fills/images painted *after* text covering glyph ink are blocking; a fill painted before text that partially overlaps a label is blocking unless it is the label's own backdrop (run center inside the painted region under the fill rule), which covers value labels over adjacent bars without flagging cards/panels. Horizontal and vertical stroked lines are reconstructed from actual `stroke-width`, dash pattern, active clip regions/page bounds, minus later opaque fill backing masks (visible ink), and tested against glyph ink with zero area threshold — any positive visible-edge intersection counts (the `2.7` edge overlap is a true positive, not a false positive), while tangent/zero-area contact is not.
- **Text-text (`text_text_overlaps`)**: any two painted glyphs on a page whose ink outlines intersect are blocking, including glyphs chained into the same painted run (overprinted/duplicate glyphs) as well as distinct runs; positive gaps (e.g. 0.072 pt near-neighbor) are not overlaps. No `0.5 pt^2` area threshold is applied: tiny real ink intersections (e.g. ~0.028 pt^2) are reported.
- **Clipping (`graphic_text_clipped`)**: glyph ink is tested against every active clipPath region (axis-aligned rect exact, polygon winding/edge intersection for curves/polygons) and page bounds; partial/full cut labels are blocking findings.
- **Raster layering (`graphic_graphic_overlaps`)**: only a raster painted after overlapping vector/raster art outside an enclosing backdrop card is flagged.
- **Fail closed (`pdf_graphic_geometry_unverified`)**: missing/unsupported SVG geometry, text without extractable glyph outlines, slanted/curved stroked paths, non-solid stroke paints, pattern/gradient fills, or masked fills/text overlapping text bounds return `passed: false, unverified: true` instead of silently passing. A single bad SVG page becomes a retained unverified page placeholder without losing sibling pages (even when it is the only page); `parse_mutool_svg_graphics` only errors when no `<svg>` page root exists. Paper Studio's `mutool`, `pdftotext`, `visual_runtime`, `paper_figure`/`inspect`/`paper_compile`/`paper_audit` paths route tool/parse failures through `unverified_*_audit`, and `merge_graphic_audit_into_visual_geometry` / `mark_graphic_geometry_unverified` now propagate `unverified: true` into the visual geometry report.
- **Regressions (synthetic, no paper PDFs)**: `packages/tofu-paper/tests/pdf_occlusion_behavior.rs` compiles synthetic `pdflatex` PDFs (paint order, cards/legends, rotated covers, clip, page edge, fail-closed, slanted plot stroke); `packages/tofu-paper/tests/pdf_geometry_regression.rs` contains minimal desensitized inline SVG/XML fixtures for positive visible-edge vs tangent strokes, same-run overprint vs positive gap, even-odd/non-zero hole fill/text/short-stroke cases without area double counting, gradient/mask/slanted-curve unverified failures, group-defined `<g id="font_*">` glyphs, and retained bad pages.

**Alternatives considered:** Keeping `pdftotext` word boxes for occlusion cannot recover paint order, fill-rule holes or clipped glyph ink and falsely treats word-box containment as safe; banning light fills would miss later-painted white patches entirely. Silently skipping unmeasurable slanted strokes, gradients, or masks preserved green reports but could not certify label visibility, so those cases now fail closed as `unverified`; curved strokes far from any text do not taint an otherwise measured page.

## Paper Production Pipeline v3: Day-1 Frontier Scale Coverage, Deferred Post-Body Float Catch, Explicit AC/Exclusion Routing & Visual Preflight Gate (2026-12-25)

**Problem:** Across a 5-paper ACL 2027 production campaign, four recurring mechanism leaks still surfaced late instead of being caught or honored from Day 1:
1. `paper_panel_review` silently ignored explicit `ac_model` arguments (falling back to auto-selected Area Chairs), lacked `exclude_models` filtering across review/proof/visual pools, and passed `&[]` empty vision paths to `local_cli` failover reviewers/ACs (`local_cli:antigravity`, `local_cli:opencode`).
2. `pdf_layout_physics` caught floats drifting into `References` (`layout.float_in_references`) but missed body floats deferred by LaTeX onto ACL's exempt `Limitations` page (`p.9 > body_end_page`) before `References`.
3. `paper_figure` rejected `file_path`/`figure_path` aliases in `visual_audit`/`inspect`, required inline HTML strings instead of `html_path`/`source_path`, and spent multi-model Vision Jury calls on PDFs that already had deterministic `text_overlaps > 0` or `graphic_overlaps > 0` (e.g., raster `imshow()` heatmaps or `100%` vertical gridlines slicing value labels).
4. `contracts/experiment_frontier_v1.json` lacked 2026 frontier closed-source lineages (`gpt-6.1-terra`, `gpt-6.3-astra`, `gemini-4-helium`, `gemini-4-neon`, `claude-sonnet-5`) and scale-tier metadata (`small_open` / `large_open` / `frontier_closed`), so `pre_writing_gate` never warned before drafting when an LLM paper evaluated exclusively `<=14B` open-weight checkpoints.

**Decision:**
- **Explicit `ac_model`, `exclude_models`, singular `model`, and `local_cli` vision sheets (`paper_panel.rs`, `visual_runtime.rs`, `paper_figure_workshop.rs`)**: `paper_panel_review` strictly prioritizes explicit `ac_model` (or `chair_model`) across both HTTP OAuth/API and `local_cli` routes before auto-failover; `exclude_models` filters HTTP and `local_cli` pools uniformly across `paper_panel_review`, `paper_audit(action="verify_proofs")`, `paper_figure(action="visual_audit")`, and `paper_figure(action="workshop")`; and `collect_manuscript_vision_images` retains its rendered sheet/figure `TempDir` so `local_cli` reviewers and Area Chairs inspect real page sheets and figures.
- **Invariant 1b `layout.float_past_body_end` (`tofu-paper::pdf_layout_physics`)**: Blocks any non-appendix float rendered on page `> body_end_page` before References/Appendix, catching deferred ACL Page-9 floats deterministically.
- **`paper_figure` ergonomics & deterministic preflight gate (`paper_studio.rs`, `paper_figure_workshop.rs`)**: Accepts `file_path`/`figure_path` alongside `path` and workspace-confined `html_path`/`svg_path`/`source_path` in `render_html`/`render_svg`; runs a fail-fast `pdftotext` + `mutool` preflight inside `visual_audit` (overridable via `skip_preflight=true`) before invoking vision judges, emitting targeted pure-vector `patches.Rectangle` / gridline-overlap hints; and encodes the empirically verified directional-spine, collision-free bar, and pure-vector heatmap grammar directly into `contracts/paper_figure_exemplar_pack_v1.json` and `figure_workshop.rs`.
- **Day-1 scale-tier coverage (`contracts/experiment_frontier_v1.json`, `pre_writing_gate.rs`)**: Adds factual `scale_tier` (`small_open` | `large_open` | `frontier_closed`) and 2026 frontier lineages (`gpt-6-frontier`, `claude-5-frontier`, `gemini-4-frontier`, `qwen3.5-large`, `gemma-4-large`, `olmo-3-large`) and emits a non-blocking `scientific_bar.small_scale_open_only` Day-1 advisory/prescription when only `small_open` backbones are detected.

**Alternatives considered:** Hard-blocking `small_scale_open_only` in `pre_writing_gate` would reject legitimate resource-scoped small-LM papers without a frontier API budget; emitting a structured Day-1 advisory/prescription preserves offline determinism while alerting authors before drafting.

## Paper Optimization Engine v4: Consensus Issue-Ledger Lifecycle, Independent SAC Adjudication, Cross-Table Reconciliation, CS-Scoped Novelty Retrieval & Parallel Grounded Visual Auditing (2026-12-26)

**Problem:** Across 81 multi-model panel rounds on five ACL 2027 manuscripts, six systemic optimization bottlenecks repeatedly stalled convergence and distorted reviewer verdicts:
1. **Zombie issue ledger & unilateral cosmetic veto (`iteration.rs`, `paper_panel.rs`)**: `sync_from_panel_receipt` deduplicated only by exact 48-character prefix, growing ledgers to 111–277 duplicate issues; `format_rebuttal_prompt_block` always injected the oldest 12 Round-1 issues ahead of the manuscript text, anchoring reviewers on obsolete Round-1 flaws; `apply_resolutions` applied all reviewers' verdicts sequentially (last-writer-wins plus unilateral single-reviewer `rebuttal.unresolved_cosmetic` blocking even when 2/3 reviewers marked an issue resolved); `weakest_sections` lookup compared formatted `"abstract (6.0/10)"` strings against raw `"abstract"` keys; and `pivot`/`restart_from_scratch` never archived/reset `.tofu/issue_ledger.json`.
2. **Reviewer-1/SAC double-voting & unilateral fatal-flaw veto (`paper_panel.rs`, `iteration.rs`)**: When explicit reviewer `models` were supplied without `ac_model`, `candidates` was clamped to `requested_models.len()`, starving `sac_order` of distinct model families and forcing Reviewer 1 to act as Senior Area Chair on all five papers. Simultaneously, `evaluate_multi_model_panel` unioned every single reviewer's raw `fatal_flaws` into panel-wide blocking flaws even when the SAC explicitly dismissed a lone reviewer's misread.
3. **Cross-table 2-decimal percentage drift (`metric_reconcile.rs`)**: `reconcile_manuscript_four_way` only checked `>=3`-decimal numbers, missing 2-decimal percentages (`53.64%` vs `54.91%`) and direct Main-Body vs. Appendix table contradictions under identical column schemas.
4. **Unfiltered cross-domain OpenAlex noise & over-constrained arXiv queries (`paper_panel.rs`)**: `fetch_openalex_neighbors` lacked Computer Science field filtering (flagging astrophysics/literature/neuroanatomy works as missing ACL references), while `fetch_arxiv_neighbors` AND-joined up to 6 words including filler terms, yielding 0 hits and injecting `retrieval_degraded` receipts into reviewer prompts.
5. **Truncated 14k-char figure audit context & serial figure auditing (`paper_figure_workshop.rs`, `paper_panel.rs`, `paper_studio.rs`)**: `blind_figure_check`, auto visual audits, and `workshop` truncated manuscript excerpts to 14k chars (cutting off Experiments/Tables and causing false-positive `factual_mismatch` verdicts), and `run_manuscript_visual_figure_audit` audited figures serially.
6. **Redundant unchanged-PDF re-paneling & transient pivot diagnosis (`paper_panel.rs`, `iteration.rs`, `paper_verification.rs`)**: Re-invoking `paper_panel_review` on byte-identical PDFs burned full 4-model panel rounds, and `strategic_pivot_diagnosis` was omitted from persisted `.tofu/paper_panel_review.json` and `verifyPaper` output.

**Decision:**
- **Consensus issue-ledger lifecycle & de-anchored blind review (`iteration.rs`, `paper_panel.rs`)**: Added `PaperIssueStatus::Superseded`, `last_seen_at_ms`, semantic content-token deduplication (`issues_semantically_overlap`), multi-reviewer majority adjudication in `apply_resolutions`, `reconcile_stale_issues` on new PDF hashes, deterministic `action="triage_ledger"`, ledger archive+reset on `pivot`/`restart_from_scratch`, newest-fatal-first prompt ordering injected *after* `--- MANUSCRIPT TEXT ---`, and fixed the `section_mean_scores` lookup bug.
- **Independent SAC pool & SAC-adjudicated fatal flaws (`paper_panel.rs`, `iteration.rs`)**: `paper_panel_review` resolves a full diverse SAC candidate pool even when explicit reviewer `models` are given (prioritizing creator families absent from the reviewer roster first, then untried models, then non-R1 fallbacks). `evaluate_multi_model_panel` builds panel-wide `fatal_flaws` from SAC-confirmed flaws plus reviewer flaws corroborated by `>= 2` independent reviewers (preserving uncorroborated lone objections on `reviewers[i].fatal_flaws` without granting a unilateral veto). Persists `strategic_pivot_diagnosis` inside `MultiModelPanelReceipt` (including new `MetricConsistencyAndReconciliationFirst` and expanded headline-vs-evidence framing mismatch detection), exposes it in `verifyPaper`, and short-circuits unchanged-PDF reviews unless `force=true` or new `responses` are supplied.
- **2-decimal percentage & Main-vs-Appendix cross-table reconciliation (`metric_reconcile.rs`)**: Extends Abstract and Figure checks to `>=2`-decimal percentages (excluding standard `5%` integer ticks) and adds `detect_main_vs_appendix_table_contradictions` over exact-schema main-body vs. appendix tables.
- **CS-scoped novelty retrieval (`paper_panel.rs`)**: Scopes OpenAlex queries with `primary_topic.field.id:17` and arXiv queries with CS categories + top-4 non-stopword terms (including arXiv in relaxed fallback) for CS/AI/NLP/ML/CV venues, and omits `retrieval_degraded` / 0-neighbor novelty receipts from panel prompts.
- **Shared grounded excerpt & parallel visual figure auditing (`paper_studio.rs`, `paper_figure_workshop.rs`, `paper_panel.rs`)**: Extracts one shared `build_figure_grounded_excerpt` (28k head + up to 28k downstream/appendix `\begin{table}` blocks) used across `visual_audit`, `blind_figure_check`, auto visual audit, and `workshop`, and parallelizes `run_manuscript_visual_figure_audit` across figures via `std::thread::scope` with deterministic sequential receipt writes.

**Alternatives considered:** Deleting `issue_ledger.json` automatically every round would lose diff-bound anti-cosmetic enforcement across genuine rebuttal turns, whereas semantic dedup + majority adjudication + stale-issue superseding preserves accountability without Round-1 anchoring. Dropping `fatal_flaws` from lone reviewers completely would hide useful minority critiques; retaining them on `reviewers[i].fatal_flaws` while gating acceptance on SAC-confirmed or corroborated flaws preserves full audit visibility without unilateral misread vetoes.

## Verification

`cargo test --locked --offline -p tofu-research proof_audit`, `cargo test --locked --offline -p tofu-research pre_writing_gate`, `cargo test --locked --offline -p tofu-research metric_reconcile`, `cargo test --locked --offline -p tofu-research iteration`, `cargo test --locked --offline -p tofu-core-rs --lib paper_audit`, `cargo test --locked --offline -p tofu-paper` and `cargo test --locked --offline -p tofu-front-host --test paper_project_overview_route` cover every source rule, graphics resolution, poppler parsing and absence, report shape, dossier budget/content, scaffold slugs, paper-project auto-detection (single/multi-manuscript and non-paper code repo suppression), ETag/304 conditional reads, authz fail-closed 401, confined Range asset serving, and the submission-readiness projection (green/amber/red/unknown from real gates, simulated-review pass-through, override persists without changing red, override route auth/validation/clear). Frontend specs: `frontend/src/features/paper/project-paper-showcase.test.ts` covers readiness pills/panels, unknown-not-green, the force-submit confirm/reason flow, and cancelled/empty-reason no-op. Regression neighbors: `packages/tofu-paper/` and `packages/tofu-front-rs/host/tests/`.

## Shared legends and table-local attribution

Center a shared horizontal key over the **complete panel group**, including
outer tick labels and titles. The PGFPlots multipanel renderer anchors it to
`current bounding box.north` after the group, not to an individual axis.
HTML line, bar and Pareto blueprints share identical keys across panels and
center each wrapped row using the rendered widths. Different encodings keep
panel-local keys. The visual jury checks horizontal drift on the final crop;
intentional side legends are not horizontal keys.

Give each borrowed baseline a verified `rows[].citation` in `paper_table`
(or a printed citation next to the method in hand-written TeX), even if cited
in prose. Cite the underlying method and label adaptations and reruns; a
citation does not imply the scores came from that publication. The booktabs
audit blocks recognizable venue/year method rows without a printed citation
in that row (`table_missing_row_citation`). It cannot infer authorship from a
bare name; reviewers must check unstamped methods and source correspondence.
