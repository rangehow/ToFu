---
name: document-pipeline
description: Tofu-native research-to-paper workflow on the current Rust stack: build a parsed paper corpus → produce_research (harvest → survey → ideate → evaluate → publish) → frozen-protocol experiments in Research Foundry → LaTeX draft with paper_build/paper_check/paper_review gates and verified citations → conference slides. Use for 论文写作/paper drafting, 文献调研到论文全流程, 找研究方向/新问题/新方法, or polishing a paper for ACL/EMNLP/ICLR/NeurIPS/ICML.
requires_tools: [paper_frame, paper_figure, paper_table, paper_algorithm, paper_compile, paper_audit, paper_panel_review, paper_novelty_audit, generate_image, produce_research, produce_slides, paper_import_arxiv, paper_cite_search, paper_build, paper_check, paper_review, research_workspace, research_document, web_search, run_command, read_files]
---

# Research-to-Paper Workflow (current Rust stack)

Authority: `docs/RESEARCH_CYCLE.md` (discovery chain, experiment validity),
`docs/DOCUMENT_PIPELINE.md` (end-to-end native paper pipeline),
`docs/CCFA_CORPUS_ANALYSIS.md` (empirical standards from 127 high-citation
CCF-A LaTeX sources), `docs/PAPER_QUALITY.md` (paper gates),
`docs/PAPER_CITATIONS.md` (citation verification). Code:
`packages/tofu-research/src/research/{discovery_lit,document,figures,venue,writing_craft}.rs`,
`packages/tofu-paper/src/{novelty_engine,document_engine,bib_citations,research_pipeline}.rs`,
`packages/tofu-core-rs/src/engine/serve/research_*.rs`.

**Retired paths — do not use:** the historical Python document pipeline CLI and
virtualenv entry points were retired on 2026-12-04.
Official CCF-A venue pin verification and template framing live natively in
`packages/tofu-research/src/research/venue.rs` (`resolve_edition`,
`verify_pinned_archive`, `frame_main_tex`, `frame_fallback_ccfa_tex`); for any
unreleased/unpinned future edition, verify the official CFP directly or pass
`template_draft_on` for a clearly labelled non-submission draft.

## 1. Build the corpus (parsed papers are the entry ticket)

`produce_research` starts from already-parsed papers in the library
(at least three unique arXiv seeds). Discover and ingest them first:

- `web_search` (depth `standard`/`deep`) for field surveys, official sources
  and recent work; `paper_cite_search` (OpenAlex) for scholarly retrieval.
- `paper_import_arxiv` to fetch and parse a paper into the library
  (`parsedText` + hash are pinned at harvest; a changed source refuses the run).

## 2. Direction discovery: harvest → survey → ideate → evaluate → publish

`produce_research {direction, lang, n_ideas, seed_arxiv_ids}` (via
`search_tools("produce_research")` + `execute_tools`) starts a durable run.
With **no seeds**, pass `discovery_target` (3..200) instead: the resident
search job autonomously harvests the field (query rounds + citation graph),
parses papers into the library, and pins the discovered corpus before
harvest. Cross-run portfolio fingerprinting rejects mechanisms already
accepted in earlier runs before judging spends budget on them. A weekly
rolling scan is preconfigured in `evaluations/research-radar/definition.json`:

1. **harvest** — zero-model verification of pinned parsed sources.
2. **survey** — map/reduce/synthesis over the corpus; gaps must cite evidence
   cards bound to exact source spans. Excerpt coverage is not full-text proof.
3. **ideate** — candidates must link a real survey gap, name a failure cause
   and a new invariant, and survive structural gates plus novelty judging
   against retrieved neighbours (parameter-level deltas are capped).
4. **evaluate** — separate judge calls critique the ideas. Evidenced objections trigger
   targeted revision; silence is not resolution.
5. **publish** — survey + accepted/rejected idea artifacts.

Poll the returned `task_id` (`GET /api/v4/research/records/{task_id}`); if a
stage stalls as interrupted, resume it through the research resume endpoint
instead of starting a duplicate run. Novelty/value labels are provisional and
limited to retrieved evidence — they are not proof of conference novelty.

## 3. Experiments: Research Foundry frozen protocols

Accepted ideas become hypotheses only through a frozen protocol
(dataset/split fingerprints, matched budgets, decision rule with direction,
minimum effect and uncertainty multiplier, paired seeds). Run experiments
through the research workspace actions; the server audits reported
observations against the frozen protocol. A compiled PDF or a self-reported
`status=verified` is never scientific support. Refuted hypotheses with scoped
negative results are valid outcomes — do not cherry-pick favourable runs.

Read `comparison_plan` on the workspace. Account for every approved seed
pair at matched per-system cost. Separate the control that could disprove
the mechanism from replication, failure slices and efficiency curves.
Prioritize additional tests by which decision they could change. Unknown
allowances stay unknown. Follow-ups require separate confirmation.

## 4. Write and gate the paper

Two paths:

- **Fixed CCF-A pipeline job** — `research_document {title, direction, idea,
  survey_md, sources_text, references_bib, page_limit, venue_label,
  judge_model?, writer_provider_id?, judge_provider_id?, venue?, venue_year?,
  figures_spec?, tables_spec?, required_arms?, palette?, verify_citations_online?}`
  runs intake (official pinned venue archive verification & extraction) →
  dossier (self-healing retry) → evidence → novelty (arXiv 2025–2026 + OpenAlex
  + BibTeX offline fallback) → outline (7 sections + unified notation glossary +
  Figure 1 spec) → **visuals** (auto-plans & standalone-`pdflatex`-verifies
  pure-vector figures across 12 archetypes, ranked `booktabs` tables, and
  pseudocode with strict numeric provenance) → **scientist-order draft**
  (`method → experiments → introduction → related_work → limitations → conclusion
  → abstract`, with live Symbol & Label Registry, zero-cost LaTeX sanitizer,
  anti-AI-slop + transition-stuffing lint, smart provenance, and 2 repair
  retries) → critique ↔ monotonic revise → **closed-loop render** (auto-repairs
  compile errors / page overruns, `adjustbox` figures, `.log`/`.aux` `FloatBarrier`
  body-page QA, `pdffonts`, `pdftoppm` previews + `pages_sheet.jpg`) → strictly
  style-blind A/B → 3-specialist CCF-A PC review + Senior Area Chair closed-loop
  monotonic convergence → deliver (provenance + ablation completeness +
  OpenAlex/Crossref/arXiv online citation audit).
- **Interactive CCF-A Paper Studio (modeless pure-Rust tools)** — works for any
  model (including fast/lightweight models) without hand-writing LaTeX preambles
  or raw TikZ:
  1. `paper_frame` — scaffolds `main.tex` (authentic ACL/ARR/CCF-A layout + float-hygiene preamble + TikZ/pgfplots/booktabs palette preamble supporting `editorial`|`okabe_ito`|`nature`|`acl`; for ACL/ARR places unnumbered exempt `\section*{Limitations}` & `\section*{Ethics Statement}` after `\label{tofu-pipeline-body-end}`), `refs.bib`, `sections/`, `figures/`, `tables/`, and per-section writing blueprints.
  2. `paper_figure` — unified CCF-A Pure-Vector Figure & Headless Flat-Icon Diagram Studio with 6 modes (grounded in 12 real ICML/NeurIPS/ACL/CHI 2025 Best Paper designs in `docs/PAPER_FIGURE_STYLE_REFERENCE.md`; **NEVER use whole-figure AI-generated 3D clipart or cartoon metaphors in Hero/Method diagrams**):
     - `list_icons`: browse/search the built-in 44-glyph curated 24×24 flat-vector duotone scientific/ML SVG icon library (Flaticon/Lucide/BioRender style; categories `agents`, `control`, `data`, `hardware`, `graph`, `math`, `chart`, `code`; tones `neutral|cobalt|teal|crimson|amber|violet`; embeddable anywhere via `{{ICON:name[:tone][:size_px]}}`).
     - `compose_diagram` (**preferred declarative Hero & Method Composer**): compiles a typed multi-panel `DiagramSpec` (`IconCard`, `EquationCard`, `FlowChain`, `BranchRouter`, `BitRegister`, `MiniBars`, `MetricPills`, `ConnectorArrow`) with crisp flat-vector duotone icons via Headless Chromium into a 0-raster embedded-font vector PDF, runs full visual/graphic/raster-coverage QA, writes `.tofu/figure_audits.json`, and attaches a 200-DPI PNG preview.
     - `render_html` / `render_svg` (**preferred custom Figma/Distill Hero & Worked-Example Composer**): deterministically compiles pure-vector HTML+CSS+inline-SVG compositions (auto-expanding `{{ICON:name[:tone][:size_px]}}` macros!) into embedded-font single-page vector PDFs (`figure_render.rs` + `chrome-headless-shell` with `Inter` + `Latin Modern Roman/Math`), enabling concrete worked examples, mathematical operators, soft restrained pastel cards, hairline strokes, directional flows, and embedded SVG micro-charts. Runs full visual/graphic/raster-coverage QA, writes `.tofu/figure_audits.json`, and attaches a 200-DPI PNG preview.
     - `render_spec` (default): renders pure-vector TikZ/pgfplots archetypes (`concept_hero`, `paradigm_contrast`, `staged_pipeline`, `architecture_flow`, `composite`, `line`, `bar`, `stacked_bar`, `pareto`, `multipanel`, `heatmap`, `radar`, `qualitative_case`) or CSV, compiles standalone `pdflatex`, runs `pdftotext -bbox-layout` + `mutool draw -F svg` graphic-overlap + PNG edge-clipping audits, records `.tofu/figure_audits.json`, and attaches a 200-DPI PNG preview.
     - `inspect`: audits any existing workspace `.pdf`/`.tex`/`.png` figure (including serif/STIX publication matplotlib PDFs), automatically detects embedded raster clipart via `pdfimages -list` (blocking AI-clipart heroes) and raw ASCII math (`<=`, `->`, `||g_`), emits a tamper-proof SHA-256 receipt in `.tofu/figure_audits.json`, and attaches a 200-DPI PNG preview.
     - `generate_illustration`: strictly restricted to genuine qualitative visual/empirical imagery (never generic AI clipart doodles for ML architecture diagrams).
  3. `paper_table` — renders slit-free `booktabs` + `adjustbox` ranked tables (oracle exclusion, thin-spaced `±` std, direction-aware colored deltas, bold-best/underline-second, optional ACL `caption_below`/`footnote`) with `booktabs_table_quality_audit` and auto-attached PNG preview.
  4. `paper_algorithm` — renders balanced `algorithm`/`algorithm*` pseudocode (`Input:`/`Output:`, `▷` comments, complexity footer) or clipped-accent pure-TikZ Key Insight/Takeaway callout boxes (optional standalone PNG preview).
  5. `paper_compile` — auto-sanitizes `sections/*.tex`, compiles locally via multi-pass `pdflatex`/`bibtex`, audits overfull boxes/refs/fonts/true `body_pages`, runs `pdftotext -bbox-layout` + `mutool draw -F svg` graphic-overlap geometry audit + per-page pixel whitespace/column-balance audit + `venue::audit_venue_conformance`, and **auto-attaches a labeled multi-page contact sheet (`pages_sheet.jpg`) to vision**.
  6. `paper_audit` — runs the complete ACL/CCF-A submission readiness suite (syntax, tabular columns, `booktabs` table QA, strict `.bib`-year-only provenance vs. `source_files`, citations, ablation arms, figure QA + SHA-256 `figure_depth_audit`, `paper_depth` volume/substance audit, **blocking `completeness_audit`** enforcing exact full body page fill without Limitations padding, concise Limitations <=280w ICML / <=360w ACL, section-by-section 30-paper Best Paper floors incl. Related Work >=320w & >=8 cites, and substantive >=4-page Appendix covering >=3/4 verification pillars, venue conformance, compiled PDF text + `mutool` graphic overlap geometry audit, expanded anti-AI-slop + anti-lab-notebook/audit-log + concise-abstract lint, empirical depth, main-body figure balance, & orphan floats).
  7. `paper_novelty_audit` — runs live multi-source peer survey completeness checking (OpenAlex + arXiv across direct, mechanism, competing-baseline, survey, and counterevidence queries) + independent-model adversarial novelty prosecution (`novelty_engine`), emitting `.tofu/paper_novelty_audit.json` with `missing_key_papers`, `survey_coverage_ratio`, and sharpest CCF-A kill-switch attacks.
  8. `paper_panel_review` — **the true iteration endpoint**: convenes genuinely independent model families in parallel (excluding the author model when independent routes exist, attaching page contact sheets + figure renders to vision-capable reviewers AND deterministic body-fill/Limitations/section-anatomy/appendix telemetry) + Senior Area Chair meta-review calibrated to official target CCF-A scales (ARR 1–5, ICML/NeurIPS/ICLR 1–10, CVF 5-tier) with mandatory 8-section `section_audits` (`abstract`, `introduction`, `related_work`, `method_and_theory`, `experiments_and_results`, `analysis_and_ablations`, `limitations_and_conclusion`, `appendix`). Blocks `accepted_ccfa` on any deterministic completeness error or any section mean `< 6.5/10`, writes SHA-256-bound `.tofu/paper_panel_review.json` & `.tofu/paper_iteration_ledger.json`, and routes failures non-linearly (`polish_writing_and_layout`, `upgrade_figures_and_visuals`, `expand_survey_and_positioning`, `run_experiments_or_deep_analysis`, `reframe_novelty_and_method`, or `action="restart_from_scratch"`).
  9. For Overleaf remote compilation, `paper_build` / `paper_check` / `paper_review`
     remain available alongside `research_workspace` (`get` / `save_draft`) for
     frozen Foundry protocols.

Frozen-protocol experiments still run through Foundry action tasks;
`research_workspace` draft saves are refused once a workspace carries
evidence (runs/claims/selection are protected fields).

- `paper_scaffold` for a LaTeX skeleton; draft in the project tree.
- `paper_build` to compile through the shared build runner (retained,
  source-pinned receipts); `paper_check` for source/PDF quality rows
  (figures referenced, fonts embedded, overfull boxes, undefined refs).
- `paper_review` to get the structured review dossier; fill every rubric row
  and the claims-audit protocol, then revise against it.
- Citations: `paper_cite_search` / `paper_cite_insert` (DOI/OpenAlex/arXiv
  anchored) and `paper_citation_audit` before delivery. A resolved DOI proves
  the work exists — not that the citing sentence is supported by it.
- No invented numbers: every number in the text must trace to a dossier fact,
  result file or figure caption.

### Human-reader layout & prose standards

- **Single-model runs.** Select Muse Ember 1.1 in the conversation and omit
  `judge_model` for self-review in separate calls. Set `writer_provider_id`
  to `opencode_go` for the OpenCode Go preference. A review by the same model
  cannot certify independent agreement.
- **Study the nearest papers first.** Verify their venue and selection
  evidence. Inspect the actual opening pages, mechanism and strongest
  comparison. Use the [six examples](../../../docs/CCFA_CORPUS_ANALYSIS.md)
  to identify reader questions. Write original prose and draw from the
  project's own evidence. Retain the nearest paper's ID or citation key
  alongside the exact supporting passage in the survey.
- **Check the opening in the PDF.** Follow the same input through the prior
  and proposed operations, show the measured anomaly, or lead with the
  argument if it needs definitions first. Read `overview_page` on the task
  and check the reference, labels and caption at final column width.
  In `paper_figure`, use `label: "fig:overview"` and `wide: false` for a
  single-column `paradigm_contrast`. Give both branches the same input text.

- **Flagship figures belong in the main body:** never banish all figures to the appendix or let oversized `figure*[t]` floats (without `[p]`, height + caption `> \dbltopfraction * \textheight`) stall the entire double-column float queue and defer past References (`main_body_zero_figures`, `oversized_double_column_float`, `deferred_body_figures`, `appendix_figure_dump`). Both `frame_main_tex` and `frame_fallback_ccfa_tex` emit venue-safe float hygiene (`\topfraction`/`\dbltopfraction` = `0.9`, `\floatpagefraction` = `0.85`), and `wrap_figure_float` caps `max totalheight=0.58\textheight,keepaspectratio` on `figure*`.
- **No lonely single-float pages:** avoid bare `[p]` half-empty pages (`lonely_float_page`); pair complementary floats or trim height so text flows underneath.
- **No isolated skinny tables with huge blank margins:** for `<= 4` narrow columns (or tables rendering `< 50%` of `\textwidth`), use single-column `table`, pair consecutive narrow tables side-by-side inside `minipage`s, relax `\scriptsize`/`\tabcolsep`, or stretch cleanly with `tabularx`/`tabular*` + `\extracolsep{\fill}` (`skinny_table_layout`, `consecutive_skinny_tables`, `skinny_rendered_table`).
- **Write for human reviewers, not as an audit log:** lead each section with the intuitive reader takeaway, crisp topic sentences, and clear visual hierarchy. Keep file paths, SHA256 manifests, macro-invocation counts, and checkout provenance disclaimers in a concise reproducibility note or appendix.

## 5. Conference talk

`produce_slides` with the delivered paper as `material` produces a native
editable PPTX with the paper's own figures; do not re-derive numbers from
memory when the manuscript exists.
