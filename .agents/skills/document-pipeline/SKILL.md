---
name: document-pipeline
description: Tofu-native research-to-paper workflow on the current Rust stack: build a parsed paper corpus → produce_research (harvest → survey → ideate → evaluate → publish) → frozen-protocol experiments in Research Foundry → LaTeX draft with paper_build/paper_check/paper_review gates and verified citations → conference slides. Use for 论文写作/paper drafting, 文献调研到论文全流程, 找研究方向/新问题/新方法, or polishing a paper for ACL/EMNLP/ICLR/NeurIPS/ICML.
requires_tools: [produce_research, produce_slides, paper_import_arxiv, paper_cite_search, paper_build, paper_check, paper_review, research_workspace, research_document, web_search, run_command, read_files]
---

# Research-to-Paper Workflow (current Rust stack)

Authority: `docs/RESEARCH_CYCLE.md` (discovery chain, experiment validity),
`docs/PAPER_QUALITY.md` (paper gates), `docs/PAPER_CITATIONS.md` (citation
verification). Code: `packages/tofu-research/`, `packages/tofu-paper/`,
`packages/tofu-core-rs/src/engine/serve/research_*.rs`.

**Retired paths — do not use:** there is no `scripts/document_pipeline.py`,
no `.venv/bin/python3` entry point, and no venue-template pin registry in the
current Rust build (the Python pipeline was retired 2026-12-04 and its Rust
longform successor was removed in the 2026-12-08 wave6 purge). Verify the
target venue's current-year template, page limit and anonymity rules directly
from the official CFP/kit before claiming submission readiness; never infer
them from memory or a previous year.

## 1. Build the corpus (parsed papers are the entry ticket)

`produce_research` starts from already-parsed papers in the library
(at least three unique arXiv seeds). Discover and ingest them first:

- `web_search` (depth `standard`/`deep`) for field surveys, official sources
  and recent work; `paper_cite_search` (OpenAlex) for scholarly retrieval.
- `paper_import_arxiv` to fetch and parse a paper into the library
  (`parsedText` + hash are pinned at harvest; a changed source refuses the run).

## 2. Direction discovery: harvest → survey → ideate → evaluate → publish

`produce_research {direction, lang, n_ideas, seed_arxiv_ids}` (via
`search_tools("produce_research")` + `execute_tools`) starts a durable run.
With **no seeds**, pass `discovery_target` (3..200) instead: the resident
search job autonomously harvests the field (query rounds + citation graph),
parses papers into the library, and pins the discovered corpus before
harvest. Cross-run portfolio fingerprinting rejects mechanisms already
accepted in earlier runs before judging spends budget on them. A weekly
rolling scan is preconfigured in `evaluations/research-radar/definition.json`:

1. **harvest** — zero-model verification of pinned parsed sources.
2. **survey** — map/reduce/synthesis over the corpus; gaps must cite evidence
   cards bound to exact source spans. Excerpt coverage is not full-text proof.
3. **ideate** — candidates must link a real survey gap, name a failure cause
   and a new invariant, and survive structural gates plus novelty judging
   against retrieved neighbours (parameter-level deltas are capped).
4. **evaluate** — independent judges critique; evidenced objections trigger
   targeted revision; silence is not resolution.
5. **publish** — survey + accepted/rejected idea artifacts.

Poll the returned `task_id` (`GET /api/v4/research/records/{task_id}`); if a
stage stalls as interrupted, resume it through the research resume endpoint
instead of starting a duplicate run. Novelty/value labels are provisional and
limited to retrieved evidence — they are not proof of conference novelty.

## 3. Experiments: Research Foundry frozen protocols

Accepted ideas become hypotheses only through a frozen protocol
(dataset/split fingerprints, matched budgets, decision rule with direction,
minimum effect and uncertainty multiplier, paired seeds). Run experiments
through the research workspace actions; the server audits reported
observations against the frozen protocol. A compiled PDF or a self-reported
`status=verified` is never scientific support. Refuted hypotheses with scoped
negative results are valid outcomes — do not cherry-pick favourable runs.

## 4. Write and gate the paper

Two paths:

- **Fixed pipeline job** — `research_document {title, direction, idea,
  survey_md, sources_text, references_bib, page_limit, venue_label,
  judge_model}` runs intake → dossier → evidence → novelty → outline →
  draft → critique → monotonic revise → render (shared paper build) →
  blind A/B → deliver as one durable record. Any gate failure (unsourced
  numbers, unresolved citations, page limit, blind loss) refuses delivery
  with the stage artifact retained. The template is a draft `article`
  class: venue conformance (official kit, page limits, anonymity) stays a
  manual pre-submission check against the current CFP.
- **Agent-driven drafting** — scaffold, write, and iterate with the paper
  tools below, using `research_workspace` (`get` / `save_draft`) to draft
  frozen Foundry protocols for accepted ideas.

Frozen-protocol experiments still run through Foundry action tasks;
`research_workspace` draft saves are refused once a workspace carries
evidence (runs/claims/selection are protected fields).

- `paper_scaffold` for a LaTeX skeleton; draft in the project tree.
- `paper_build` to compile through the shared build runner (retained,
  source-pinned receipts); `paper_check` for source/PDF quality rows
  (figures referenced, fonts embedded, overfull boxes, undefined refs).
- `paper_review` to get the structured review dossier; fill every rubric row
  and the claims-audit protocol, then revise against it.
- Citations: `paper_cite_search` / `paper_cite_insert` (DOI/OpenAlex/arXiv
  anchored) and `paper_citation_audit` before delivery. A resolved DOI proves
  the work exists — not that the citing sentence is supported by it.
- No invented numbers: every number in the text must trace to a dossier fact,
  result file or figure caption.

## 5. Conference talk

`produce_slides` with the delivered paper as `material` produces a native
editable PPTX with the paper's own figures; do not re-derive numbers from
memory when the manuscript exists.
