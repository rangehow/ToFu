# CCF-A Publication Craft & Four-Category Visual Exemplars

Authority record for ToFu's empirically calibrated abstract, narrative prose,
table design, layout hygiene, and four-category publication figure system.
Machine-readable authority: `contracts/paper_craft_exemplars_v1.json`, guarded
by `packages/tofu-paper/tests/paper_craft_exemplars_contract.rs` and consumed
by `packages/tofu-research/src/research/exemplar_study.rs`,
`packages/tofu-research/src/research/figure_studio.rs`,
`packages/tofu-research/src/research/figure_math.rs`,
`packages/tofu-research/src/research/figure_depth_audit.rs`,
`packages/tofu-paper/src/document_engine.rs`,
`packages/tofu-core-rs/src/engine/tools/paper_studio.rs`, and
`packages/tofu-core-rs/src/engine/tools/paper_panel.rs`.

Snapshot: **2026-12-22**. Sample: **22 award-recognized and Oral/Spotlight
2024–2026 CCF-A papers** (ICML, NeurIPS, ICLR, ACL) crawled from live arXiv
LaTeX e-print trees and compiled PDFs, supplemented by direct visual inspection
of real Problem, Mechanism, Method, and Result figures.

## Problem

Earlier gates checked only geometric text/graphic overlap, citation existence,
and coarse word-count floors. As a result, a manuscript could pass `paper_audit`
and even receive an `accept` verdict from `paper_panel_review` while still
reading and looking like an AI-generated experiment report destined for desk
rejection:

1. **Bloated, number-stuffed abstracts** overflowing Column 1 into Column 2
   (hiding ~100 printed tokens inside stripped `$...$` inline math spans, with
   40–60 numeric tokens, bold marketing phrases, raw p-values, and monospace
   code identifiers).
2. **AI-slop SaaS/Tailwind KPI-card Figure 1 diagrams** (colored rounded UI
   cards, `✓`/`✗` emojis, broken Unicode subscript hacks like `Dₘₐₓ` or
   `Pₑₙₜ/Pcon`, and fake qualitative `"Lo"`/`"Hi"` axes).
3. **Squeezed, visually cluttered empirical plots** (`0.69\textwidth` `figure*`
   floats, boxed callouts with arrows slicing through data curves, colliding
   markers, raw ASCII `g=.6`, uncalibrated `[0, 1.2]` rate axes, and unverified
   `.tofu/figure_audits.json` coverage).
4. **Spreadsheet-crammed tables and experiment-log prose** (two methods crammed
   into one row via `/`, multi-value cells with `/` and `|`, mid-table schema
   switches, `\scriptsize` + `\resizebox{\textwidth}{!}` + `\arraystretch{0.76}`
   + `\textfloatsep=4pt` cram hacks, wall-to-wall numeric recitation at 24–85
   numbers per 100 words, and identical numeric ranges repeated across 5+
   sections).
5. **Vision-blind panel reviews** seeing only Page 1 when `pages_sheet.jpg` was
   absent and lacking deterministic craft telemetry.

## Decision

1. **Anchor every craft bound strictly to the 22-paper Best/Outstanding/Oral
   corpus** (`contracts/paper_craft_exemplars_v1.json`, standing principle #5 —
   no arbitrary tuning constants).
2. **Build native Rust `{{MATH:...}}` LaTeX Computer Modern vector math**
   (`figure_math.rs` via `latex` + `dvisvgm --no-fonts --exact-bbox`) and an
   authentic **Academic Editorial Design System** across all **four figure
   categories** (`problem_story`, `mechanism_explainer`, `method_architecture`,
   `result_chart`) in `figure_studio.rs`, replacing Tailwind SaaS KPI-card defaults.
3. **Enforce deterministic publication craft gates** (`exemplar_study::audit_publication_craft`,
   enhanced `booktabs_table_quality_audit`, and anti-AI-slop rules in
   `figure_depth_audit.rs`) inside `paper_audit`, `paper_compile`, and
   `paper_panel_review`, auditing EVERY inlined section table and EVERY
   `\includegraphics` figure.
4. **Upgrade `paper_panel_review` with full-manuscript multi-page contact
   sheets, all main-body figure renders, live exemplar study (`action="study_exemplars"`),
   and craft-blocking acceptance gates** plus structured Generation N+1 rebuild
   contracts on `restart_from_scratch`.

## Empirical Benchmark (22 Best / Outstanding / Oral Papers, 2024–2026)

| Dimension | Median | IQR (p25–p75) | p90 | Observed Max/Floor | Enforced Gate |
|---|---:|---:|---:|---:|---|
| Abstract printed words (incl. math) | 197.5 | 164–213 | 223 | max 261 | warn >223, block >261 |
| Abstract numeric tokens | 1.0 | 0–5 | 7 | max 11 | block >12 or >6.0/100w |
| Abstract `\textbf{}` spans | 0.0 | 0–0 | 1 | max 2 | block >2 |
| Abstract `\texttt{}` code tokens | 0.0 | 0–0 | 0 | max 0 | block >3 |
| Abstract raw `p`-values | 0.0 | 0–0 | 0 | max 0 | block >0 |
| Abstract inline `$...$` spans | 0.0 | 0–0 | 3 | max 7 | block >10 |
| Body prose numbers / 100 words | 2.82 | 1.88–4.19 | 4.69 | max 5.65 | warn >6.0, block >10.0 |
| Experiments prose numbers / 100 words | 4.28 | 3.45–5.54 | 8.22 | max 8.62 | warn >9.0, block >16.0 |
| Prose inline `->` / `\to` transitions | 0.0 | 0–1 | 6 | max 7 | block >10 |
| Abstract numeric ranges repeated >= 3x | 0.0 | 0–0 | 0 | max 1 | block >2 |
| `\setlength{\textfloatsep}{<8pt}` | 0/22 | — | — | 0% | block <8pt |
| Minimum `\arraystretch` | 1.00 | 1.00–1.00 | — | floor 0.90 | block <0.90 |
| Table slash/pipe multi-value cell ratio | 0.00 | 0.00–0.00 | 0.00 | max 0.14 | block >0.15 |
| Wide `figure*` minimum `\textwidth` share | 0.95 | 0.90–1.00 | 1.00 | — | block <0.85 |

## Four-Category Publication Visual Grammar

1. **Problem & Motivation (`problem_story`)** — e.g. ICLR 2026 Outstanding
   `2505.06120`, ICML 2025 Outstanding `2502.00640`: concrete worked failure vs.
   success case flanked by a genuine quantitative arrow-shift/contrast plot on
   real numeric axes; <= 2 desaturated semantic hues; zero KPI cards.
2. **Mechanism Explanation (`mechanism_explainer`)** — e.g. ACL 2025 Best
   `2502.11089`, NeurIPS 2025 Best `2505.17638`, NeurIPS 2024 Oral `2405.14734`:
   visual-first geometric encodings (token/block grids, 2D sparse masks,
   analytical/phase curves with shaded regimes, shaded LaTeX equation diffs,
   proportional byte strips) with authentic `{{MATH:...}}` Computer Modern math.
3. **Method & Architecture (`method_architecture`)** — e.g. NeurIPS 2025 Best
   `2505.06708`, ICLR 2026 Outstanding `2505.06120`: crisp geometric primitives
   (trapezoids, modules, circular operators, orthogonal arrows) with 0.75pt
   hairline charcoal strokes, neutral shared backbone, and ONE primary accent
   for the proposed novelty.
4. **Experimental Results (`result_chart`)** — e.g. ACL 2025 Best `2502.11089`,
   NeurIPS 2024 Oral `2405.14734`: full-width (`0.92–1.00\textwidth`) open
   two-spine pure-vector SVG/TikZ multi-panel charts with soft 2–4 hue palettes,
   direct clean value/delta annotations (zero arrows slicing through curves),
   calibrated `[0, 1]` rate bounds, and airy 1-method-per-row `booktabs` tables.

## Alternatives Considered

- **Pure LLM critique without deterministic craft telemetry:** rejected because
  vision/text reviewers repeatedly praised SaaS KPI-card heroes and overlooked
  `4pt` spacing hacks, `\scriptsize` table cramming, and 60-number abstracts.
- **Python matplotlib runtime inside ToFu:** rejected per the Rust-only
  architecture; pure-Rust SVG + Headless Chromium + `latex`/`dvisvgm` yields
  deterministic, zero-Python, embedded-font vector PDFs.

## Verification

```sh
cargo test --locked --offline -p tofu-paper --test paper_craft_exemplars_contract
cargo test --locked --offline -p tofu-research exemplar_study
make docs-paths-check
```
