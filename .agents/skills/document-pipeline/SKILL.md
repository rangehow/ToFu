---
name: document-pipeline
description: End-to-end CCF-A research paper and conference talk pipeline: survey/ideation bridge → experiments → pure-vector TikZ/pgfplots figures → 11-stage CCF-A LaTeX drafting with monotonic critique-revise convergence and blind A/B → multi-reviewer frontier-model simulated PC review → native conference PPTX. Use for 论文写作/paper drafting, 文献调研到论文全流程, 模拟审稿, 论文转PPT, or polishing a paper for ACL/EMNLP/ICLR/NeurIPS/ICML.
requires_tools: [produce_research, produce_slides, run_command, read_files]
---

# End-to-End Research, Paper, Simulated Review & Slides Pipeline

Authority: `docs/DOCUMENT_PIPELINE.md` and `docs/MECHANISM_ARCHITECTURE.md` in
the Tofu repository. Code: `lib/longform/documents/` and
`scripts/document_pipeline.py`.

## Prerequisites

- Tofu repository root (`TOFU`, holding `scripts/document_pipeline.py`) and the
  running Tofu server (`http://127.0.0.1:15000/v1/chat/completions`).
- TeX Live (`latexmk`, `pdflatex`, `pgfplots`, `natbib`) and poppler
  (`pdftotext`, `pdffonts`, `pdfimages`, `pdftoppm`).
- Always specify a writer model different from the frontier judge model
  (e.g. `--writer-model deepseek-v4.1-flash-1017` paired with
  `judge_model: gpt-5.5`, or `gpt-6.1-sol` for multi-model simulated PC review).

## End-to-End CCF-A Workflow

### 1. Survey & Ideation → Paper Directory (`from-research`)

Run `produce_research` (via `search_tools("produce_research")` + `execute_tools`)
to harvest papers, map open gaps, and score novel hypotheses, then initialize
the paper directory deterministically:

```bash
cd "$TOFU" && .venv/bin/python3 scripts/document_pipeline.py from-research \
  <research_output.json> --out <paper_dir> --venue acl --paper-type long \
  --writer-model deepseek-v4.1-flash-1017 --judge-model gpt-5.5
```

This creates validated `direction.json` (`tofu.research-direction/v1`),
canonical author-year `references.bib`, `survey.md`, and `document_brief.json`
(pre-wired with `"previous_pdf": "initial_draft"` for brand-new papers).

### 2. Experiments & Pure-Vector Figures (`generate-figures`)

Record verified experiment measurements in `<paper_dir>/results/summary.json`
and/or numeric CSVs (`results/*.csv`), then compile publication-grade
pure-vector TikZ/pgfplots figures (+ 200-DPI PNG previews & PDF font/vector QA):

```bash
cd "$TOFU" && .venv/bin/python3 scripts/document_pipeline.py generate-figures <paper_dir>
```

Register each figure (`label`, `file`, `caption`, `supports`) and each sourced
fact in `<paper_dir>/dossier.json`.

### 3. CCF-A Venue Verification (`venues` / `check-venue`)

```bash
cd "$TOFU" && .venv/bin/python3 scripts/document_pipeline.py venues
cd "$TOFU" && .venv/bin/python3 scripts/document_pipeline.py check-venue <edition>
```

### 4. 11-Stage Paper Writing, Monotonic Revision & Delivery (`run`)

For a fresh paper from `dossier.json` (or an existing LaTeX draft with
`--draft main.tex`):

```bash
cd "$TOFU" && .venv/bin/python3 scripts/document_pipeline.py run <paper_dir> \
  [--draft main.tex] --writer-model deepseek-v4.1-flash-1017
```

Key protections active for small and frontier writers alike:
- `draft.latex-syntax` catches unescaped `%`/`_` and unbalanced braces/environments before compile, with instant per-section micro-repair (`draft-fix:*` / `revise-fix:*`).
- Parallel section drafting/revision after shared-prefix warmup.
- Canonical author-year novelty citations + resolved `### References` in judge prompts.
- Monotonic multi-round critique → revise → re-critique convergence bounded strictly by lexicographic review badness and two-order style-blind A/B adoption.
- Delivery gate verifies 0 unsourced numbers (`deliver.provenance`), 100% public-index citation truth (`deliver.references`, with Crossref/arXiv fallback on OpenAlex 429), and official venue template conformance.

Exit codes: `0` delivered (`<paper_dir>/delivered/`); `2` stage gate refused
(inspect `<paper_dir>/.pipeline/artifacts/`, fix input, rerun to resume);
`1` setup/preflight failure.

### 5. Multi-Reviewer Top-Model Simulated CCF-A Peer Review (`simulate-review`)

Run a 3-specialist Program Committee (Technical Soundness & Experiments,
Novelty & Positioning, Clarity & Visual Presentation inspecting rendered PDF
page PNGs) + Senior Area Chair meta-review across top frontier models:

```bash
cd "$TOFU" && .venv/bin/python3 scripts/document_pipeline.py simulate-review \
  <paper_dir> --venue "ACL 2026" --models gpt-5.5,gpt-6.1-sol
```

Writes `simulated_pc_review.json` and `simulated_pc_review.md` with consensus
decision, per-reviewer scores, fatal flaws, and prioritized revision actions.

### 6. Conference Talk Slides (`slides`)

Convert the delivered paper and rendered figure PNGs into verbatim evidence
cards and build a native editable conference PPTX (`conference_talk.pptx`) via
ToFu's slide engine:

```bash
cd "$TOFU" && .venv/bin/python3 scripts/document_pipeline.py slides <paper_dir> \
  --lang en --max-pages 10 --style academic
```

### Diagnostics

- `status <paper_dir>/.pipeline`: stage artifacts and per-call model provenance.
- `rules paper`: active `lint`, `gate`, and `checklist` rules with origins.
- `provenance <paper_dir>/.pipeline`: read-only source-tracing audit.
- `conformance <paper_dir>/delivered/source --venue <v> --stage submission`: standalone official template conformance audit.
