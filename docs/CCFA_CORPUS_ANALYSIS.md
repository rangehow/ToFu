# Empirical Analysis of 127 High-Citation CCF-A Papers (LaTeX Sources)

Authority record for the empirical visualization, LaTeX typesetting, table craft,
and human-reviewer prose patterns embedded into ToFu's native Rust paper
production pipeline (`packages/tofu-research/src/research/figures.rs`,
`writing_craft.rs`, `document.rs`, `venue.rs`, `packages/tofu-paper/src/novelty_engine.rs`,
`document_engine.rs`).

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
