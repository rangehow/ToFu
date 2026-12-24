# `tofu-research` Research Program & Document Engine (`src/research/`)

Parent crate guide: [`../../AGENTS.md`](../../AGENTS.md).

## Scope & boundaries

Owns Tofu's pure-Rust (`#![forbid(unsafe_code)]`) research lifecycle and
longform manuscript domain logic: literature discovery & surveys, hypothesis
portfolios, frozen-protocol drafts, execution observation & evidence audits,
scientific reduction, resumable pipeline stages, venue conformance, figure
planning, and writing-craft quality evaluation (`docs/DOCUMENT_PIPELINE.md`,
`docs/PAPER_QUALITY.md`).

- **Owns**: research program state machines, venue catalog & conformance rules,
  evidence/claim provenance audits, resumable stage receipts (`*_resume.rs`),
  and manuscript/figure/survey domain projections.
- **Does not own**: LLM invocation or tool loops (`packages/tofu-core-rs/`),
  HTTP handlers (`packages/tofu-front-rs/host/src/routes/research*.rs`),
  durable database persistence (`packages/tofu-db/`, `packages/tofu-sql-authority/`),
  or LaTeX compilation (`packages/tofu-paper/`).

## Key entry points (1-hop map)

- **Core contracts, program & decisions**:
  - `mod.rs`, `contracts.rs` (wire/record schemas & validation),
    `program.rs` (research program lifecycle), `portfolio.rs` (direction &
    hypothesis portfolio), `decisions.rs` (gate decisions), `records_action.rs`.
- **Discovery, survey & frozen protocols**:
  - `discovery_lit.rs` (literature harvest & discovery records),
    `survey.rs` (structured survey synthesis), `protocol_draft.rs` (frozen
    experiment protocol authoring & locking).
- **Observation, audit & reduction**:
  - `execution_observation.rs` (run/metric observations),
    `observation_audit.rs` (claim/number-to-evidence provenance audit),
    `science_reduction.rs` (evidence reduction & synthesis).
- **Resumable pipeline stages**:
  - `analysis_resume.rs`, `evaluation_resume.rs`, `manuscript_resume.rs`,
    `published_resume.rs` — receipt-driven stage resumption preserving source
    identity across restarts.
- **Manuscript, venue & quality evaluation**:
  - `document.rs` (longform document structure & sections), `figures.rs`
    (figure specs & provenance), `figure_render.rs` (single-pass isolated CDP
    HTML/SVG -> vector PDF + DOM QA + `VisualScene` bundle on `tofu-visual`;
    CLI `../bin/figure_render.rs`), `figure_math.rs` & `figure_studio.rs`
    (thin facades over `tofu-visual` Computer Modern math & 304+ flat icons),
    `venue.rs` + `venue_catalog.json` (pinned
    edition templates & venue conformance rules), `venue_migrate.rs` (pure-Rust
    cross-conference LaTeX template migration, float adaptation, and section
    reconciliation), `writing_craft.rs`,
    `quality_eval.rs` (plus CLI comparator `../bin/research_quality_compare.rs`).

## Core data flow

1. Literature discovery (`discovery_lit.rs`, `survey.rs`) populates candidate
   directions in `portfolio.rs`, governed by `program.rs` and `decisions.rs`.
2. Selected hypotheses freeze an experiment protocol (`protocol_draft.rs`),
   capture `execution_observation.rs` results, and pass `observation_audit.rs`
   + `science_reduction.rs` before manuscript drafting.
3. Each pipeline stage (`*_resume.rs`) resumes idempotently from its stored
   receipt and feeds `document.rs`, `figures.rs`, `venue.rs`, and `quality_eval.rs`.

## Invariants & forbidden zones

- **Evidence-grounded claims only**: every claim, metric, and citation must
  resolve to recorded evidence; unresolved numbers or references fail closed
  as refusals, never silent rewrites.
- **Pinned venue conformance**: `venue_catalog.json` rules are pinned per
  edition; never invent ad-hoc venue exceptions in code.
- **No second document store**: artifacts reference the accepted source
  snapshot; `tofu-research` stays pure-domain with zero direct storage I/O.

## Verification

```sh
cargo test --locked --offline -p tofu-research
cargo clippy --locked --offline -p tofu-research --all-targets -- -D warnings
cargo fmt -p tofu-research -- --check
```
