# `tofu-media-studio` Slide Deck Authoring & PPTX Engine (`src/slides/`)

Parent crate guide: [`../../AGENTS.md`](../../AGENTS.md).

## Scope & boundaries

Owns Tofu's pure-Rust slide-deck authoring, `.pptd.json` sidecar representation,
16-layout semantic deck composition (including freeform native-OOXML
`html_diagram` and lossless paper-to-slide `figure_embed`), deterministic
page/element patching and undo/redo history, HTML/SVG browser preview rendering
with shared `tofu-visual` `{{MATH:...}}` & 304+ `{{ICON:...}}` macros,
single-pass Chromium CDP layout QA & deterministic auto-repair, slide-motion
export, and OOXML `.pptx` import/export (`docs/UNIFIED_VISUAL_PIPELINE.md`,
`docs/SLIDE_MOTION.md`, `docs/modules/production.md`).

- **Owns**: PPTD schema & contracts, semantic layout compilers, theme presets,
  richtext/components expansion, layout legibility QA, OOXML `.pptx` read/write,
  contact-sheet QA manifests, and slide-to-motion handoff.
- **Does not own**: browser Slide Studio UI (`frontend/src/conversation/ui/cinema-director/slide-studio.ts`),
  HTTP routes (`packages/tofu-front-rs/host/src/routes/slides.rs`), or hardened
  LaTeX/PDF builds (`packages/tofu-paper/`).

## Key entry points (1-hop map)

- **Contracts, planning & authoring**:
  - `mod.rs`, `contracts.rs` (topic/page-count/size/material normalization),
    `creative_plan.rs`, `material.rs` (grounded material cards), `recipe.rs`,
    `coverage.rs`, `author.rs` (page validation & legibility floor),
    `components.rs` (component expansion), `theme_ops.rs` (theme presets & resolution),
    `richtext.rs`.
- **High-level editable deck composer (`deck_composer/`, `#![forbid(unsafe_code)]`)**:
  - `deck_composer/mod.rs` (`SEMANTIC_LAYOUTS`, `.pptd.json`/`.pptx` path pairing,
    `slides_plan` with `contracts/slide_exemplar_pack_v1.json` & `creative_plan`),
    `deck_composer/primitives.rs` (element builders, ID dedup, image data-URI
    inlining, page renumbering), `deck_composer/layouts.rs` (16 semantic layout
    compilers including `html_diagram` & `figure_embed`), `deck_composer/visual_qa.rs`
    (single-pass Chromium CDP `layout_qa` + deterministic auto-repair +
    `ExactDecimal` numeric grounding + HTML vector extraction + paper-to-slide bridge),
    `deck_composer/io_and_edit.rs` (atomic sidecar I/O, durable undo/redo history,
    live element patching, restyling, preview manifest & contact-sheet QA),
    `deck_composer/tests.rs`.
- **Lossless `VisualScene` <-> OOXML & Paper-to-Slide Bridge**:
  - `figure_pptx.rs` (`scene_to_pptd_elements` with native `<a:tbl>`,
    `export_figure_scene_to_pptx`, `embed_pptd_figure_into_slide` with theme-token
    remapping & `data-region` `motion.reveal`).
- **PPTD, HTML/SVG preview, patching & QA**:
  - `pptd.rs`, `patch.rs`, `render_html.rs`, `layout_qa.rs`, `review_context.rs`,
    `motion.rs` (slide-to-motion export).
- **OOXML `.pptx` import/export & inspection**:
  - `ooxml.rs` (atomic writes & OOXML helpers), `export_helpers.rs`,
    `export_pptx.rs` (`write_pptx_package`), `import_pptx.rs`, `pptx_qa.rs`
    (`inspect_pptx_package`).

## Core data flow

1. `deck_composer` normalizes topic, material cards, canvas dimensions, and
   theme (`contracts.rs`, `material.rs`, `theme_ops.rs`), then compiles semantic
   pages through `deck_composer/layouts.rs` and `components.rs`.
2. Pages pass `author::validate_page_data` + `raise_to_legibility_floor_data`
   and `layout_qa.rs`, then persist atomically to `<stem>.pptd.json` (plus
   durable undo/redo history) alongside `export_pptx::write_pptx_package`.
3. Subsequent edits load the `.pptd.json` sidecar (`deck_composer/io_and_edit.rs`),
   apply deterministic element/theme patches, re-export `.pptx`, and verify with
   `pptx_qa::inspect_pptx_package` and `render_html.rs`.

## Invariants & forbidden zones

- **Paired sidecar & atomic persistence**: `.pptd.json` is the canonical
  editable deck source paired with `.pptx`; writes use `ooxml::atomic_write_bytes`
  with unique element IDs and durable undo snapshots.
- **No silent placeholders**: missing referenced images or assets return typed
  `RpcError` refusals rather than blank fallback boxes.
- **Legibility & QA floors**: do not bypass `author.rs`, `layout_qa.rs`, or
  `pptx_qa.rs` validation during export or patching.

## Verification

```sh
cargo test --locked --offline -p tofu-media-studio slides
cargo clippy --locked --offline -p tofu-media-studio --all-targets -- -D warnings
```
