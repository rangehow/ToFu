# Empirical Analysis of 127 High-Citation CCF-A Papers (LaTeX Sources)

Authority record for the empirical visualization, LaTeX typesetting, table craft,
and human-reviewer prose patterns embedded into ToFu's native Rust paper
production pipeline (`packages/tofu-research/src/research/figures.rs`,
`writing_craft.rs`, `document.rs`, `venue.rs`, `packages/tofu-paper/src/novelty_engine.rs`,
`document_engine.rs`).

## Titles and abstracts across recent venues

Snapshot on 2026-12-17. The descriptive question was whether an engineering
inventory in a title is a reliable signal of a strong paper. We separated
awards, review ratings and citation counts because each selects different work.
These are observational comparisons. They cannot establish that changing
punctuation, length or figure placement changes acceptance.

| Group | Titles | Colon | Question mark | Digit | Median title words | Median abstract words | Abstract with % |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| ACL long 2025–26, award matches | 67 | 53 | 1 | 5 | 10 | 166 | 18 |
| Other ACL long papers | 3,757 | 2,623 | 188 | 140 | 10 | 163 | 982 |
| ICLR 2025, mean rating ≥ 8 | 137 | 66 | 2 | 7 | 9 | 185 | 16 |
| Other rated ICLR 2025 acceptances | 3,566 | 1,823 | 114 | 233 | 9 | 187 | 371 |
| ICLR 2026, mean rating ≥ 8 | 18 | 8 | 0 | 3 | 9 | 186 | 2 |
| Other rated ICLR 2026 acceptances | 5,333 | 3,213 | 136 | 378 | 9 | 185 | 599 |

**Reproduction.** Read [ACL 2025](https://aclanthology.org/volumes/2025.acl-long/)
and [ACL 2026](https://aclanthology.org/volumes/2026.acl-long/) excluding the
volume records. Match the official [2025](https://2025.aclweb.org/program/awards/)
and [2026](https://2026.aclweb.org/program/best_papers/) award lists by normalized
title. Resolve the typography variants in [Pre³](https://aclanthology.org/2025.acl-long.551/)
and [I0T](https://aclanthology.org/2025.acl-long.1319/) by Anthology ID.
Only matched long papers enter the award row. One other ACL paper lacked
an abstract. For [Paper Copilot's OpenReview aggregates](https://github.com/papercopilot/paperlists/tree/main/iclr)
use the annual JSON files (LFS SHA-256 prefixes `d288d0348d12` and `3f5dd3a3b627`),
positive `rating_avg[0]` and exactly Poster, Spotlight or Oral status.
The ≥ 8 split describes this sample only. Rating scales and decisions vary
by year, and the 2026 high-rating group is small. Count whitespace-delimited
words after removing markup, literal punctuation, ASCII digits and a digit
followed by optional space and a percent sign. For even groups the table
uses the upper middle observation.

**Title decisions.** The medians barely separate groups. Colons are common
in the ACL sample and much less consistent in the ICLR sample. Neither
high group had a standalone decimal or integer followed by B for model
size. That pattern misses spelled-out units and is also rare in comparison
groups. An evaluation of scale can justify a number. In
[Mapping 1,000+ Language Models](https://aclanthology.org/2025.acl-long.1584/)
coverage is a contribution and the opening map makes it visible. A range
that simply lists training runs can move into the methods. Ask what would
change in the claim if the range disappeared. Preserve an earned hook,
then check that its subtitle names the actual probe.

**Abstract decisions.** A percentage sign is a poor proxy for evidence.
Name one matched comparison in its original units, with the subject and
setting of that comparison. Where a mechanism is proposed, indicate the
control that could have made it fail. A reversal on natural data belongs
beside the result it narrows. In a theory paper give the condition under
which a result holds and an example that distinguishes it from the nearest
prior statement. The body should develop the reason for expecting the
opposite outcome, then subject it to a test.

As a separate high-rating example, [Synthetic continued pretraining](https://proceedings.iclr.cc/paper_files/paper/2025/file/6dcf277ea32ce3288914faf369fe6de0-Paper-Conference.pdf)
had a mean of 8 in the 2025 dataset. A three-word title names the general
operation. The abstract moves from redundant evidence on the web to a
small corpus where a fact might appear only once. The introduction asks
why ordinary paraphrasing should be enough. Figure 1 illustrates the
generation process and section 4.2 returns to the source-only and paraphrase
baselines. A reusable writing test is whether a skeptical reader's simplest
alternative in the introduction becomes an actual control in the results.

### How the opening hands off to the body

We read the introductions, first visuals and corresponding arguments in
ten purposively chosen full texts. Page numbers count from the first PDF
page. OpenAlex citation counts for the first three were 15,785, 7,679
and 1,342 in this snapshot. Counts can change and favor older work.
Four of ten first figures were on page one, four on page two, one on
page three and one on page seven.

| Paper | Opening evidence | What the body must deliver |
| --- | --- | --- |
| [BART](https://aclanthology.org/2020.acl-main.703/) | p. 2, contrast information flow across architectures | Separate what can be attributed to corruption from what can be attributed to the architecture. |
| [Lost in the Middle](https://aclanthology.org/2024.tacl-1.9/) | p. 2, accuracy against evidence position | Vary position while keeping the task recognizable. Compare multi-document QA with key retrieval to probe the explanation. |
| [ALCE](https://aclanthology.org/2023.emnlp-main.398/) | p. 1, an input, passages and a cited response | Evaluate answer quality and support for each attribution separately. |
| [Native Sparse Attention](https://aclanthology.org/2025.acl-long.1126/) | p. 1, accuracy and efficiency | Explain the operations behind the tradeoff and give measured costs under stated hardware conditions. |
| [Language Models Resist Alignment](https://aclanthology.org/2025.acl-long.1141/) | p. 1, behavioral trajectory | Give an operational meaning to the headline metaphor and test the mechanism that would explain the trajectory. |
| [A Theory of Response Sampling](https://aclanthology.org/2025.acl-long.1454/) | p. 2, a motivating contrast | Turn the observation into a precise question and derive predictions whose assumptions a reader can inspect. |
| [Log-likelihood map](https://aclanthology.org/2025.acl-long.1584/) | p. 1, a map of the population | Explain the representation and test which model relationships it preserves. |
| [Memory efficiency in sentence processing](https://aclanthology.org/2026.acl-long.1550/) | p. 2, resource and noise model | Connect an unobserved cognitive construct to an observable prediction. |
| [Local attention](https://aclanthology.org/2026.acl-long.1739/) | p. 3, a forbidden automaton configuration | Define the object before giving the visual witness and formal argument. |
| [The Imperfective Paradox](https://aclanthology.org/2026.acl-long.689/) | p. 1, minimal examples in a table, p. 7, first figure | Let readers make the inference themselves before reporting aggregate prompting effects. |

Use the same choice when revising. Retain a visual only if its comparison
can be stated in a sentence and the main text returns to it. Check the
actual compiled page, column width, units and uncertainty. Preserve the
underlying values and provide a table for seed variation when showing means.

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

## 4. Exact Body-Fill, Anti-Limitations-Padding, Section Balance & Rich Appendix Gate (2026-12-22)

Single-authority enforcement lives in `tofu_research::research::paper_depth::audit_manuscript_completeness`, wired directly into `paper_audit`, `paper_panel_review`, and `tofu_paper::project_overview::derive_submission_readiness`:

| CCF-A Structural Gate | High-Scoring Paper Contract | Blocking Enforcement |
|---|---|---|
| **Exact Body-Fill** | Full `page_limit` pages (8p ICML/ACL, 9p NeurIPS/ICLR) genuinely filled with substantive prose/visuals | Blocks `body_pages < page_limit` AND sparse final body page (`< 180` words w/ float or `< 360` words text-only before Refs/exempt sections) AND `body_words < 3,400`. |
| **No Limitations Padding / Bloat** | Concise honest scope boundaries (`Limitations + Conclusion` combined median `293w` across 30 Best Papers); ACL exempt `Limitations` strictly after body end | Blocks ACL `Limitations` placed before `\label{tofu-pipeline-body-end}`; blocks `Limitations > 280w` or `> 7.5%` body (ICML/NeurIPS/ICLR) and `> 360w` (ACL); blocks `Conclusion > 320w`. |
| **Section-by-Section Balance** | Every canonical section meets 30-paper CCF-A Best Paper floor (Abstract `110–300w`, Intro `>= 400w`, Related Work `>= 320w` & `>= 8` cites, Method `>= 550w`, Experiments & Analysis `>= 1,100w`) | Deterministic blocking errors per starved/bloated section + mandatory 8-section `section_audits` rubric (`< 6.5/10` blocks `accepted_ccfa`) in `paper_panel_review`. |
| **Substantive Rich Appendix** | Complete proofs/derivations, full hyperparameters & compute accounting, extended per-seed/per-family/ablation breakdowns, and qualitative error/case traces | Blocks `!has_appendix`, `appendix_pages < 4`, `< 3` sections, `< 1,200` words, `< 2` appendix tables/figures/algorithms/proofs, or `< 3/4` empirical verification pillars. |

## 5. Extreme End-to-End Quality & Resilience Gates (2026-12-23)

Six additional chassis-level deterministic & cross-runtime mechanisms eliminate the remaining failure modes between clean LaTeX compilation and CCF-A Oral/Best Paper execution:

| Mechanism | Owner Module | Contract & Blocking Invariant |
|---|---|---|
| **PDF Physical Layout & Float Physics Gate** | `packages/tofu-paper/src/pdf_layout_physics.rs` (wired into `project_overview.rs`, `paper_studio.rs`, `paper_panel.rs`) | Parses `pdftotext -bbox-layout` XML coordinates to block: (1) main-body `Figure`/`Table`/`Algorithm` floats drifting into `References`; (2) cross-page float numbering inversions; (3) ACL exempt `Limitations` headings rendering on `page <= page_limit`; (4) severe two-column ink underfill on the final body page; (5) microscopic `\resizebox`-crushed table typography (`< 4.5pt` TeX `\tiny` floor). |
| **Four-Way Claim–Metric Reconciliation & Metric Macro Lock** | `packages/tofu-research/src/research/metric_reconcile.rs` (`paper_audit(action="lock_metrics")`) | Cross-checks high-precision empirical decimals across Abstract $\leftrightarrow$ Body $\leftrightarrow$ Tables $\leftrightarrow$ embedded vector `figures/*.pdf` text $\leftrightarrow$ frozen JSON source artifacts using exact printed-digit rounding tolerance (`0.5 × 10^-d`). Emits SHA-256-bound `generated_metrics.tex` + `.tofu/metrics_lock.json` and blocks stale locks or drifted Abstract headline metrics. |
| **314-Icon Flat-Vector Platform + Chromium DOM Collision Audit + 15s Blind-Figure Test** | `figure_icons_extended.rs`, `figure_studio.rs`, `figure_render.rs`, `paper_panel.rs` (`action="blind_figure_check"`) | Expands zero-dependency 24×24 duotone scientific flat-vector icons from 44 to **314** across 12 ML/NLP/Systems domains; runs a read-only Headless Chromium `getBoundingClientRect()`/`getComputedStyle()` DOM audit pass on script-free HTML figures catching real text clipping, overlaps, and canvas overflow; adds caption-free standalone visual comprehension testing (`< 6.5/10` fails). |
| **Authoritative BibTeX Verifier & Top-5 Novelty Delta Matrix** | `packages/tofu-research/src/research/pre_writing_gate.rs` + `paper_studio.rs` (`verify_bib_online`) + `paper_panel.rs` | Audits `.bib` entries against cached/live Crossref & OpenAlex metadata (`.tofu/bib_verification_cache.json`) to block title hallucination, year mismatch, and arXiv-as-main-conference venue inflation; constructs a Top-5 concurrent-work Novelty Delta Matrix from `.tofu/paper_novelty_audit.json` checking explicit Related Work contrast. |
| **Diff-Bound Rebuttal & Persistent Issue Ledger** | `packages/tofu-research/src/research/iteration.rs` (`.tofu/issue_ledger.json`) + `paper_panel.rs` | Assigns stable `ISS-NNN` IDs to every fatal flaw, major weakness, and `< 6.5` section gap; injects open issues + author point-by-point `responses` + `git diff --stat` into independent reviewers' next round and blocks `accepted_ccfa` whenever a reviewer flags `unresolved_cosmetic` (surface-only prose edits). |
| **Pre-Writing Readiness Kill-Switch & `local_cli` Panel Fallback** | `pre_writing_gate.rs` (`paper_audit(action="pre_writing_gate")`) + `paper_panel.rs` (`AcpRuntime` fallback) | Gates LaTeX drafting on 5 empirical readiness pillars (`>=2` model families/datasets, `>=3` baselines incl. contemporary SOTA, paired statistical uncertainty, `>=2` mechanism ablations, candid failure boundary); adds authorized cross-runtime `local_cli` ACP failover (`local_cli:antigravity` / `local_cli:opencode`) to `paper_panel_review` so quota-exhausted HTTP APIs never paralyze multi-family reviews. |
| **Table 2-Decimal Numeric Hygiene Gate** | `packages/tofu-paper/src/document_engine.rs` (`audit_table_decimal_precision`) + `paper_table` defaults | Mathematically verifies per column whether `>2` decimal places are genuinely needed to break a 2-decimal tie or report tiny values (`<0.01`, $p$-values, learning rates); blocks gratuitous 4+ decimal dizziness (`[table_excessive_decimal_precision]`) and warns on unjustified 3-decimal spam. |
| **Restrained Scholarly Figure Aesthetic & Anti-Pastel-Card Gate** | `packages/tofu-research/src/research/{figure_render.rs,figure_studio.rs,figure_blueprints.rs,figure_depth_audit.rs}` + `paper_panel.rs` | Enforces Nature/Distill/ICML-Best-Paper visual restraint both statically and in Chromium computed-style DOM audits: pure-white `#FFFFFF` / neutral `#F7F8FA` surfaces with crisp hairlines, blocking AI/Tailwind pastel-tinted card mosaics (`ai_pastel_card_mosaic`) and rainbow `>=4`-hue palettes (`excessive_accent_palette`), plus universal rejection of `✓`/`✗` UI badges and qualitative `Hi/Lo` axes across every figure role. Quantitative bar/scatter charts prefer authentic LaTeX `pgfplots`/TikZ templates matching document fonts. |
| **Geometric Arrow-Anchor Accuracy Gate** | `packages/tofu-research/src/research/figure_render.rs` (`DomLayoutAudit.arrow_misaligned_count`) + `packages/tofu-paper/src/document_engine.rs` (`pgfplots_figure_quality_audit`) | Computes exact rendered SVG arrow tip coordinates via `getPointAtLength()` + `getScreenCTM()` in Chromium DOM audits to flag floating tips (`>16px` from any target), arrowheads stabbing inside `<text>`, and deep box penetration (`>11px`); flags unanchored `pgfplots` arrows lacking `shorten >=` standoff. |
| **Anti-AI Excessive Inline Bold Gate** | `packages/tofu-research/src/research/writing_craft.rs` (`lint_academic_prose`) + `paper_panel.rs` | Blocks AI-style inline `\textbf{}` clutter in main-body prose (`[ai_excessive_inline_bold]`, excluding tables, captions, `\paragraph{}`, and `\item \textbf{}` lead-ins) so manuscripts read with restrained academic typography. |
