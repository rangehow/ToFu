# Autonomous Paper Figure Workshop, Exemplar Style Packs & Dual-Channel Visual Audit

Authority for:
1. Per-figure-type deterministic house style (`packages/tofu-research/src/research/figures.rs`
   section 9 and `packages/tofu-research/src/research/figure_depth_audit.rs`),
2. Versioned visual-aesthetic exemplar packs (`contracts/paper_figure_exemplar_pack_v1.json`,
   guarded by `packages/tofu-paper/tests/paper_figure_exemplar_pack_contract.rs` and
   consumed by `packages/tofu-research/src/research/figure_exemplars.rs`),
3. The zero-human-intervention 4-stage Autonomous Figure Workshop
   (`packages/tofu-research/src/research/figure_workshop.rs`,
   `packages/tofu-core-rs/src/engine/tools/paper_figure_workshop.rs`),
4. Chromium DOM vector scene extraction & native editable OOXML PPTX figure export
   (`packages/tofu-research/src/research/figure_render.rs`,
   `packages/tofu-media-studio/src/slides/figure_pptx.rs`), and
5. Tamper-proof SHA-256-bound Dual-Channel Multi-Model Visual Jury receipts
   (`.tofu/figure_visual_audits.json`,
   `packages/tofu-paper/src/figure_visual_audit_receipt.rs`).

## Problem

Single-shot figure generation and geometry-only static gates left two systemic gaps:

1. **Weak visual ideation & lack of region-level synthesis:** Generating one figure in a
   single pass rarely gets every panel right simultaneously (problem contrast, core
   architecture topology, worked micro-example, color hierarchy, and spatial rhythm).
   Nor did generators visually inspect real top-tier reference figures during redraw.
2. **Disconnected, single-model visual auditing & missing editable PPTX deliverables:**
   `paper_panel_review(action="blind_figure_check")` previously stopped after the first
   vision model, ignored `aesthetic_restraint_10` in its pass/fail decision, lacked
   manuscript-grounded accuracy and exemplar-parity checks, and wrote
   `.tofu/blind_figure_audit.json` without enforcing it in `paper_panel_review` or
   `paper_audit`. Meanwhile, `paper_figure` emitted only `.pdf`/`.tex` and did not
   produce a native editable vector `.pptx` companion.

## Decision

### 1. Autonomous 4-Stage Figure Workshop (`paper_figure(action="workshop")` & `research_document`)

Every flagship paper figure can run end-to-end with **zero human intervention**:

- **Stage 0 — Exemplar Pack & Lazy Visual Cache:** Resolves `contracts/paper_figure_exemplar_pack_v1.json`
  (defaulting to `qiguang_plus_ccfa_best`, unifying Qiguang Chen's verified first-author arXiv papers
  `2405.16473`, `2410.05695`, `2507.01903` with visually audited CCF-A Best/Outstanding/Oral awardees
  — ACL 2025 Best `2502.11089` NSA, NeurIPS 2025 Best `2505.06708` Gated Attention & `2505.17638`
  Diffusion Memorization, ICML 2025 Outstanding `2502.00640` CollabLLM, NeurIPS 2024 Oral
  `2405.14734` SimPO, and `2505.06120` — while also shipping standalone `qiguang_chen` and
  `ccfa_best_oral` packs plus project-custom `custom_exemplar_arxiv_ids` / `custom_reference_images`).
  Missing reference arXiv PDFs are fetched lazily via ToFu's single network authority into
  `<data_root>/cache/figure_exemplars/` and rendered to 150-DPI PNG reference pages (zero
  copyrighted assets committed to git).
- **Stage 1 — Paper-Grounded Divergent Candidate Generation:** Spawns `K=2..=4` parallel
  candidates assigned deliberately distinct visual strategies (`divergent_strategies_for_category`).
  Defaults to zero-cost `pure_vector` (multimodal LLM authoring HTML+SVG with `{{MATH:...}}`
  and `{{ICON:...}}`). When `track="hybrid_t2i_to_vector"` is requested with a bound
  `media_provider` and an owner pre-authorized budget cap (`autonomous_t2i_budget_usd` or
  `.tofu_cinema/standing_figure_budget.json`, tracked in `.tofu_cinema/ledger.jsonl`),
  Stages 1–2 explore via T2I before Vision-to-Vector structural reconstruction.
- **Stage 2 — Exemplar-Anchored Visual Redraw:** Shows each Stage-1 candidate PNG side-by-side
  against the cached Qiguang Chen (or custom) reference PNGs and structured visual grammar,
  redrawing to elevate visual hierarchy, macro-stage zoning, concrete worked examples,
  arrow cleanliness, and print typography.
- **Stage 3 — Independent Multi-Model Vision Jury Part-Level Synthesis & Monotonic Refinement:**
  Convenes independent vision model families in parallel to score all Stage-2 candidates and
  cast **region-by-region winner votes** (`PartSelectionPlan` — e.g., left worked contrast
  from `c2`, center zoned pipeline from `c1`, palette hierarchy from `c3`). A Master Vector
  Synthesizer recombines those winning parts (or reconstructs winning T2I concept regions)
  into ONE unified pure-vector HTML+SVG figure, refining monotonically only when deterministic
  cleanliness holds and composite visual jury score strictly improves.
- **Stage 4 — Dual Pure-Vector Deliverable (`.pdf` + Native Editable `.pptx`):**
  Publishes the 0-raster embedded-font vector `.pdf` alongside a **100% natively editable
  vector `.pptx` + `.pptd.json`** extracted directly from Chromium's laid-out DOM/SVG scene
  (`figure_render::extract_figure_vector_scene` → `tofu_media_studio::slides::figure_pptx::export_figure_scene_to_pptx`)
  using native OOXML shapes (`rect`/`roundRect`/`ellipse`/`custom`), connectors with
  arrowheads (`p:cxnSp` / freeforms), editable text boxes (`txBox="1"`), and embedded vector
  SVG Computer Modern math & icons. Writes `.tofu/figure_workshop/<stem>/manifest.json`.
  The same Rust rendering + PPTX export pipeline is also directly invocable via the
  `tofu-figure-cli` binary (`packages/tofu-core-rs/src/bin/tofu-figure-cli.rs`).

### 2. Calibrated Macro-Stage Zoning vs. Anti-AI-Slop Guard

`figure_render::audit_figure_aesthetic_restraint` and the Chromium DOM audit require RGB
chroma `>= 0.045` before counting a light fill as a Tailwind pastel card or chromatic hue
family. Vivid Tailwind KPI-card mosaics (`#FEF2F2`/`#FFFBEB`/`#EFF6FF`/`#CCFBF1`/`#E0E7FF`)
remain hard-blocked, while Qiguang-Chen-style ultra-low-chroma Morandi macro-stage backdrop
zones (`#F1F5F9`, `#EEF5F2`, `#F8F5F0`, `#F4F2F8`) framing crisp `#FFFFFF` inner modules
pass cleanly.

### 3. Tamper-Proof Dual-Channel Visual Jury Gate (`.tofu/figure_visual_audits.json`)

- `paper_figure(action="visual_audit")` and `paper_panel_review(action="blind_figure_check")`
  run independent vision model families across **two channels**:
  - **Channel 1 (Blind 15s Test):** standalone figure PNG only → `blind_comprehension_10`
    (`>= 7.0`) and `aesthetic_craft_10` (`>= 7.0`).
  - **Channel 2 (Paper-Grounded + Exemplar Parity):** figure PNG + caption + manuscript
    excerpt + exemplar PNGs → `scientific_faithfulness_10` (`>= 7.5`, zero majority factual
    mismatches) and `exemplar_alignment_10` (`>= 7.0`).
- Receipts bind each figure's exact live `asset_sha256` and re-evaluate consensus from raw
  judge scores on audit (`figure_visual_audit_receipt::audit_main_body_visual_receipts`),
  preventing forged `"passed": true` flags or un-audited post-audit PDF edits.
- `paper_panel_review(action="review")` automatically runs missing/stale visual audits inline
  and **hard-blocks `accepted_ccfa`** if any main-body figure fails. `paper_audit` hard-blocks
  immediately on any failed/stale receipt (or missing receipts when `require_visual_audit=true`).

## Alternatives Considered

- **Raster-to-vector autotrace (`potrace`/`vtracer`) from T2I PNGs:** Rejected — turns labels
  and math into uneditable jagged polygons and fails embedded-font/text-extractability gates.
  Chromium DOM vector scene extraction + `tofu-media-studio` OOXML export yields genuine
  editable shapes, connectors, text boxes, and Computer Modern vector math.
- **Committing Qiguang Chen reference PDFs/PNGs to git:** Rejected — violates copyright and
  repository size constraints; the contract pins verified arXiv citations and visual grammar
  while caching rendered reference PNGs lazily into user cache.
- **Unbounded autonomous T2I spending without caps:** Rejected — paid T2I exploration in
  `hybrid_t2i_to_vector` mode requires an explicit pre-authorized cap (`autonomous_t2i_budget_usd`
  or `.tofu_cinema/standing_figure_budget.json`), logs every call to `ledger.jsonl`, and
  cleanly falls back to zero-cost `pure_vector` otherwise.

## Deterministic House Style & Depth Audit (Retained Authority)

`figures::house_style_spec(role)` returns an executable `HouseStyleSpec` per `FigureRole`
(`ConceptHero`, `MethodDiagram`, `ResultChart`, `Other`) and `figure_depth_audit::audit_figures_with_style`
remains enforced on every figure receipt (`.tofu/figure_audits.json`).

## Verification

```sh
cargo test --locked --offline -p tofu-research --lib research::figure_exemplars
cargo test --locked --offline -p tofu-research --lib research::figure_workshop
cargo test --locked --offline -p tofu-research --lib research::figure_render
cargo test --locked --offline -p tofu-research --lib research::figure_depth_audit
cargo test --locked --offline -p tofu-research --lib research::figures::workshop_tests
cargo test --locked --offline -p tofu-media-studio --lib slides::figure_pptx
cargo test --locked --offline -p tofu-paper --lib figure_visual_audit_receipt
cargo test --locked --offline -p tofu-paper --test paper_figure_exemplar_pack_contract
cargo test --locked --offline -p tofu-core-rs --lib engine::tools::paper_studio::tests::paper_figure
```
