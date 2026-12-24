# Paper figure style reference

Authority and reference record for figure-style evidence and generation
constraints. It complements [PAPER_QUALITY.md](PAPER_QUALITY.md),
[DOCUMENT_PIPELINE.md](DOCUMENT_PIPELINE.md),
[PAPER_STYLE_EVIDENCE.md](PAPER_STYLE_EVIDENCE.md) and
[CCFA_CORPUS_ANALYSIS.md](CCFA_CORPUS_ANALYSIS.md): those documents own the
pipeline rules and writing evidence; this document owns the measured
figure-style sample, the caption-free comprehension rubric, and the concrete
figure do/don't recipes. The machine-readable authority is
`contracts/paper_figure_style_reference_v1.json`, validated by
`packages/tofu-paper/tests/paper_figure_style_reference.rs`.

Snapshot: **2026-12-20**. Sample: **12 award-recognized 2025 papers** (3 each
from ICML, NeurIPS, ACL and CHI), their accessible arXiv LaTeX e-print sources
and arXiv PDFs. **80 main-body graphic figures** and **44 additional active
graphic figures** in appendices or prompt boxes were parsed. No copyrighted
source trees, PDFs or figure assets are committed; the contract records
citations, URLs, measured summaries and short identifiers only.

## Problem

Figure guidance was split between generic prose ("use vector figures", "make
captions self-contained") and generator internals. Authors and the Paper
Studio pipeline lacked a concrete, measured reference for how high-scoring
papers actually lay out figures: column spans, asset whitespace, panel
arrangement, effective printed font size, words inside versus around a
figure, palette discipline, vector versus raster/HTML generation, and whether
a reader can understand the figure without its caption.

## Decision

1. Measure a small, traceable sample directly from LaTeX sources and compiled
   PDFs, and store the evidence in the versioned contract rather than in
   copied source dumps.
2. Classify each paper's figure style on the dimensions requested: layout and
   columns, margins/whitespace, panel arrangement, font sizes, words per
   figure and caption, palette, vector/HTML-generated medium, and
   caption-free comprehension.
3. Turn the observations into actionable generation constraints (C1-C10) and
   do/don't recipes (R1-R10) in the contract, keeping them structural rather
   than arbitrary numeric tuning knobs. Observed numbers are evidence and
   warnings, not new caps.
4. Record every limitation honestly: purposive sample, arXiv-vs-camera-ready
   drift, OCR approximations, raster-in-PDF gaps, annotation-based
   comprehension scores, and no claim that figure style causes acceptance.

## Alternatives considered

- **Commit a corpus of LaTeX sources or figure PDFs.** Rejected: copyright
  and repository-size cost, and the measurements plus short citations are
  enough to reproduce and audit.
- **Analyze only paper PDFs without LaTeX sources.** Rejected: PDFs cannot
  reliably distinguish single-column versus double-column float intent,
  subfigure/minipage structure, width specifications, or vector versus raster
  generation.
- **Use OpenReview/ACL/ACM pages as the sole source.** Rejected: arXiv e-print
  sources are the accessible, uniform artifact across ICML/NeurIPS/ACL/CHI
  papers; official award pages, ACL Anthology and ACM DOI links are retained
  for citation traceability.
- **Report one number per dimension for the whole corpus.** Rejected: venue
  formats and figure purposes differ sharply (theory sketches, maps,
  qualitative UI studies), so per-paper records and representative figure
  annotations carry the evidence.

## Sample and layout

Selection: three award-recognized papers per venue from the official 2025
award lists — ICML 2025 Outstanding Papers, NeurIPS 2025 Best Papers, ACL
2025 Best/Outstanding Papers, and CHI 2025 Best Paper Awards. Selection is
purposive, chosen to span conceptual diagrams, empirical plots, theory
sketches, visualization maps and HCI photo/UI-heavy figures.

| Paper (arXiv) | Venue / award | Layout | Main/total figs | figure* share | Vector/mixed/raster (main) | Effective font median/p10 (pt) | In-figure words / caption words | Palette class | Hero/result score |
|---|---|---|---:|---:|---|---:|---:|---|---:|
| [2502.00640](https://arxiv.org/abs/2502.00640) | ICML 2025 — Outstanding Paper | 2-col, body 10.0 pt | 7/12 | 0.86 | 3/3/1 | 5.23/4.49 | 62 / 40 | peach_mauve_blue_cards | 2/2 |
| [2502.06768](https://arxiv.org/abs/2502.06768) | ICML 2025 — Outstanding Paper | 2-col, body 10.1 pt | 3/4 | 0.33 | 0/0/3 | n/a | 68 / 46 | two_tone_pastel_pink_blue | 1/2 |
| [2502.13228](https://arxiv.org/abs/2502.13228) | ICML 2025 — Outstanding Paper | 2-col, body 10.0 pt | 4/4 | 0.75 | 0/0/4 | n/a | 39 / 71.5 | soft_pastel_blue_pink_green | 1/1 |
| [2505.06708](https://arxiv.org/abs/2505.06708) | NeurIPS 2025 — Best Paper | 1-col, body 10.0 pt | 3/7 | 1.00 | 2/1/0 | 6.44/5.42 | 26 / 89 | seaborn_blue_viridis | 2/1 |
| [2510.22954](https://arxiv.org/abs/2510.22954) | NeurIPS 2025 — Best Paper | 1-col, body 10.1 pt | 8/16 | 1.00 | 1/1/6 | 5.81/5.81 | 183.5 / 72 | purple_cream_teal_mixed_raster | 1/2 |
| [2505.17638](https://arxiv.org/abs/2505.17638) | NeurIPS 2025 — Best Paper | 1-col, body 10.0 pt | 5/15 | 0.00 | 3/2/0 | 6.93/5.46 | 35 / 83 | dark2_purple_green_orange_teal | 3/2 |
| [2502.11089](https://arxiv.org/abs/2502.11089) | ACL 2025 — Best Paper | 1-col, body 11.0 pt | 7/7 | 0.14 | 4/3/0 | 6.6/6.34 | 36 / 27 | tab10_like_blue_orange_green | 3/2 |
| [2502.16173](https://arxiv.org/abs/2502.16173) | ACL 2025 — Outstanding Paper | 2-col, body 11.0 pt | 10/20 | 0.20 | 6/2/2 | 5.62/4.37 | 46 / 35.5 | dense_categorical_tab10 | 1/2 |
| [2412.09871](https://arxiv.org/abs/2412.09871) | ACL 2025 — Outstanding Paper | 1-col, body 9.9 pt | 8/8 | 0.00 | 6/0/2 | 6.04/5.78 | 76.5 / 73 | pastel_fill_with_warm_categorical | 2/2 |
| [2402.17721](https://arxiv.org/abs/2402.17721) | CHI 2025 — Best Paper Award | 2-col, body 8.9 pt | 4/10 | 1.00 | 0/0/4 | 9.5/8.14 | 51.5 / 33 | sage_green_on_slate | 2/1 |
| [2404.15150](https://arxiv.org/abs/2404.15150) | CHI 2025 — Best Paper Award | 2-col, body 8.9 pt | 11/11 | 0.82 | 9/1/1 | 3.65/2.73 | 78 / 35 | navy_indigo_with_coral_blue_yellow | 1/1 |
| [2409.08895](https://arxiv.org/abs/2409.08895) | CHI 2025 — Best Paper Award | 2-col, body 8.9 pt | 10/10 | 0.80 | 0/0/10 | n/a | 58 / 44 | photographic_teal_red | 0/2 |

Layout is measured from the arXiv PDF, not assumed from venue name: 7 sampled
PDFs are two-column and 5 are single-column (some arXiv editions, e.g. the
fairmeta and deepseek-class templates, use a single wide column). All 12
arXiv e-print sources and PDFs downloaded successfully; official award pages,
ACL Anthology links and ACM DOI links are recorded in the contract.

## Measurement definitions

- **Caption words.** Whitespace tokens containing a letter after stripping
  TeX comments, math segments, cite/ref/label arguments, control sequences,
  punctuation and a leading duplicated "Figure N." prefix. This counts prose
  words rather than numeric axis ticks.
- **In-figure words.** For PDF assets, alphanumeric tokens from extracted PDF
  text spans. For raster assets with no extractable text, RapidOCR tokens are
  counted separately (`median_in_figure_words_ocr`) and combined only as an
  estimate (`median_in_figure_words`). Numbers are approximate for OCR.
- **Effective font size.** Asset text font size (character-weighted median and
  10th percentile) multiplied by printed width divided by asset page width.
  Printed width comes from the `\includegraphics` width/height option and the
  measured column/text width. Subfigure/minipage and height-specified assets
  are approximated. For raster assets, OCR line-box height scaled to printed
  width is reported separately, not as a true font point size.
- **Margins/whitespace.** Fraction of asset page width/height outside the
  union bounding box of text, drawings and images, ignoring near-white
  full-page background rectangles. `content_area_fraction` is bbox area over
  page area. This is asset whitespace, not final page whitespace around a
  float.
- **Panel arrangement.** Parsed from subfigure/subfloat/subcaptionbox/minipage
  environments, multiple `\includegraphics` occurrences, (a)/(b) labels in
  asset text or caption, and tcolorbox prompt floats with no image asset.
- **Medium.** `vector`: PDF asset with raster area fraction below 0.05 and
  vector drawings/text; `mixed`: 5–60% raster area or mixed asset formats;
  `raster`: raster image file or PDF with at least 60% raster area. No TikZ
  picture environments or HTML/SVG/JS figure assets were found in any sampled
  main-body float; all shipped figures are static `\includegraphics` PDF, PNG
  or JPG assets.
- **Palette.** Chromatic colours (chroma > 18, not near-black/near-white)
  merged in RGB distance < 35; PDF colours come from vector fills, strokes and
  text, raster colours from median-cut pixel quantization. Palette class names
  are descriptive labels, not brand specifications.
- **Caption-free comprehension rubric.** Coded 0–3 for two representative
  figures per paper (the first and second main-body graphic figures):
  0 = unintelligible without caption (raw visual, no self-describing
  title/labels/legend); 1 = caption-dependent (content visible, but panel or
  condition mapping or takeaway requires the caption); 2 = mostly
  self-contained (title/axes/legends/panels identify the comparison; caption
  supplies setup or definitions); 3 = self-contained (in-figure labels, axes,
  legends and annotations recover the main comparison/mechanism without the
  caption). Scores are worker-coded annotations from extracted vector text,
  OCR text, captions and layout — not a human reader study.

## Findings

### Layout, columns and whitespace

- **Float class follows purpose.** Over 80 main-body figures, 42 are
  `double_column_full`, 3 `double_column_inset`, 27 `single_column_full` and 8
  `single_column_partial`. The per-paper median `figure*` share is 0.78:
  NeurIPS and CHI samples are dominated by full-width figures, while ACL
  papers pair wide overview figures with compact single-column plots.
- **Near-full occupancy is normal.** Median occupied width fraction is 1.0;
  69/80 main-body figures fill at least 85% of their chosen column or text
  width. Partial floats are usually small conceptual motifs or single-panel
  theory sketches, not shrunk multi-panel charts.
- **Assets are tightly cropped.** Median content-area fraction is 0.973;
  overall median margins are 0.003–0.005 of page width/height (per-paper
  medians 0.00–0.02), with only a few outliers up to 0.06–0.14 from exported
  canvases. The figure visual, not an empty asset canvas, should fill the
  float.

### Panel arrangement

Counts across the 80 main-body figures: `single_panel` 61, `multi_asset_composite`
8 (stacked or side-by-side included assets), `precomposed_multi_panel` 5
((a)/(b)/... labels inside one asset), `subfigure_multi` 3, `minipage_multi`
3. Multi-panel designs are concentrated in wide `figure*` floats: overview
diagrams, multi-dataset ablation grids, and side-by-side qualitative cases.
The caption usually supplies a left/middle/right key, which is precisely where
caption-free comprehension suffers when the panels themselves are unlabeled.

### Typography and effective printed size

- **Vector text.** Median effective printed font size across paper medians is
  6.04 pt with a 10th-percentile median of 5.46 pt; per-paper medians range
  from 3.65 pt (2404.15150) to 9.50 pt (2402.17721, a vector PDF asset in an
  otherwise raster-heavy CHI paper). The smallest 10th-percentile labels reach
  2.0–4.5 pt on dense plots and maps (e.g. 2502.16173 fig 4 at 1.99 pt,
  2404.15150 figs 4–7 at 2.05–3.03 pt).
- **Raster text.** OCR line-box heights scaled to printed width have median
  4.01 pt across papers; the dense 2510.22954 map is ~1.39 pt. These are
  approximate heights, not font point sizes, but they confirm that
  downscaling large canvases into a column is the dominant legibility risk.
- **Body comparison.** Body font sizes are 8.9 pt (CHI), 9.9–11.0 pt (ACL) and
  10.0–10.1 pt (ICML/NeurIPS) in the sampled PDFs. Effective figure labels in
  the clearest figures sit close to body/caption scale; several award-winning
  figures still contain sub-5 pt labels when large assets are squeezed into a
  column or half-column.

### Words per figure and captions

- **Captions.** Overall median caption length is 43.5 words (per-paper medians
  median 45: ICML 46, NeurIPS 83, ACL 35.5, CHI 35). Long captions (75–153
  words) appear on multi-panel conceptual/empirical summaries; short captions
  (5–21 words) rely on strong in-figure labels. Captions carry setup and the
  takeaway, while panel identities should be visible inside the graphic.
- **In-figure text.** Median of per-paper medians is 54.75 in-figure words
  (ICML 62, NeurIPS 35, ACL 46, CHI 58). Compact conceptual figures and
  well-labeled result plots carry roughly 20–80 tokens; dense maps and
  taxonomies carry 183–415+ tokens and depend on zoom or caption. Raster-file
  figures required OCR for this metric (22/80 figures), and raster-in-PDF
  plots with no text spans were not OCRed, so values are approximate.

### Palette

Measured palette classes are semantic rather than uniformly categorical:
editorial/muted accent palettes (peach/mauve/blue cards, sage on slate,
pastel blue/pink/green, navy with coral/blue/yellow), constrained categorical
palettes (Dark2-like purple/green/orange/teal, tab10-like blue/orange/green,
seaborn blue plus viridis), and photographic/screenshot palettes where image
content dominates. Dense map papers (2502.16173, 2510.22954) use many hues
because categories are the data. The contract records top chromatic hex
colours and a descriptive class per paper; it does not prescribe a brand
palette.

### Vector, raster and HTML-generated figures

Main-body assets are static `\includegraphics` inclusions: 34 pure-vector,
13 mixed and 33 raster figures (22 wholly raster PNG/JPG figures and 11
PDF-only raster figures). Across 99 referenced asset occurrences, 76 are PDF,
19 PNG and 4 JPG. No TikZ picture environment, SVG figure asset
or HTML/JS figure appears in a sampled main-body float; all 12 papers ship
static PDF/PNG/JPG images. Several CHI figures are UI/photo captures (15/25
CHI main-body figures are raster), which is appropriate for interface evidence
but makes in-figure annotation and caption wording more important. If a
pipeline generates figures from HTML/CSS, it should export a deterministic
static PDF or high-resolution asset after labels are final, not embed
interactive HTML.

### Caption-free comprehension

Of 24 representative figures scored: 2 self-contained (3), 12 mostly
self-contained (2), 9 caption-dependent (1) and 1 unintelligible without the
caption (0). The self-contained examples pair a clear comparison with
in-figure titles, axes, legends and annotations — e.g. 2502.11089 Figure 1
(Performance on Benchmarks / Speed on Stages with series legends and speedup
callouts) and 2505.17638 Figure 1 (training time, quality, regimes and
tau_mem = tau_gen labels). Caption-dependent cases are mostly conceptual
sketches whose panel roles live only in the caption, or UI/photo composites
whose point is stated only in prose (2409.08895 Figure 1). The pattern is
consistent across venues: in-figure labels and legends do more for
understanding than caption length alone.

## Actionable constraints

The contract carries machine-readable entries with evidence and enforcement
hints; the rules are structural, not new tuning thresholds.

1. **C1 — Vector charts with live text.** Export charts/plots as vector PDF
   with live text labels; reserve raster for photographs, UI captures or
   genuinely raster imagery. Evidence: 34/80 main figures pure vector, 13
   mixed, 33 raster; 58/80 had machine-extractable PDF text, 22 required OCR.
2. **C2 — Size text at printed scale.** Compute printed width from the width
   fraction and the measured column/text width, then scale asset font sizes by
   printed width divided by asset page width. Evidence: median effective font
   6.04 pt, p10 5.46 pt; several figures fall to 2.0–4.5 pt; raster OCR line
   height median 4.01 pt. Treat sub-5 pt labels as a failure to fix, not a
   target.
3. **C3 — Match float class to panel width.** Use `figure*` for wide
   multi-panel comparisons/grids and a single-column `figure` for one compact
   panel; fill the chosen width. Evidence: per-paper median `figure*` share
   0.78; 42/80 `double_column_full`, 27/80 `single_column_full`, 69/80 fill at
   least 85% of their float width; 19/80 are multi-panel.
4. **C4 — Trim asset whitespace.** Crop exported assets to their content
   bounding box; keep only intentional internal spacing. Evidence: median
   content-area fraction 0.973 and overall median side margins 0.003–0.005 of
   page width/height (per-paper medians 0.00–0.02).
5. **C5 — Explicit panels.** Label every panel `(a)/(b)/...` or with a short
   title and name the condition/model inside each panel. Evidence: 19/80 main
   figures are multi-panel; captions repeatedly enumerate left/middle/right
   roles that should be visible in the graphic.
6. **C6 — Takeaway captions.** Open with a full-sentence takeaway, then
   define setup/panels; keep the caption complementary to visible labels.
   Evidence: median caption 43.5 words across figures (per-paper medians 35–83);
   captions up to 153 words carry complex summaries, terse captions rely on
   in-figure labels.
7. **C7 — Deliberate text budget.** Use concise axis/legend/condition labels
   and a few callouts; move prose and numeric tables to the body/caption.
   Evidence: median of per-paper medians 54.75 in-figure words; clearest
   figures use ~20–80 tokens, dense maps/taxonomies 183–415+.
8. **C8 — Semantic palette.** Use one accent for the proposed condition,
   neutral/desaturated context, and consistent colour roles across panels;
   avoid arbitrary rainbow assignments. Evidence: editorial muted palettes
   dominate conceptual figures; multi-hue tab10/seaborn maps appear where
   categories are the data.
9. **C9 — Static assets, not embedded HTML.** Ship static vector PDF or
   high-resolution raster; if HTML/CSS tooling generates a figure, export a
   deterministic static asset after labels are final. Evidence: no TikZ
   picture, SVG or HTML/JS figure assets in sampled main-body floats; CHI
   raster UI/photo captures (15/25) rely on annotations/caption.
10. **C10 — Caption-free comprehension.** Ensure a hero/result figure names
    what is plotted, the conditions/models and the key comparison inside the
    graphic; run a cover-the-caption check. Evidence: 24 scored figures — 2
    self-contained, 12 mostly, 9 caption-dependent, 1 unintelligible without
    caption; failures cluster in caption-only panel mappings and unannotated
    screenshot/photo grids.

## Do / don't recipes

| ID | Do | Don't | Why (sample evidence) |
|---|---|---|---|
| R1 | Export plots as vector PDF with live text; verify text extracts. | Export a large PNG canvas and downscale it into the column. | 34/80 pure vector; 22 raster-file figures needed OCR and lose searchable labels. |
| R2 | Compute printed font size = asset pt × (printed width / asset page width); resize labels until legible at final width. | Judge legibility on the unscaled asset or set 8–10 pt on a 2000 pt canvas. | Median effective font 6.04 pt; several figures shrink to 2–5 pt. |
| R3 | Use `figure*` with labelled (a)–(d) panels for multi-panel comparisons; align axes and widths. | Squeeze 3–4 panels into a narrow column or rely on the caption for panel order. | 42/80 full double-column floats; 19/80 multi-panel; panel labels drive comprehension. |
| R4 | Crop asset bounding boxes tightly and fill the float width; reserve compact internal margins for ticks. | Ship a large empty canvas or skinny centred plot with wide blank sides. | Median content-area fraction 0.973 and 0.003–0.005 median side margins; tight assets keep text larger. |
| R5 | Start captions with a one-sentence takeaway, then define setup/panels; ~25–50 words unless a conceptual summary needs more. | Use captions like "Results." or repeat body prose while the figure has no labels. | Median caption 43.5 words; long captions (up to 153) accompany conceptual summaries. |
| R6 | Name axes, conditions and model variants inside the figure; add at most a few concise callouts. | Put long sentences, dense numeric tables or unexplained abbreviations inside the plot. | Median in-figure words ~55; clearest panels use 26–45 labels; 180–415+ token figures need zoom/caption. |
| R7 | Use a semantic palette: one accent for the proposed condition, neutrals for context, consistent roles. | Assign arbitrary tab10/rainbow colours per panel or rely on colour alone. | Editorial muted palettes dominate conceptual figures; dense categorical maps only justify many hues when categories are data. |
| R8 | Cover the caption and ask whether the figure alone names the comparison and takeaway; add title/legend/panel labels if not. | Treat the caption as the legend for panel identity or condition mapping. | 24 representative figures range 0–3; failures cluster in screenshot/photo grids and caption-only mappings. |
| R9 | Annotate photos/UI captures with vector arrows/labels; export HTML-derived figures as deterministic PDF/high-res static assets. | Paste unlabelled browser screenshots or embed interactive HTML/JS as the only explanation. | No sampled main-body figure is HTML/TikZ; CHI papers with 15/25 raster UI/photo figures rely on caption text. |
| R10 | Use single-column `figure` for one panel; promote to `figure*` when panels, legend or labels need width. | Put a wide figure in one column and shrink all text, or use `figure*` for a tiny chart with large empty sides. | 78% median `figure*` share; only 11/80 are sub-85% partial/inset floats. |

## Limitations

- **Purposive small sample.** 12 papers (3 per venue), 80 main-body figures
  and 44 appendix/prompt-box figures. Award winners are not a probability
  sample of accepted papers, and venue comparisons are descriptive only.
- **arXiv editions.** Metrics come from arXiv e-print sources and PDFs captured
  2026-12-20; layout, column count, figure numbering and content may differ
  from camera-ready proceedings. Column count is measured from the PDF, not
  assumed from venue name.
- **Raster OCR is approximate.** 22 raster-file figures have no extractable
  text; word counts and some panel labels use RapidOCR and may include OCR
  errors or miss math/non-Latin symbols. Raster-in-PDF plots without text spans
  were not OCRed in this pass.
- **Font-size estimation.** Effective font is asset text size scaled by printed
  width divided by asset page width; subfigure/minipage and height-specified
  assets are approximated. For raster figures, OCR line-box height scaled to
  printed width is reported instead of a true font point size.
- **Whitespace definition.** Margins measure content bounding box against the
  asset page rectangle after ignoring near-white full-page backgrounds — not
  final page whitespace around a float.
- **Palette and comprehension annotations.** Palette clusters include image
  content for photos/screenshots; class names are descriptive, not brand
  specs. Caption-free comprehension scores are worker-coded annotations for 24
  figures, not a human reader study; confidence and basis are recorded per
  annotation in the contract.
- **HTML/TikZ absence.** No TikZ picture environment or HTML/SVG/JS figure
  asset appears in sampled main-body floats; this does not prove authors never
  used such tooling internally.
- **No causal claim.** The sample describes styles of high-scoring papers; it
  cannot show that copying a style improves acceptance or review scores.

## Verification

Run the contract guard and documentation gates after editing this document or
the JSON contract:

```sh
cargo test --locked --offline -p tofu-paper --test paper_figure_style_reference
make docs-paths-check
```

The guard validates schema fields, paper/venue counts, figure-count
arithmetic, comprehension rubric mapping, URL/scheme basics, constraint and
recipe structure, aggregate consistency, and that this document references the
contract and snapshot date.
