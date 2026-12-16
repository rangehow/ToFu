# Academic paper engine

## Scope

`packages/tofu-paper/` owns paper-domain logic: BibTeX/arXiv citation
verification, paper parsing, LaTeX/SyncTeX/build diagnostics, PDF fidelity,
review/report, podcast, terminology/translation, research pipeline, Overleaf
operations, and the shared hardened LaTeX compiler (`src/build_runner/`).

Entry points: `src/bib_citations.rs`, `src/build_runner/`, `harvest_pipeline.rs`, `paper_build.rs`,
`overleaf_*`, `pdf_fidelity.rs`, `project_overview.rs`, `review.rs`, `podcast.rs`, `prompts_and_report.rs`,
`research_pipeline.rs`, `terminology.rs`, `tex_diagnostics.rs`, `rpc.rs`.

## Boundaries

- This crate owns paper-domain policy and parsing; it does not own a browser,
  a provider transport or a generic task loop.
- Citation claims must be verified against the cited record; a missing or
  mismatched PID is a refusal, not a rewritten citation.
- A PDF/LaTeX build receipt names the exact source snapshot and toolchain; do
  not claim a build without its artifact.
- No invented numbers, references or venue rules. Evidence and the machine
  gates are in `docs/PAPER_QUALITY.md`, `docs/PAPER_CITATIONS.md` and
  `docs/DOCUMENT_PIPELINE.md`.
- The Rust compiler owner is `tofu_paper::build_runner`; do not add a second
  TeX runner.

## Verification

```sh
cargo test --locked --offline -p tofu-paper
make test-contracts
```

Golden-document fixtures and the comparison runner are described in
`docs/GOLDEN_DOCUMENTS.md`.
