---
name: document-pipeline
description: Tofu-native research-to-paper workflow on the current Rust stack: build a parsed paper corpus → produce_research (harvest → survey → ideate → evaluate → publish) → frozen-protocol experiments in Research Foundry → LaTeX draft with paper_build/paper_check/paper_review gates and verified citations → conference slides. Use for 论文写作/paper drafting, 文献调研到论文全流程, 找研究方向/新问题/新方法, or polishing a paper for ACL/EMNLP/ICLR/NeurIPS/ICML.
requires_tools: [paper_frame, paper_switch_venue, paper_figure, paper_table, paper_algorithm, paper_compile, paper_audit, paper_panel_review, paper_novelty_audit, generate_image, produce_research, produce_slides, paper_import_arxiv, paper_cite_search, paper_build, paper_check, paper_review, research_workspace, research_document, web_search, run_command, read_files]
---

# Research-to-Paper Workflow (current Rust stack)

Authority: `docs/RESEARCH_CYCLE.md` (discovery chain, experiment validity),
`docs/DOCUMENT_PIPELINE.md` (end-to-end native paper pipeline),
`docs/CCFA_CORPUS_ANALYSIS.md` (empirical standards from 127 high-citation
CCF-A LaTeX sources), `docs/PAPER_QUALITY.md` (paper gates),
`docs/PAPER_CITATIONS.md` (citation verification). Code:
`packages/tofu-research/src/research/{discovery_lit,document,figures,venue,venue_migrate,writing_craft}.rs`,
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

## 3. Experiments: Research Foundry frozen protocols & Peer-Frontier Currency

Accepted ideas become hypotheses only through a frozen protocol
(dataset/split fingerprints, matched budgets, decision rule with direction,
minimum effect and uncertainty multiplier, paired seeds). **Mandatory Peer-Frontier
Model & Dataset Currency check (`contracts/experiment_frontier_v1.json`)**: before
freezing a protocol or running main experiments, inspect recent 12–18 month peer
papers (`method_matrix.models_and_scales` and `paper_novelty_audit`'s
`.tofu/peer_experiment_frontier.json`) and verify current open-weight releases at
the target parameter scale. NEVER pick superseded 2+ year-old models (such as
`Gemma-2`, `Qwen2.5`, or `Llama-3.1`) merely because old checkpoints happen to
sit on local disk when newer same-size generations exist (`Qwen3`/`Qwen3.5`,
`Gemma-3`/`Gemma-4`, `Ministral-3`, `Olmo-3`, `Llama-4`), and NEVER evaluate
exclusively on legacy pre-2023 benchmarks without pairing at least one
contemporary peer benchmark (`ToolHop`, `FRAMES`, `BrowseComp`, `MCP-Bench`,
`BFCL`, `LiveCodeBench`, `SWE-bench`, etc.). Run `paper_audit(action="pre_writing_gate")`
before drafting; `paper_audit` and `paper_panel_review` hard-block superseded-only
backbones and legacy-only benchmark suites. Run experiments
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
  1. `paper_frame` — scaffolds a new `main.tex` (authentic official kit when present/fetched or venue-matched fallback geometry + float-hygiene preamble + TikZ/pgfplots/booktabs palette preamble supporting `editorial`|`okabe_ito`|`nature`|`acl`; places venue-exempt unnumbered sections after `\label{tofu-pipeline-body-end}`), `refs.bib`, `sections/`, `figures/`, `tables/`, per-section writing blueprints, and `.tofu/paper_exemplar_dossier.json` calibrated to 22 crawled ICML/NeurIPS/ICLR/ACL Best/Outstanding/Oral papers (`contracts/paper_craft_exemplars_v1.json`, `docs/PAPER_CRAFT_EXEMPLARS.md`).
  1b. `paper_switch_venue` — **cross-conference template switching for rejected/existing manuscripts** (`action='list_venues'|'plan'|'switch'|'rollback'`, covering ACL/ARR/EMNLP/NAACL/EACL, ICML, NeurIPS, ICLR, COLM, CVPR, AAAI, IJCAI). Preserves all scientific prose, author-defined macros, custom bibliography stems, figures, and tables while taking an atomic reversible snapshot under `.tofu/venue_migrations/<id>/backup/`; installs SHA-256-verified pinned official `.sty`/`.bst` kits (local `kit_dir`, cache, or online pinned fetch with honest `submission_ready=false` offline fallback); archives replaced old-venue style files and prior-venue checklists (e.g. `NeurIPS Paper Checklist`, forbidden `Acknowledgments`/`Contribution Statement`); reconciles required/exempt sections (ACL unnumbered exempt `Limitations` after Conclusion vs counted `Limitations` elsewhere; ICML `Impact Statement` + `AI Disclosure Statement`; ICLR `AI use statement`; CVPR `LLM Usage Statement`; NeurIPS Checklist); splits inline `\appendix` into standalone `supplementary.tex` for AAAI/IJCAI/CVPR; strips AAAI-forbidden packages with compile shims; adapts 1-col ↔ 2-col `figure*`/`table*` and `\columnwidth` specs; refreshes `.tofu_paper_meta.json`, `.tofu/paper_exemplar_dossier.json`, and `paper_panel_review` calibration; and immediately runs `venue::audit_venue_conformance` + LaTeX syntax checks.
  2. `paper_figure` — unified CCF-A 4-Category Pure-Vector Figure Studio & **Autonomous 4-Stage Figure Workshop (Zero Human Intervention)** with real Computer Modern LaTeX math (`{{MATH:<latex>[|<pt>][|<hex>]}}`), 314 curated flat duotone icons (`{{ICON:name[:tone][:size_px]}}`), Qiguang Chen first-author visual exemplar pack (`contracts/paper_figure_exemplar_pack_v1.json`), native editable vector `.pptx` export, and Dual-Channel Multi-Model Visual Jury auditing (**NEVER use SaaS/Tailwind pastel KPI-card mosaics, `✓`/`✗` emojis, fake `Lo`/`Hi` axes, Unicode/ASCII math hacks, or whole-figure AI clipart**; subtle low-chroma Morandi macro-stage backdrop zones `#F1F5F9`/`#EEF5F2`/`#F8F5F0`/`#F4F2F8` enclosing crisp `#FFFFFF` inner modules are supported):
     - `workshop` (**preferred autonomous zero-human-intervention mode for flagship figures**): runs Stage 0 (resolve Qiguang Chen or custom visual style pack + lazily fetch & cache flagship arXiv reference figure PNGs) → Stage 1 (parallel divergent K=2..=4 candidate generation: zero-cost `pure_vector` default, or `hybrid_t2i_to_vector` when pre-authorized via `autonomous_t2i_budget_usd` / `.tofu_cinema/standing_figure_budget.json`) → Stage 2 (exemplar-anchored visual redraw comparing each candidate side-by-side against cached exemplar PNGs) → Stage 3 (independent multi-model Vision Jury region-by-region critique producing a `PartSelectionPlan` + Master Vector Synthesizer recombining the winning panels/motifs across candidates with monotonic closed-loop refinement) → Stage 4 (dual deliverable: 0-raster embedded-font vector `.pdf` + 100% native editable vector `.pptx` & `.pptd.json` + tamper-proof `.tofu/figure_audits.json` & `.tofu/figure_visual_audits.json` + `.tofu/figure_workshop/<stem>/manifest.json`).
     - `exemplar_pack`: inspect Qiguang Chen (or custom `custom_exemplar_arxiv_ids` / `custom_reference_images`) visual grammar, palette tokens, matched arXiv references, and visual jury bars.
     - `export_pptx`: extract the laid-out Chromium DOM/SVG vector scene from any HTML/SVG/`FigureBlueprintSpec`/`DiagramSpec` and export a native editable OOXML `.pptx` + `.pptd.json` (editable shapes, connectors with arrowheads, text boxes, and embedded vector SVG math/icons).
     - `visual_audit`: run the independent multi-model Dual-Channel Visual Audit (Channel 1: 15s blind comprehension + aesthetic craft; Channel 2: paper-grounded scientific faithfulness + exemplar parity) on any workspace figure PDF/PNG, writing a tamper-proof SHA-256 receipt to `.tofu/figure_visual_audits.json`.
     - `exemplar_recipes`: returns the 22-paper Best/Oral 4-category figure design recipes (`problem_story`, `mechanism_explainer`, `method_architecture`, `result_chart`) and blueprint panel kinds.
     - `compose_figure` / `compose_diagram` / `render_html` / `render_svg` (all supporting optional `export_pptx=true`): compile typed blueprints or custom HTML+CSS+SVG (auto-expanding `{{MATH:...}}` and `{{ICON:...}}`) via Headless Chromium into 0-raster embedded-font vector PDFs with full DOM/arrow/graphic/anti-AI-slop QA, `.tofu/figure_audits.json` receipt, and 200-DPI PNG preview.
     - `list_icons`: browse/search the built-in 314-glyph curated 24×24 flat-vector duotone scientific/ML SVG icon library.
     - `render_spec` (default): renders pure-vector TikZ/pgfplots archetypes or CSV via standalone `pdflatex` with overlap/clipping QA + receipt + 200-DPI PNG preview.
     - `inspect`: audits ANY existing workspace `.pdf`/`.tex`/`.png` figure (including matplotlib PDFs), detecting embedded rasters, Unicode/ASCII math hacks, fake `Lo`/`Hi` axes, and SaaS KPI card layouts, emitting a tamper-proof SHA-256 receipt in `.tofu/figure_audits.json` + 200-DPI PNG preview.
     - `generate_illustration`: strictly restricted to genuine qualitative visual/empirical imagery (never generic AI clipart doodles for ML diagrams).
  3. `paper_table` — renders slit-free `booktabs` + `adjustbox` ranked tables (one method per row, one atomic value per cell; blocks `\scriptsize`/`\tiny` microscopic cramming, `A/B` multi-method rows, `>16%` slash-crammed cells, and mid-table schema switches) with `booktabs_table_quality_audit` and auto-attached PNG preview.
  4. `paper_algorithm` — renders balanced `algorithm`/`algorithm*` pseudocode (`Input:`/`Output:`, `▷` comments, complexity footer) or clipped-accent pure-TikZ Key Insight/Takeaway callout boxes (optional standalone PNG preview).
  5. `paper_compile` — auto-sanitizes `sections/*.tex`, compiles locally via multi-pass `pdflatex`/`bibtex` (accepts `project_dir`, `tex_path`, or `manuscript_path`), audits overfull boxes/refs/fonts/true `body_pages`, runs `pdftotext -bbox-layout` + `mutool draw -F svg` graphic-overlap geometry audit + per-page pixel whitespace/column-balance audit + `venue::audit_venue_conformance`, and **auto-attaches a labeled multi-page contact sheet (`pages_sheet.jpg`) to vision**.
  6. `paper_audit` — runs the complete ACL/CCF-A submission readiness suite:
     - `action='pre_writing_gate'` (**7-pillar Pre-Writing Kill-Switch BEFORE drafting prose**): checks breadth, contemporary baselines, statistical uncertainty, mechanism ablations, failure boundary, **Pillar 6 Model & Dataset Frontier Currency** (`contracts/experiment_frontier_v1.json` + `.tofu/peer_experiment_frontier.json`), and **Pillar 7 Scientific Bar** (blocking unmeasured efficiency/latency claims while auditing causal non-inertness against trivial substitutes like FIFO/uniform and baseline fidelity provenance).
     - `action='verify_proofs'` (**Adversarial Formal Theorem & Proof Stress-Test BEFORE spending full panel rounds**): extracts every `\begin{theorem|proposition|lemma|corollary}`, linked `\begin{proof}` (inline or Appendix), and `\begin{algorithm}` block, runs an independent adversarial mathematician specifically targeting 2–5 node / explicit numeric counterexamples, proof-assumption sufficiency, and theory-to-algorithm alignment, and writes SHA-256-pinned `.tofu/proof_audit.json` (any counterexample hard-blocks `paper_audit` and `paper_panel_review`).
     - `action='lock_metrics'`: generates SHA-256-bound `generated_metrics.tex` + `.tofu/metrics_lock.json` from frozen experiment JSONs (resolving `project_dir`-relative and `workspace`-relative paths cleanly).
     - `action='audit'` (default): runs syntax, tabular columns, `booktabs` table QA across BOTH `tables/*.tex` and inline section tables, strict `.bib`-year-only provenance + four-way Abstract↔Body↔Tables↔Figures↔Source JSON reconciliation (supporting `[0,1]`↔`%` scaling and auto-discovering locked/`data/**/summary.json` files), `.tofu/proof_audit.json` soundness gate, Pillar 6–7 currency & scientific bar, citations, ablation arms, **blocking `publication_craft_audit`**, **blocking main-body figure receipt coverage + `figure_style_audit` + `figure_visual_audit`**, `paper_depth`, `completeness_audit`, venue conformance, and compiled PDF text + `mutool` graphic overlap audits.
  7. `paper_novelty_audit` — runs live multi-source peer survey completeness checking (OpenAlex + arXiv across direct, mechanism, competing-baseline, survey, and counterevidence queries), extracts recent peers' model & benchmark frontier into `.tofu/peer_experiment_frontier.json`, and runs independent-model adversarial novelty prosecution (`novelty_engine`), emitting `.tofu/paper_novelty_audit.json` with `missing_key_papers`, `survey_coverage_ratio`, `peer_experiment_frontier`, and sharpest CCF-A kill-switch attacks.
  8. `paper_panel_review` — **the true iteration & strategic pivot controller**: supports `action='study_exemplars'` (`.tofu/paper_exemplar_dossier.json`), `action='review'` (convenes independent model families in parallel + Senior Area Chair with full up-to-160k-char expanded TeX including Appendix proofs & tables, crisp 4-page-per-sheet high-res sheets covering Pages 1–9 + up to 8 figures, real auto-loaded source reconciliation, `.tofu/proof_audit.json`, `scientific_bar_audit`, `publication_craft_audit`, figure coverage, completeness, and currency telemetry; hard-blocks `accepted_ccfa` on any proof counterexample or craft/figure/currency/completeness error; and emits deterministic **`strategic_pivot_diagnosis`** classifying `proof_repair_first` | `craft_visual_or_currency_first` | `thesis_reanchor_to_proven_driver` | `baseline_fidelity_and_isocost` | `algorithmic_breakthrough_required`), `action='status'`, and `action='pivot'|'restart_from_scratch'` (archives Generation N with `post_mortem.json` + `rebuild_contract.json` including `strategic_pivot_diagnosis` + refreshed `.tofu/paper_exemplar_dossier.json` for Generation N+1).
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

Use `slides_workshop` (autonomous multi-candidate authoring with `contracts/slide_exemplar_pack_v1.json`,
independent Dual-Channel Visual Jury, and monotonic refinement) or `produce_slides` with
the delivered paper as `source_evidence`/`material` to produce a native editable PPTX.
Embed the paper's own figures losslessly via `layout: "figure_embed"` (referencing
`paper/figures/*.pptd.json` or `.html` with automatic dark/light theme-token remapping
and `data-region` reveal animations), use `layout: "html_diagram"` for custom vector
slides, and run `slides_qa(visual_audit=true)` to verify layout, numeric provenance,
and visual craft before delivery. Do not re-derive numbers from memory when the
manuscript exists.
