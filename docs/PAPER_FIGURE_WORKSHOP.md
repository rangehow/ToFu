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
   including the curated hybrid visual-asset scout and `{{ASSET:<path>}}` expander
   (`packages/tofu-research/src/research/figure_assets.rs`,
   `packages/tofu-core-rs/src/engine/tools/paper_figure_assets.rs`),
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
- **Stage 0b — Curated Visual Asset Scouting:** The default `hybrid_visual_assets` track
  collects real visual material into `.tofu/figure_assets/<figure>/` with a provenance
  `manifest.json` and a labeled `contact_sheet.png`: Iconify vector SVGs (expressive/brand
  collections prioritized), Openverse CC-licensed raster images, workspace SVG/PNG/JPG
  files, explicit public URLs (SSRF policy enforced on every redirect hop), and optional
  pre-authorized zero-text T2I plates. Design prompts reference only collected manifest
  entries via `{{ASSET:<workspace-relative-path>}}`; icons/photos are never invented or
  pulled from unapproved external URLs. `paper_figure(action="find_assets")` exposes the
  same scout standalone. Openverse requests explicitly select JSON because its browsable
  endpoint can return HTML with status 200. To verify live SVG and licensed photo downloads,
  manifest hashes, and the contact sheet, run `cargo test --locked --offline -p tofu-core-rs --lib find_assets_online -- --ignored --nocapture` (Cargo works offline; the test needs network access).
- **Stage 1 — Paper-Grounded Divergent Candidate Generation:** Spawns `K=2..=4` parallel
  candidates assigned deliberately distinct visual strategies (`divergent_strategies_for_category`).
  Defaults to `hybrid_visual_assets`: multimodal LLM authoring HTML+SVG with `{{MATH:...}}`,
  `{{ICON:...}}`, and curated `{{ASSET:...}}` placements over a vector typography/connector
  chassis. `track="pure_vector"` remains available for zero-raster deliverables. When
  `track="hybrid_t2i_to_vector"` is requested with a bound
  `media_provider` and an owner pre-authorized budget cap (`autonomous_t2i_budget_usd` or
  `.tofu_cinema/standing_figure_budget.json`, tracked in `.tofu_cinema/ledger.jsonl`),
  Stages 1–2 explore via T2I before Vision-to-Vector structural reconstruction.
- **Stage 2 — Exemplar-Anchored Visual Redraw:** Shows each Stage-1 candidate PNG side-by-side
  against the cached Qiguang Chen (or custom) reference PNGs and structured visual grammar,
  redrawing to elevate visual hierarchy, macro-stage zoning, concrete worked examples,
  arrow cleanliness, and print typography.
- **Stage 3 — Independent Multi-Model Vision Jury Part-Level Synthesis & Monotonic Refinement:**
  Renders each candidate's recorded PDF at 96 pixels/inch for a print-width comparison;
  raster concepts stay native. A missing preview never substitutes an older draft. A failed
  redraw can fall back to the original source **and** artifact together. Unreadable candidates
  are left out of both the ballot and synthesis inputs. Judges must score each visible candidate
  exactly once; no valid ballots means unranked synthesis, not invented scores.
  Independent vision model families cast **region-by-region winner votes** (`PartSelectionPlan` — e.g., left worked contrast
  from `c2`, center zoned pipeline from `c1`, palette hierarchy from `c3`). A Master Vector
  Synthesizer recombines those winning parts (or reconstructs winning T2I concept regions)
  into ONE unified HTML+SVG figure. For a mechanism, even the two-candidate pool contrasts
  a concrete trace with a formal geometric explanation. Keep one coherent candidate intact
  if mixing parts would break a shared scale or change the comparison. Deterministic
  clearance, then visual passage, take priority. Within a tier a higher composite cannot
  compensate for worse blind comprehension or scientific faithfulness.
- **Stage 4 — Deliverable (`.pdf` + Native Editable `.pptx`):**
  Publishes the embedded-font `.pdf` alongside an **editable `.pptx` + `.pptd.json`** extracted directly from Chromium's laid-out DOM/SVG scene
  (`figure_render::extract_figure_vector_scene` → `tofu_media_studio::slides::figure_pptx::export_figure_scene_to_pptx`)
  using native OOXML shapes (`rect`/`roundRect`/`ellipse`/`custom`), connectors with
  arrowheads (`p:cxnSp` / freeforms), editable text boxes (`txBox="1"`), and embedded vector
  SVG Computer Modern math & icons. Curated images are individually replaceable media,
  not editable paths or a screenshot of the whole figure. Keep the `.pptd.media/` directory
  alongside `.pptd.json` when moving the editable source; the PPTX itself embeds its media.
  Text uses the extracted point size and line breaks, not the presentation theme's default.
  Preview and QA enclose fractional page dimensions instead of substituting a 16:9 canvas.
  Shape and line SVGs use block layout so that small data marks and error bars stay at
  their measured coordinates. Preview and DrawingML share the PPTD arrow and dash styles.
  Writes `.tofu/figure_workshop/<stem>/manifest.json`.
  The same Rust rendering + PPTX export pipeline is also directly invocable via the
  `tofu-figure-cli` binary (`packages/tofu-core-rs/src/bin/tofu-figure-cli.rs`).
  `{{ASSET:...}}` placeholders are expanded fail-closed into self-contained sanitized
  base64 data URIs before both PDF rendering and PPTX export; pure-vector tracks keep the
  strict `pdf.embedded_raster` gate, while `hybrid_visual_assets` allows curated assets and
  records T2I provenance (`t2i_assisted`) only when a generated T2I plate is actually used.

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
  - **Channel 1 (Blind 15s Test):** caption-free proof only → `blind_comprehension_10`
    (`>= 7.0`) and `aesthetic_craft_10` (`>= 7.0`).
  - **Channel 2 (Paper-Grounded + Exemplar Parity):** figure PNG + caption + manuscript
    excerpt + exemplar PNGs → `scientific_faithfulness_10` (`>= 7.5`, zero majority factual
    mismatches) and `exemplar_alignment_10` (`>= 7.0`).
- **Why two views?** Enlarging the same PDF for both passes can hide a hierarchy that
  collapses on the page. Blind judges see the PDF at CSS scale (96 pixels/inch of the
  figure's own page, not a simulation of later TeX rescaling); grounded judges get the
  180-DPI detail view. Standalone raster inputs have no known print box and stay native.
  Both HTTP and local CLI judges must actually see both views and supply a reconstruction,
  all four scores and a factual-mismatch list. An incomplete ballot triggers judge failover,
  never substitution of a legibility score for a factual check.
- The workshop carries the accepted round's receipt forward, including the time of review.
  Only a byte-identical final PDF can inherit it. Failed visual audits surface in the
  revision log (`visual_audit_error`); missing evidence is never a passing result. An
  unwritable final receipt or manifest fails publication rather than reporting success.
- Receipts bind each figure's exact live `asset_sha256` and re-evaluate consensus from raw
  judge scores on audit (`figure_visual_audit_receipt::audit_main_body_visual_receipts`),
  preventing forged `"passed": true` flags or un-audited post-audit PDF edits.
- **Deterministic preflight before Vision Jury (`paper_studio.rs`):** `paper_figure(action="visual_audit")`
  checks PDF `pdftotext` text overlaps and `mutool` graphic overlaps before spending multi-model
  vision calls (returning `preflight_blocked: true` with actionable raster-heatmap `patches.Rectangle`
  and gridline-overlap guidance unless `skip_preflight=true` is passed). `visual_audit` and
  `workshop` also honor `exclude_models`, while `render_html`/`render_svg` accept workspace-confined
  `html_path`/`svg_path`/`source_path` and `inspect`/`visual_audit`/`export_pptx` accept `file_path`
  and `figure_path` aliases.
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

`paper_figure(action='inspect'|'render_svg')` resolves its `role` hint through
`figures::figure_role_for_kind`, which accepts the four canonical `FigureRole`
names from the tool schema (`concept_hero`, `method_diagram`, `result_chart`,
`other`) and keeps legacy figure-kind aliases (`architecture_flow`, `bar`,
`table`, …) mapping to the same roles. Omitted or unrecognized hints preserve
each action's existing default (`inspect`: `result_chart`; `render_svg`:
`method_diagram`; `compose_diagram`: `concept_hero`), and the parsed role is
recorded in the receipt and evaluated by the house-style audit.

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
