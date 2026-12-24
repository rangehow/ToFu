# Mechanism Architecture & Graduation Ladder

Authority record for how ToFu turns recurring domain workflows (starting with
end-to-end research → ideation → experiment → vector figure → CCF-A LaTeX
paper → simulated peer review → conference slides) into long-lived mechanisms
that can be optimized centrally and lift **both** frontier models and smaller
writer models (such as `deepseek-v4.1-flash-1017`).

Related authorities: [DOCUMENT_PIPELINE.md](DOCUMENT_PIPELINE.md),
[CONTEXT_INJECTIONS.md](CONTEXT_INJECTIONS.md),
[AGENT_CAPABILITY_GUIDE.md](AGENT_CAPABILITY_GUIDE.md),
[TOOL_SEARCH_EXECUTION_GATEWAY.md](contracts/TOOL_SEARCH_EXECUTION_GATEWAY.md),
[MONOREPO.md](MONOREPO.md).

## Problem

Recurring multi-step capabilities in ToFu previously fragmented across four
incompatible mechanisms:

1. **Deferred plugin tools (`produce_research`, `produce_slides`, `produce_video`,
   `produce_report`, `papers`)** sit behind `search_tools` / `execute_tools`
   to keep wire tool schemas small. Without a name-only capability map in
   context, models—especially small/fast models—either did not know a workflow
   existed or guessed vague keywords and entered zero-result search loops.
2. **Skills (`SKILL.md` + `<available_skills>`)** are voluntary, alphabetically
   truncated at 1,200 tokens, and prose-only ("context, never authority"). They
   cannot enforce deterministic invariants (like escaping `%` in LaTeX,
   preventing invented numbers, or verifying citations) on a small writer model.
3. **Memory (`My Context` / `relevant_memories`)** is owner-preference and
   probabilistic lesson recall (auto-learned items stay unconfirmed out of
   Phase 1 `user_context`; BM25 prefetch admits at most 2 lessons). It is never
   a reliable workflow executor.
4. **Disconnected production islands**: `produce_research` (survey/ideation),
   `experiments` (experiment plan/analysis), `pipeline` (11-stage CCF-A
   paper pipeline), and `packages/tofu-media-studio/` (editable conference PPTX) shared the
   same `AgentToolWorkflow` substrate (`packages/tofu-media-studio/`) but had
   no bridges between them and no multi-reviewer simulated CCF-A PC gate.

## Decision

### 1. The 4-Layer Mechanism Architecture

Every durable, continuously-optimizable capability in ToFu separates four
distinct responsibilities instead of overloading prompts or memory:

| Layer | Owner | Responsibility | Why both frontier & small models benefit |
|---|---|---|---|
| **1. Workflow Engine** | `packages/tofu-media-studio/` + domain owner (e.g. `packages/tofu-research/src/research/`) | Fixed typed stage graph (`AgentToolWorkflow`), deterministic hard gates, content-addressed checkpoints, asymmetric small-writer / frontier-judge routing, monotonic badness convergence | Replaces fragile free-form agent loops with deterministic structure; a single engine improvement lifts every model immediately |
| **2. Rule & Rubric Registry** | Domain rule registry (`packages/tofu-research/`, `style_rules.json`, `review`) | Versioned `lint` (deterministic prose/syntax check), `gate` (stage boundary check), and reviewer-only `checklist` rules with recorded provenance | Every human correction graduates once into machine-enforced rules rather than repeating ad-hoc prompts |
| **3. Zero-Bloat Discovery** | `packages/tofu-core-rs/src/engine/` (`deferred_capabilities`) + `lib/skills/` | Task-frozen `<available_capabilities>` name-only map of **authorized first-party** deferred tools grouped by domain (strictly excluding every MCP tool per owner decision 2026-11-13) + compact parameter signatures on `load_skill`'s `requires_tools` | Gives models exact tool names for 1-hop `search_tools("<exact_name>")` without bloating wire schemas or invalidating prompt caches |
| **4. Evaluation Ratchet** | Paired benchmarks + single style-blind A/B judge (`pipeline._judge_pair`) + multi-reviewer CCF-A PC simulation (`review.committee_review`) | Measures before/after lift across real tasks with frontier judges (`gpt-5.5`, `gpt-6.1-sol`); changes stay only when they empirically win | Prevents regressions and turns model-specific failures into measurable, permanent chassis fixes |

### 2. The Mechanism Graduation Ladder

When a new requirement or recurring failure appears, promote it only as far up
the ladder as its frequency and reliability demand:

1. **One-off conversation correction** → solve immediately in the active turn.
2. **Standing personal rule → My Context (`user_context`)** → owner-confirmed
   cross-project preference (voice, language, review strictness).
3. **Evolving procedure → Skill (`SKILL.md`)** → human-readable runbook linking
   CLI/tool commands (`requires_tools` automatically surfaces authorized
   parameter signatures on `load_skill`).
4. **Recurring defect → Rule Registry (`lint` / `gate` / `checklist`)** →
   deterministic check (e.g. `draft.latex-syntax` catching unescaped `%`) or
   independent reviewer checklist item.
5. **High-value end-to-end deliverable → Code-owned `AgentToolWorkflow` +
   Evaluation Ratchet** → fixed stages, hard gates, monotonic convergence,
   asymmetric small-writer + frontier-judge routing, and paired evaluation.

### 3. Lifting Small Writer Models (Empirical Design)

Live baseline evaluation of `deepseek-v4.1-flash-1017` on the unmodified ACL
sample paper exposed concrete mechanical failure modes that no prompt tweak
alone could reliably prevent:

- **Silent LaTeX truncation from bare `%`** (`61.5%` commented out 80% of the
  compiled abstract while LaTeX exited 0) → solved by deterministic
  `draft.latex-syntax` (`rules::latex_syntax_errors`) + instant per-section
  micro-repair (`draft-fix:{sid}` / `revise-fix:{sid}`).
- **Silent discard of 5/7 revised sections** because the writer prepended
  `\section{...}` inside `<latex>` during revision → solved by explicit prompt
  guidance + deterministic single-leading-`\section` stripping while still
  refusing mid-body `\section` commands.
- **Synthetic `relatedc1` keys + missing bibliography in judge text** causing
  frontier reviewers to penalize real literature as placeholder citations →
  solved by canonical author-year novelty BibTeX keys (`_canonical_bib_key`)
  and appending a resolved `### References` block to `_submission_text`.
- **Serial drafting/revision latency (18.7 min)** and **single-shot blind
  revision** → solved by shared-prefix warmup (`abstract`) + parallel section
  drafting/revision and monotonic multi-round critique → revise → re-critique
  convergence bounded strictly by lexicographic `_review_badness` (zero
  arbitrary round-count hyperparameter).
- **OpenAlex HTTP 429 IP-budget exhaustion** blocking `deliver.references` →
  solved by Crossref + arXiv verification fallback in `packages/tofu-paper/`
  enforcing the exact same `0.85` title-similarity, year `±1`, and
  first-author-surname truth contract.

### 4. End-to-End CCF-A Paper & Slides Chain

The four previously disconnected islands now form one verifiable chain on the
shared CLI (`scripts/`) and library (`packages/tofu-research/src/research/`):

```text
produce_research (survey + open gaps + ideate)
   └─► packages/tofu-research/src/research from-research  ──► direction.json + references.bib + document_brief.json
   └─► experiments / results/summary.json + *.csv
   └─► packages/tofu-research/src/research generate-figures ──► pure-vector TikZ/pgfplots PDFs + 200-DPI PNGs + PDF QA
   └─► packages/tofu-research/src/research run              ──► 11-stage CCF-A LaTeX + monotonic revise + blind A/B + delivered PDF
   └─► packages/tofu-research/src/research simulate-review  ──► 3-specialist CCF-A PC (with visual PDF pages) + Area Chair decision
   └─► packages/tofu-research/src/research slides           ──► lossless material cards + embedded figure PNGs ──► conference_talk.pptx
```

## Alternatives Considered

- **Inlining all plugin tool schemas on the direct wire:** bloats every turn's
  tool manifest by thousands of tokens, hurts prompt caching, and degrades tool
  selection accuracy on smaller models. Rejected in favor of a compact name-only
  `<available_capabilities>` index (~60–180 tokens, task-frozen) plus exact-name
  disclosure via `search_tools`.
- **Relying solely on `SKILL.md` + Memory for paper quality:** small models
  routinely violate prose instructions (bare `%`, stray `\section`, attribution
  drift) and memory recall is probabilistic. Rejected in favor of code-owned
  deterministic gates + frontier-judge critique + monotonic convergence.
- **Adding a fixed `MAX_REVISE_ROUNDS` knob:** violates Design Principle 5
  (optimizations add no tuning hyperparameters). Rejected in favor of strict
  lexicographic descent on `_review_badness = (failed_checklist, -overall,
  -rubric_sum, open_findings)` paired with two-order style-blind adoption.
- **Creating new Python backend services/routes:** rejected per owner decision
  2026-11-30 (Rust-first for new backend runtime owners). All changes stayed
  strictly inside existing Python domain owners (`packages/tofu-research/src/research/`,
  `packages/tofu-core-rs/src/engine/`, `lib/skills/`, `packages/tofu-paper/`,
  lib/model_profiles/) and thin CLI/skill wrappers.
