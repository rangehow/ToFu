# Research engine

## Scope

`packages/tofu-research/` owns the research program and longform document
engine: observation audit, evidence reduction, discovery, evaluation,
revision, venue/conformance, provenance, appendix, pipeline stages and the
research RPC surface.

Entry points: `src/research/` (`src/research/AGENTS.md`), `src/lib.rs`,
`src/error.rs`, `src/json_util.rs`, `src/zip_util.rs`, and
`src/bin/research_quality_compare.rs`.

## Boundaries

- This crate owns research/document domain logic; model calls, tool execution
  and durable Turn state stay with their owners.
- A claim/citation must resolve to recorded evidence; an unresolved number or
  reference is a refusal, not a rewrite.
- A venue template is pinned per edition and conformance-checked; do not
  invent a rule.
- A pipeline stage is resumable from its receipt and preserves source identity.
- No second document store; artifacts point to the accepted source snapshot.

## Verification

```sh
cargo test --locked --offline -p tofu-research
make test-contracts
```

Authorities: `docs/DOCUMENT_PIPELINE.md`, `docs/PAPER_QUALITY.md`.
