# Deterministic HTML/SVG figure rendering

Current-state authority for `tofu_research::research::figure_render`
(`packages/tofu-research/src/research/figure_render.rs`) and the
`tofu-figure-render` CLI (`packages/tofu-research/src/bin/figure_render.rs`).

## Problem and decision

**Problem.** Paper figures authored as HTML or SVG need to become vector PDFs
inserted into LaTeX with predictable page geometry, embedded fonts and a
machine-checkable receipt. Ad-hoc screenshotting or unvalidated converters
produce raster figures, wrong page sizes, tiny type, prose paragraphs inside
figures, or silent empty outputs.

**Decision.** One typed Rust pipeline renders a self-contained HTML/SVG source
plus a layout request (`width_mm`, optional `height_mm`, optional `margins_mm`,
`dpi`/`scale`, `palette`, `font_family`, `base_font_size_pt`, `min_font_pt`)
through the first verified local converter, validates the produced PDF, writes
it atomically, and returns a JSON receipt. Rendering is fail-closed: a missing
converter, a rejected source, a renderer failure or an invalid output returns a
structured `FigureRenderError` and never publishes an empty or partial file.

**Alternatives considered and rejected.**

* Rasterising HTML/SVG with a headless browser screenshot and wrapping it in a
  PDF: loses vector text/fonts and cannot satisfy the embedded-font vector PDF
  contract.
* Passing raw HTML to a general-purpose expander (`mutool` HTML mode): its
  page size is fixed (A5) and ignores the requested figure width and margins.
* Accepting any converter exit status 0: a failed converter can leave an empty
  or truncated PDF; the result is validated before publication.

## Backend selection (verified local tools)

Discovery is deterministic and never assumes a tool exists:

1. `renderer_path` (explicit override) — must exist and be executable, else
   `converter_unavailable`.
2. SVG: `rsvg-convert`, then `inkscape`, then `mutool`, then Chromium headless
   shell.
3. HTML: Chromium headless shell only — Playwright cache
   (`$PLAYWRIGHT_BROWSERS_PATH`, `$HOME/.cache/ms-playwright/chromium_headless_shell-*`)
   first, then `chrome-headless-shell` / `chromium` / `chromium-browser` /
   `google-chrome` on `PATH`. With no HTML engine the result is the structured
   `unsupported_backend` error.

`mutool` converts SVG directly to vector PDF with the exact requested page size
and embedded fonts. Chromium renders HTML with CSS `@page` geometry and system
fonts (fontconfig) embedded as CID TrueType subsets. Raster conversion is never
used.

## Request and receipt

`FigureRenderRequest` (`serde` JSON):
`input` (`{"kind":"svg","content":"..."}` or `{"kind":"html","content":"..."}`),
`output_path`, `width_mm`, optional `height_mm` (required for HTML; derived
from the SVG root width/height or viewBox for SVG), optional `dpi`, `scale`,
`margins_mm`, `palette`, `font_family`, `base_font_size_pt`, `min_font_pt`,
`renderer_path`.

`FigureRenderReceipt` (`ok`, `pdf_path`, `source_kind`, `backend`, `renderer`,
`bytes`, `page_count`, `page_size_pt`, `page_size_mm`, `margins_mm`, `palette`,
`font_family`, `base_font_size_pt`, `min_font_pt`, `scale`, `pdf_sha256`,
`house_style_audit`) is returned by `render_figure` and printed by the CLI.

### Validation rules

* Source: non-empty; no `<script>`, inline `on*` handlers, `iframe`/`object`/
  `embed`, external `href`/`src`/`@import`/`url(...)` URLs; declared font sizes
  (CSS `font-size` / SVG `font-size`) must resolve to at least `min_font_pt`
  (floor `MIN_EFFECTIVE_FONT_PT = 4.5pt`, the same TeX `\tiny` floor used by
  the paper visual geometry audit); no prose blocks (a text block over
  `MAX_FIGURE_BLOCK_WORDS = 24` words or containing multiple sentences is
  rejected as `prose_block`).
* Output PDF: non-empty, `%PDF-` magic, parseable single page (`page_count ==
  1`, multi-page overflow is `unexpected_page_count`), parseable `MediaBox`
  page size within `PAGE_SIZE_TOLERANCE_PT = 1.5pt` of the requested
  `width_mm x height_mm` (`page_size_mismatch`), and embedded fonts (verified in
  integration tests through `pdffonts`/`pdftotext` when Poppler is installed).
* Output publication: converter writes into a private temp workspace; the
  validated PDF is written to a sibling temp file and `rename`d over
  `output_path`, then timestamps (`/CreationDate`, `/ModDate`) are normalized to
  `19700101000000` so identical requests produce byte-identical PDFs and
  `pdf_sha256` is stable.

## House-style audit hook

`audit_figure_source(input, min_font_pt, base_font_size_pt)` and
`audit_figure_request(request)` return `FigureHouseStyleAudit { passed,
findings }` using the same codes as render rejections. The receipt embeds this
audit, so a rendered figure PDF proceeds into the existing deterministic
figure audit (`crate::research::figure_depth_audit::audit_figure_depth`) with
its labels, box count and quantitative flags.

## Callable API and CLI

```rust
use tofu_research::research::figure_render::{
    render_figure, FigureInput, FigureRenderRequest,
};

let req: FigureRenderRequest = serde_json::from_str(&json)?;
let receipt = render_figure(&req)?; // -> FigureRenderReceipt
println!("{}", receipt.to_json_string());
```

```sh
cargo run --locked --offline -p tofu-research --bin tofu-figure-render -- --list-renderers
cargo run --locked --offline -p tofu-research --bin tofu-figure-render -- --request req.json
# or pipe the request JSON on stdin:  ... --bin tofu-figure-render -- --request -
```

Exit code `0` prints the receipt JSON; exit code `1` prints the structured
`FigureRenderError` JSON (`code`, `message`, optional `backend`, `tried`,
`exit_status`) to stderr.

Error codes: `invalid_request`, `missing_height`, `unknown_palette`,
`tiny_font_constraint`, `empty_source`, `prose_block`, `tiny_font`,
`script_forbidden`, `event_handler_forbidden`, `embedded_frame_forbidden`,
`external_resource_forbidden`, `external_css_forbidden`, `invalid_source`,
`converter_unavailable`, `unsupported_backend`, `renderer_failed`,
`invalid_output`, `unexpected_page_count`, `page_size_mismatch`, `io_error`.

## 4-Category Blueprint Composer, Shared `tofu-visual` Substrate & Real Computer Modern LaTeX Math

Built on top of `tofu-visual` and `tofu-browser::visual_session` (see [`UNIFIED_VISUAL_PIPELINE.md`](UNIFIED_VISUAL_PIPELINE.md)):

- **Single-pass isolated CDP (`render_figure_bundle`)**: renders the vector PDF,
  runs the unified DOM/WCAG-contrast/arrow-CTM/whitespace audit, applies
  deterministic zero-LLM CSS auto-repairs monotonically when needed, and
  optionally extracts the editable `VisualScene` (including native `Table`,
  semantic `PaletteTokens`, and `data-region` metadata) in ONE Chromium session.
- **`packages/tofu-visual/src/math.rs`** (re-exported via `packages/tofu-research/src/research/figure_math.rs`):
  expands `{{MATH:<latex>[|<pt>][|<hex>]}}` macros anywhere inside paper figures
  AND slide decks through a batched single-pass `latex` + `dvisvgm --no-fonts
  --exact-bbox --page=1-N` pipeline with process-local caching, safe-TeX macro
  guards, and styled serif fallback when TeX/dvisvgm is absent. Every equation,
  axis label, and symbol renders as genuine Computer Modern vector `<path>`
  outlines with zero Unicode math hacks (`≥`, `≤`, `→`, `−`) or ASCII math
  (`O(1)`, `g=.`).
- **`packages/tofu-visual/src/icons.rs`** (re-exported via `figure_studio.rs`):
  single authority for 304+ flat duotone vector icons (`{{ICON:<name>[:<tone|#hex>][:<px>]}}`).
- **`packages/tofu-research/src/research/figure_blueprints.rs`**: Academic
  Editorial Design System (`Editorial` | `Nature` | `OkabeIto` | `Acl`) and
  unified `FigureBlueprintSpec` (`paper_figure(action='compose_figure')`)
  covering all 4 publication categories:
  1. `problem_story`: `WorkedContrast`, `ShiftScatter`
  2. `mechanism_explainer`: `TokenMaskGrid`, `EquationContrast`, `PhaseCurve`
  3. `method_architecture`: `ArchitectureSchematic`
  4. `result_chart`: `LineChart` (log/linear, CI ribbons, lift shading, dual
     axis, white-halo markers), `BarChart` (calibrated `[0,1]` rate bounds,
     error bars, delta tags), `ParetoChart` (greedy 2D collision-free label
     placement + leader lines), `HeatmapChart` (WCAG auto-contrast + colorbar).

## Verification

```sh
cargo test --locked --offline -p tofu-research --test figure_render_e2e
cargo test --locked --offline -p tofu-research --test figure_blueprints_e2e
cargo test --locked --offline -p tofu-research
cargo clippy --locked --offline -p tofu-research --all-targets -- -D warnings
```

The integration suite discovers installed converters at run time: when a
converter exists it asserts real PDF magic, page count/size, determinism and
text bbox (via `pdftotext` when present); when none exists it asserts the
structured unavailable/unsupported error and that no output file is created.
