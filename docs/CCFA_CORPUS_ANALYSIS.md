# Empirical Analysis of 127 High-Citation CCF-A Papers (LaTeX Sources)

Authority record for the empirical visualization, LaTeX typesetting, table craft,
and human-reviewer prose patterns embedded into ToFu's native Rust paper
production pipeline (`packages/tofu-research/src/research/figures.rs`,
`writing_craft.rs`, `document.rs`, `venue.rs`, `packages/tofu-paper/src/novelty_engine.rs`,
`document_engine.rs`).

## Opening design in six recent award papers

These observations refer to the linked author PDFs. Page numbers count from
the first PDF page. The selection comes from the official
[CVPR 2025](https://cvpr.thecvf.com/Conferences/2025/News/Awards_Press),
[NeurIPS 2025](https://blog.neurips.cc/2025/11/26/announcing-the-neurips-2025-best-paper-awards/),
[ICLR 2025](https://blog.iclr.cc/2025/04/22/announcing-the-outstanding-paper-awards-at-iclr-2025/)
and [ICLR 2026](https://blog.iclr.cc/2026/04/23/announcing-the-iclr-2026-outstanding-papers/)
award announcements. Some overlap the samples below. The six cases illustrate
choices and cannot estimate acceptance rates or establish a style effect.

| Paper | First figure | What the opening makes clear | Question to transfer |
|---|---|---|---|
| [VGGT](https://arxiv.org/pdf/2503.11651#page=1) | p. 1 | Views of the same scene connect the input, reconstruction and predicted properties before the abstract. | Can the reader see the task and all outputs on a single instance? |
| [LLMs Get Lost](https://arxiv.org/pdf/2505.06120#page=1) | p. 1 | Two ways to present a request flank a plot of the performance gap. The example makes the intervention concrete and the plot shows how far the observation travels. | What stays fixed across the examples, and which aggregate checks their representativeness? |
| [Gated Attention](https://arxiv.org/pdf/2505.06708#page=2) | p. 2 | Candidate gate locations, performance and training dynamics sit together. The surrounding text introduces the competing explanations. | Which ablation isolates the operation and which diagnostic could contradict the explanation? |
| [AlphaEdit](https://arxiv.org/pdf/2410.02355#page=2) | p. 2 | The first graphic connects an objective change to representations and an output. A separate neighbor figure compares performance. | Can a reader follow the proposed change to an observable consequence before inspecting benchmark scores? |
| [Learning Dynamics of LLM Finetuning](https://arxiv.org/pdf/2407.10490#page=3) | p. 3 | The authors introduce the decomposition, then use a small controlled example to connect a training step to accumulated influence. | What minimal example lets a reader check the mathematical claim? |
| [Safety Alignment](https://arxiv.org/pdf/2406.05946#page=4) | p. 4 | An observed vulnerability motivates a hypothesis. A token-level diagnostic tests where behavior changes. | What measurement separates the proposed cause from alternatives? |

For a new manuscript, first inspect the closest comparable papers and the
target edition. Choose the visual by the reader's question. Carry over the
logic of the comparison, using the new paper's own words, examples, data and
graphics. A first-page float quota would exclude several of these openings.
See [the earlier blind comparisons](PAPER_STYLE_EVIDENCE.md) for why reviewer
preferences must be measured independently of the writing instructions.

## Corpus

- **Size:** 127 real arXiv LaTeX source trees (`100%` parsed `.tex` sources,
  **1,164,611** body prose words analyzed; collected 2026-12-12 via OpenAlex +
  arXiv `e-print`).
- **Impact:** Median **3,919 citations** (range up to >150,000), spanning
  NeurIPS, ICML, ICLR, CVPR, ICCV, ACL, KDD, SOSP, and frontier 2024–2026
  high-citation works (including Attention Is All You Need, BERT, ViT, LoRA,
  SimCLR, CLIP, DDPM, MAE, LDM, FlashAttention/2, Chain-of-Thought, DPO, RAG,
  GQA, ControlNet, SAM/SAM 2, 3DGS, SD3, VAR, vLLM, SGLang, Mamba/2, GaLore,
  GraphRAG, HippoRAG, DeepSeek-V3/R1, SWE-bench, H2O, SnapKV, KIVI, etc.).

## 1. LaTeX Visualization & Typesetting Craft

| Measured Property (127 LaTeX source trees) | Observed Value | Pipeline Design Action |
|---|---|---|
| Pure vector PDF / TikZ figure assets | **92.1%** | Emit 100% vector TikZ/pgfplots standalone PDFs; zero low-DPI raster charts. |
| `booktabs` (`\toprule`/`\midrule`/`\bottomrule`) | **96.1%** | Enforce `booktabs` in all generated tables; eliminate cluttered box grids. |
| `\cmidrule` hierarchical multi-level table headers | **44.9%** | Support grouped benchmark headers with trimmed `\cmidrule(lr){...}`. |
| `$\pm$` uncertainty / variance reporting | **48.8%** | Format `mean ± std` cleanly (inline or compact subscript `$x_{\pm s}$`). |
| `\textbf{}` best + `\underline{}` second-best ranking | **30.7%** | Automatically bold best & underline second-best per metric column. |
| Metric direction arrows (`$\uparrow$` / `$\downarrow$`) | **29.9%** | Always annotate column headers with `$\uparrow$` or `$\downarrow$`. |
| Subtle row/cell tinting (`\rowcolor` / `\cellcolor`) | **15.7%** | Subtle editorial blue/gray tint (`#EBF1FA` / `gray!10`) on `Ours` row. |
| Two-column spanning `figure*` | **51.2%** | Support both single-column `figure` and wide `figure*` for overview/multi-panel plots. |
| Multi-panel subfigures (`subfigure` / `groupplot`) | **27.6%** | Provide native `pgfplots` `groupplot` 2–3 panel generator with shared top legend. |
| Figure 1 anchored inside Introduction | **59.7%** | Plan & generate Figure 1 (paradigm-contrast / architecture overview TikZ diagram) early. |
| Median figures / tables per paper (incl. appendix) | **9 figs / 10 tabs** | Support multi-figure & multi-table manuscripts, not a single `fig1.tex`. |
| Median caption length | **23 words** (bold lead-in in **20%**) | Require self-contained captions stating takeaway + experimental setup. |

### Concrete LaTeX Craft Patterns Extracted from Real Exemplars

1. **Multi-panel scaling & comparison curves (Chain-of-Thought `2201.11903`, BERT `1810.04805`, GQA `2305.13245`):**
   - Open two-spine axes (`axis x line*=bottom, axis y line*=left`, `tick align=outside`).
   - Borderless top/outside horizontal legend (`legend style={draw=none, ...}`) or direct `\node` callout labels on Pareto scatter plots (as in GQA `2305.13245`) to eliminate legend eye-ping-pong.
   - Dashed horizontal reference lines for ceilings/baselines (`line width=1.2pt, dashed`), `scale only axis`, subtle `dashed, gray!25` major gridlines, and `enlarge y limits={upper, value=0.18}` whenever `nodes near coords` is used.
2. **Muted editorial palettes (ViT `2010.11929`, Segment Anything `2304.02643`, DINOv2 `2304.07193`, Toolformer `2302.04761`):**
   - Avoid harsh primary RGB (`red`/`blue`/`green`). Top venues pair deep academic blue (`#0071BC` / `#2B5B84`), warm terracotta/vermilion (`#C85A32` / `#D55E00`), sage/emerald (`#2E8B57` / `#009E73`), muted slate (`#646464`), and soft 8–14% pastel tints (`#EBF1FA`, `#FDF0EA`, `#E9F5EE`, `#F2F2F2`) for diagram containers and `Ours` table rows.
   - Citation/link color uses deep blue (`#0071BC`) instead of default `hyperref` neon boxes.
3. **Architecture & Paradigm-Contrast Diagrams (SD3 `2403.03206`, GraphRAG `2404.16130`, SimCLR `2002.05709`):**
   - Layered TikZ styles (`rounded corners=4pt`, subtle tinted fills distinguishing frozen vs. trainable or prior paradigm vs. proposed mechanism, crisp `>=stealth` / `>=latex` arrows, circular operator badges `$+$`/`$\otimes$`, explicit braces/stage containers).
   - **Key reliability lesson for automated pipelines:** LLMs writing arbitrary raw TikZ coordinates routinely produce overlapping text boxes and broken connectors. Instead, ToFu emits deterministic, collision-free TikZ from typed structured diagram specifications (`ArchitectureDiagramSpec`), verified by standalone `pdflatex` compilation and visual inspection.
4. **Top LaTeX Packages Loaded Across Corpus:**
   `hyperref` (91%), `amsmath` (89%), `booktabs` (88%), `graphicx` (86%), `xcolor` (81%), `multirow` (75%), `amsfonts`/`amssymb` (74%), `microtype` (68%), `subcaption`/`caption` (54%), `enumitem` (49%), `amsthm` (40%), `cleveref` (33%), `tabularx`/`adjustbox` (30%), `algorithm`/`algpseudocode` (26%), `tikz` (25%), `colortbl` (23%).

## 2. Narrative Logic, Rigor & Human-Reviewer Prose Craft

| Measured Property (127 LaTeX papers, 1.16M words) | Observed Value |
|---|---|
| Abstract opening with `"In recent years / With the rapid..."` | **0 / 122 (0.0%)** |
| Abstract opening with substantive domain hook or direct `"We introduce..."` | **122 / 122 (100.0%)** |
| Median abstract length | **182 words** |
| Abstracts stating concrete quantitative numbers | **73.2%** |
| Median sentence length | **24.8 words** |
| Median `\paragraph{...}` micro-headings per paper | **14** |
| Papers with explicit Ablation studies | **62.2%** (71.9% in top-57 landmarks) |
| Median numbered equation environments | **5.0** (8.5 in top-57 landmarks) |
| Papers with Algorithm pseudocode blocks | **19.7%** (26.3% in top-57 landmarks) |
| Related Work placement | Early Sec. 2: **39%**, Middle: **30%**, Late after Method/Experiments: **31%** |

### AI-Slop Incidence in Top Human CCF-A Papers (per 100,000 body words)

Across 1,164,611 words of high-citation human-authored LaTeX prose, classic LLM
cliché markers are virtually absent:

- `rich tapestry`, `ever-evolving`, `in today's era`, `game-changer`, `seamlessly integrates`, `in recent years, with the rapid development`: **0.00 – 0.09 / 100k words**
- `a myriad of`, `testament to`, `delves into`, `groundbreaking`, `unlock the potential`: **0.14 – 0.34 / 100k words**
- `plays a pivotal role`, `pave the way`: **0.43 – 0.60 / 100k words**

Consistent with `docs/PAPER_STYLE_EVIDENCE.md`:
- Do **not** ban calibrated scientific hedging (`suggests`, `likely`, `may`) — top human papers use calibrated hedging while avoiding defensive fence sentences (`"we do not claim"`, `"merely a first step"`).
- Do **not** force rigid bulleted contribution lists or mechanical `"RQ1/RQ2"` numbering (only 2/127 papers used explicit `RQ1`; top papers overwhelmingly use crisp thematic `\paragraph{...}` micro-headings).
- Keep the blind A/B judge strictly **style-blind** (task, venue, and candidate documents only — never leak lint/checklist rules into the pairwise judge).

## 3. Deep 2023–2026 CCF-A Best / Outstanding / Oral Paper Audit (30 Papers, 2026-12-13)

To calibrate ToFu's figure repertoire, section depth budgets, and anti-AI-slop rules directly against the highest-scoring recent main-conference manuscripts, we analyzed **30 real 2023–2026 CCF-A Best Paper, Best Paper Runner-Up, Outstanding Paper, and Oral/Landmark papers** (ACL 2025 Best NSA, NeurIPS 2025 Best Gated Attention & Runner-Up RL Reasoning, ICLR 2026 Outstanding Lost in Multi-Turn, ICML 2025 Outstanding Masked Diffusions & CollabLLM, CVPR 2025 Best VGGT, ICLR 2025 Outstanding AlphaEdit / ShallowSafety / LearningDynamics, NeurIPS 2024 Best VAR & TestTimeActiveFT, FlashAttention-3, Mamba-2, SimPO, DoRA, GaLore, SGLang, SnapKV, HippoRAG, SWE-bench, vLLM, DPO, Speculative Decoding, GQA, Tree of Thoughts, Self-RAG, RingAttention, DeepSeek-V3/R1).

### Structural & Visual Density (Main Body Only, Excluding Appendix)

| Dimension (30 Best/Outstanding/Oral Papers) | Median | IQR (25th–75th) | ToFu Enforcement |
|---|---|---|---|
| Total main-body words | **5,502** | 4,841–6,160 | `writing_craft::audit_manuscript_depth` calibrated to venue `page_limit` |
| Introduction words | **632** | 547–786 | Blueprint target 550–800w |
| Related Work / Background words | **555** | 389–827 | Blueprint target 450–750w (thematic `\paragraph` clusters) |
| Method words (~33% of paper) | **1,803** | 1,108–2,517 | Blueprint target 1,100–2,000w; drafted FIRST in scientist order |
| Experiments & Analysis words (~31%) | **1,718** | 1,206–2,020 | Blueprint target 1,200–1,900w with BAD vs. GOOD analytical exemplars |
| Limitations + Conclusion words | **293** | 195–447 | Blueprint target 180–320w + 160–260w |
| Body figures (60% multi-panel) | **8** | 5–9 | 12 pure-vector archetypes incl. `composite`, `architecture_flow`, `qualitative_case`, `stacked_bar`, `radar`, `multipanel` |
| Body tables | **3** | 2–5 | `render_booktabs_table_tex` with shrink-only `adjustbox`, zero-slit `\aboverulesep=0pt`/`\rowcolor`, `is_oracle` exclusion, `group_header`, optional ACL `caption_below`/`footnote` |
| Display equations | **12** | 4–20 | Math-aware escaping in all figures/tables + Method equation audit |
| Figure caption words | **34** | 25–48 | Self-contained 25–45w analytical captions |
| Inline citations / `\ref`+`\eqref` | **64** (`9.6/1k`) / **297** (`50.8/1k`) | — | Zero orphan floats (`unreferenced_labels` check) + live Symbol & Label Registry |

### Dominant Body Figure Archetypes (223 Main-Body Figures)

- **Scaling / training / dynamics curves (`15.7%`)**: `line` (unified `\sffamily`, white-halo markers, exact `log_x` ticks, balanced legend grids, shaded CI bands, `vertical_marker`, 2D collision-avoiding `annotations`, `clip=false`) and `multipanel` (`groupplot` supporting 2–6 panels incl. `2×2` / `3×2`, deterministic scoped legend IDs `tofuLeg<hash>`, union legends, `(a)/(b)/(c)/(d)` auto-prefixes).
- **Qualitative side-by-side case studies (`14.8%`)**: `qualitative_case` (pure TikZ prompt + equal-height baseline failure vs. proposed success cards with clipped left vertical accent stripes and `×`/`✓` verdicts, zero `tcolorbox` dependency).
- **Multi-branch architecture & overview diagrams (`14.3%`)**: `architecture_flow` (height-aware branch spacing, smooth rounded fan-out/fan-in buses, fusion operator circle, residual arc, bounding-box-anchored legend), `staged_pipeline`, `paradigm_contrast` (symmetric container widths, compact teaser mode, clipped left accent stripes), and `composite` (2/3/4-panel teaser with automatic compact/font harmonization).
- **Pareto / efficiency frontiers (`4.5%`)**, **Breakdown / ablation bars (`8.1%`)**, **Sensitivity heatmaps (`4.0%`)**, and **Multi-axis capability profiles**: `pareto` (white-halo markers, tinted `Ours` pills, polyline/leader collision avoidance), `bar` (horizontal 2-line wrapped category labels, per-bar error-bar & reference-line collision-free labels, horizontal mode), `stacked_bar`, `heatmap` (top title, dynamic cell width, WCAG 2.1 AA contrast, polarity-aware colorbar, inset gold best-cell border), `radar` (off-spoke bisector ring ticks with white pills, alternating ring bands, unified `\sffamily`), plus `render_algorithm_tex` (`Input:`/`Output:`, `▷` comments, `wide` option, complexity footer rule) and `render_takeaway_box_tex` (clipped rounded left accent bar). Four publication palettes are built in: `editorial`, `okabe_ito`, `nature` (NPG), and `acl`.

### Anti-AI-Slop Transition & Voice Law (per 1,000 Body Words)

Real CCF-A Best Papers avoid additive filler padding and lead with active scientific agency and causal explanation:

- **Additive filler transitions (per 1k words):** `crucially` **0.01**, `importantly` **0.12**, `furthermore` **0.26**, `notably` **0.27**, `additionally` **0.33**, `moreover` **0.37** (combined median ~1.36/1k). `writing_craft::lint_academic_prose` flags additive transition stuffing only when a >=150-word section exceeds **6.0/1k** (with >=3 occurrences) while never banning calibrated scientific hedging (`suggests`, `likely`, `may`, `indicates`).
- **Active agency (`we show/find/observe/propose/prove/analyze`):** **2.57 / 1k**.
- **Causal reasoning (`because/since/therefore/thus/due to/arises from/driven by`):** **2.66 / 1k** (tracked by `audit_manuscript_depth`).
