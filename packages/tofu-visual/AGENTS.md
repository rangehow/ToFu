# Unified visual production substrate (`tofu-visual`)

## Scope

`packages/tofu-visual/` is the single pure-Rust (`#![forbid(unsafe_code)]`)
visual-production foundation shared by both **slide decks**
(`packages/tofu-media-studio/src/slides/`) and **academic paper figures**
(`packages/tofu-research/src/research/figure_*`, `packages/tofu-paper/`).

Entry points:
- `src/math.rs` — batched `latex` + `dvisvgm --no-fonts --exact-bbox` expansion
  for `{{MATH:<latex>[|<pt>][|<hex>]}}` with process-local cache and safe-TeX
  guards.
- `src/icons.rs`, `src/icons_extended.rs` — 314 curated 24×24 flat-vector
  duotone icons (`{{ICON:<name>[:<tone|#stroke>][:<size_px>]}}`), theme-aware
  recoloring, and legacy `fas:*` aliasing.
- `src/scene.rs` — unified editable `VisualScene` IR (shapes, connectors with
  arrowheads, wrapped text, native `Table`, `SvgAsset`, `Image`, semantic
  `data-region` grouping, `PaletteTokens` mapping, WCAG 2.1 contrast helpers,
  and single-pass Chromium scene-extraction JS probe).
- `src/session.rs` — high-level single-pass Chromium CDP canvas execution
  (`execute_canvas_batch`, `execute_single_canvas`, `discover_chromium`) built
  over `tofu-browser::visual_session`.
- `src/dom_qa.rs` — unified single-pass DOM measurement probe (glyph ink
  overlap, WCAG text/backdrop contrast, SVG arrow CTM anchoring, aesthetic
  restraint, real whitespace/panel/font telemetry) and domain-parametric
  evaluation (`PaperFigure` vs `SlidePage`).
- `src/grounding.rs` — shared `ExactDecimal` numeric provenance and
  anti-number-drop verification across slides and paper figures.
- `src/region_patch.rs` — targeted `data-region` HTML/SVG element patching and
  deterministic zero-LLM CSS layout micro-repairs.
- `src/exemplars.rs` — single-authority loader for
  `contracts/slide_exemplar_pack_v1.json` (mirroring paper figure exemplar
  packs).
- `src/jury.rs` — domain-parametric Dual-Channel Visual Jury consensus,
  comparative region-level voting (`PartSelectionPlan`), monotonic improvement
  gate, and slide visual-audit prompt builders.

## Boundaries

- Owns pure-domain visual primitives, probes, IR, grounding, and jury consensus;
  does not own provider HTTP transport, durable storage, OOXML ZIP encoding
  (`tofu-media-studio`), or LaTeX paper compilation (`tofu-paper`).
- Uses `tofu-browser::visual_session` for single-pass isolated Chromium CDP
  inspection/rendering; never spawns a parallel Chromium discovery path.
- Zero `.unwrap()` / `panic!` in production code; zero tuning hyperparameters.

## Verification

```sh
cargo test --locked --offline -p tofu-visual
cargo clippy --locked --offline -p tofu-visual --all-targets -- -D warnings
```

Domain authority: `docs/UNIFIED_VISUAL_PIPELINE.md`, `docs/FIGURE_RENDER.md`,
`docs/modules/production.md`.
