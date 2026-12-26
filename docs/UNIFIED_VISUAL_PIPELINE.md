# Unified Visual Production Pipeline (Paper Figures & Slide Decks)

Current-state authority for ToFu's unified pure-Rust visual production substrate
spanning academic paper figures (`paper_figure`) and native editable OOXML slide
decks (`slides_plan`, `produce_slides`, `slides_qa`, `slides_workshop`).

## Problem, Decision, and Alternatives Considered

**Problem.** Academic paper figure production (`packages/tofu-research/src/research/figure_*.rs`,
`paper_figure_workshop.rs`) and presentation deck production (`packages/tofu-media-studio/src/slides/`,
`produce_slides`, `slides_qa`) evolved as two separate visual pipelines despite solving the
exact same underlying geometry, typesetting, vector extraction, QA, and visual-jury problems:

1. **Multi-boot Chromium overhead & duplicate discovery**: Paper figure rendering booted
   Chromium up to 3–4 separate times per candidate (`--dump-dom`, `--print-to-pdf`,
   `extract_figure_vector_scene_via_chromium` for PPTX, plus separate discovery code in
   `figure_render.rs` and `typography.rs`). Meanwhile `slides::layout_qa::MEASURE_JS`
   (`2,494` lines of CJK phrase-break DP, WCAG 2.1 contrast, and deterministic relayout repair)
   was completely unwired from `produce_slides` and `slides_qa`.
2. **Asymmetric visual primitives**: Paper figures had real Computer Modern LaTeX→SVG math
   (`{{MATH:...}}`), 314 flat duotone icons (`{{ICON:...}}`), freeform HTML+SVG diagrams,
   machine-readable exemplar packs, and an independent multi-model Dual-Channel Visual Jury,
   while slides only had 15 hardcoded monochrome icon paths, zero LaTeX math, fixed 14-layout
   templates, no deterministic numeric grounding, and no autonomous visual workshop.
3. **Lossy paper→slide handoff & duplicated orchestration**: Embedding a paper figure into
   a conference talk forced raster screenshots or manual redrawing; `VisualScene`→PPTX
   flattened HTML `<table>` into raw rectangles/text; and paper figure refinement rewrote
   entire HTML documents instead of surgically patching failing `data-region` blocks.

**Decision.** Extract one shared pure-Rust visual substrate with two explicit domain policy
ports (`PaperFigurePolicy` and `SlideDeckPolicy`), honoring all five repository design
principles (no duplicated loops, zero new tuning hyperparameters, hardware-unbounded
execution, explicit tenant/user identity):

1. **Single-Pass Kernel-Isolated CDP Session (`packages/tofu-browser/src/visual_session.rs`)**:
   One Chromium headless boot inside `unshare --user --net --pid` executes arbitrary read-only
   `Runtime.evaluate` probes (DOM QA, `VisualScene` extraction, `slides::layout_qa::MEASURE_JS`),
   `Page.captureScreenshot`, and `Page.printToPDF` in a single pass with document scripts
   disabled and external URLs blocked.
2. **Shared Pure-Domain Crate (`packages/tofu-visual/`)**:
   - `session.rs`: single canonical `discover_chromium` + `execute_canvas_batch` / `execute_single_canvas`.
   - `math.rs`: batched Computer Modern `latex` + `dvisvgm --no-fonts --exact-bbox` SVG engine (`{{MATH:...}}`).
   - `icons.rs` & `icons_extended.rs`: single source of truth for all 304+ curated 24x24 flat duotone icons + legacy `fas:*` aliases (`{{ICON:<name>:<tone|#hex>:<px>}}`).
   - `scene.rs`: unified `VisualScene` IR with native `Table`, semantic `PaletteTokens` (`$bg`/`$ink`/`$primary`/`$accent`/`$hairline`), `data-region` metadata, and WCAG 2.1 contrast math.
   - Plain figure labels carry `font_family`, `font_size_pt`, and optional `rotation` (clockwise degrees about the center of the unrotated bounds). At unit scale the raw JSON export defaults missing font fields to Inter 8 pt and retains the 4.5 pt minimum. PPTD preserves explicit zero rotation; DrawingML omits zero and encodes other angles in 1/60,000 degrees. The bridge does not infer angles from bounding boxes.
   - `dom_qa.rs`: merged deterministic DOM layout audit (`DomQaPolicy::paper_figure` vs `DomQaPolicy::slide_page`) covering ink collisions, WCAG 2.1 contrast, SVG arrow CTM anchoring, pastel/accent restraint, and real measured whitespace/panel/font telemetry.
   - `grounding.rs`: `ExactDecimal` deterministic numeric provenance (`[0,1]` ↔ `%` scaling) and `audit_no_dropped_numbers` anti-drop guard.
   - `region_patch.rs`: semantic `data-region` extractor/patcher + deterministic zero-LLM CSS auto-repair.
   - `exemplars.rs`: consumer for `contracts/slide_exemplar_pack_v1.json` (`executive_editorial`, `academic_keynote`, `technical_architecture` + `visual_jury_bars`).
   - `jury.rs`: shared `VisualJuryPolicy`, `VisualJudgeVerdict`, `VisualConsensus`, monotonic acceptance comparator, and Dual-Channel prompt builders.
3. **Lossless Vector Bridge & Freeform Slide Diagrams (`packages/tofu-media-studio/src/slides/`)**:
   - `figure_pptx.rs`: maps `VisualScene` `Table` → native OOXML `<a:tbl>`, preserves semantic `PaletteTokens` + `data-region` groups, and provides `embed_pptd_figure_into_slide` (Paper-to-Slide Bridge with automatic light→dark theme-token remapping and region `motion.reveal`).
   - Figure text supports Unicode and PPTD rich `<sub>`/`<sup>` as editable DrawingML runs, not Office Math equations. Pre-rendered SVG math remains an image. Raw `math_text`/`MathText` nodes and unresolved `{{MATH:` markers in scene text or table cells stop conversion with the element ID before asset writes, rather than silently dropping equations or publishing source markup.
   - `render_html.rs`: wired to `tofu_visual::icons` (304+ duotone icons) and `tofu_visual::math` (`{{MATH:...}}`).
   - `deck_composer/visual_qa.rs` + `layouts.rs` + `mod.rs`: adds `html_diagram` and `figure_embed` semantic layouts (16 layouts total) and wires single-pass CDP `layout_qa` + deterministic zero-LLM auto-repair (`line_break_repairs` + `relayout_repairs`) + `ExactDecimal` grounding into `produce_slides` and `slides_qa`.
4. **Shared Multi-Model Vision Runtime & Autonomous Workshops (`packages/tofu-core-rs/src/engine/tools/`)**:
   - `visual_runtime.rs`: shared vision pool discovery, failover invocation, single-pass HTML candidate QA + cached `VisualScene`, `region_patches` surgical resolution, and `run_shared_dual_channel_visual_jury`.
   - `paper_figure_workshop.rs`: delegates to `visual_runtime`, adds pre-jury `ExactDecimal` grounding, region-scoped Stage 3b patching, zero-cold-boot cached `VisualScene` Stage 4 PPTX export, and real measured DOM telemetry in `.tofu/figure_audits.json`.
   - `slides_workshop.rs`: provides read-only `slides_qa` (deterministic OOXML + CDP `layout_qa` + optional `visual_audit: true` Dual-Channel Visual Jury) and autonomous 4-stage `slides_workshop` (Stage 0 exemplar/plan → Stage 1 divergent K-candidates → Stage 2 Dual-Channel Visual Jury → Stage 3 monotonic surgical refinement → Stage 4 atomic `.pptx`/`.pptd.json` publication).

**Alternatives considered and rejected.**
- Keeping separate math/icon/CDP implementations per crate: guaranteed ongoing drift between paper and slide quality bars and forced 3–4× Chromium cold-boot latency.
- Rasterizing paper figures or HTML diagrams as PNG screenshots inside PPTX: destroys editability in PowerPoint/Keynote/WPS and breaks light/dark slide theme restyling.
- Introducing a unified monolithic mega-tool merging `paper_figure` and `produce_slides`: conflates distinct Lead/Worker role policies, venue LaTeX constraints, and deck-editing contracts; explicit policy ports over a shared substrate keep tool surfaces crisp.

## Architecture Overview

```text
contracts/slide_exemplar_pack_v1.json   contracts/paper_figure_exemplar_pack_v1.json
                     \                                  /
                      v                                v
             packages/tofu-browser/src/visual_session.rs  (single-pass isolated CDP)
                                      |
                                      v
                        packages/tofu-visual/             (math, 304+ icons, VisualScene,
                          |                 |              dom_qa, ExactDecimal, region_patch,
                          v                 v              slide exemplars, VisualJuryPolicy)
         packages/tofu-research/     packages/tofu-media-studio/
         (figure_render, studio,     (figure_pptx, render_html,
          blueprints, PDF+PPTX)       deck_composer/visual_qa, layout_qa)
                          \                 /
                           v               v
             packages/tofu-core-rs/src/engine/tools/visual_runtime.rs
                       /                       \
                      v                         v
          paper_figure_workshop.rs      slides_workshop.rs + slides_qa
```

## Verification

```sh
cargo test --locked --offline -p tofu-browser visual_session
cargo test --locked --offline -p tofu-visual
cargo test --locked --offline -p tofu-research --test figure_render_e2e --test figure_blueprints_e2e
cargo test --locked --offline -p tofu-media-studio --test unified_slides_visual_e2e
cargo test --locked --offline -p tofu-media-studio slides
cargo test --locked --offline -p tofu-core-rs --lib slides_workshop
cargo test --locked --offline -p tofu-core-rs --lib paper_figure_workshop
cargo test --locked --offline -p tofu-core-rs --test domain_tools_wiring
```
