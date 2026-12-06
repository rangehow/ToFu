# Documentation guidance

## Scope

This file applies to `docs/`. The root `AGENTS.md` still applies. Documentation
describes the system that runs now; Git history is the archive.

## Start here

- `README.md` is the first-hop map.
- `ARCHITECTURE.md` owns process, layer, and dependency boundaries.
- The relevant file in `modules/` maps a domain to code and focused tests.
- Machine-readable contracts and their generated consumers override prose
  examples.

## Editing rules

- Keep `README.md` and `catalog.json` useful as navigation. There is no
  documentation catalog, length, link, prose, or generated-index gate.
- Update an authority document in the same change as the behavior or contract
  it describes. Reference guides may explain an authority but may not redefine
  it.
- Keep only current invariants, operations, and rationale. Remove completed
  plans, incident narratives, temporary audits, and superseded alternatives.
- Prefer links to canonical owners over copied schemas, field lists, commands,
  or inventories. Generated documents name their generator and are never
  hand-edited.
- Keep local links repository-relative and valid. Do not add secrets, private
  runtime data, or conversation transcripts.

## Verification

`docs/PACKAGE_MAP.md` is generated from `packages/**/Cargo.toml`; after adding,
renaming, moving or re-describing a crate, run `make package-map` and
`make package-map-check`.

`docs/stale_paths_baseline.json` is the burn-down baseline for retired paths in
legacy documents. Run `make docs-paths` for the report, `make docs-paths-check`
in a gate, and `make docs-paths-baseline` after deliberately tightening a
document. A new document must contain no stale repository paths.

When architecture ownership changes, run the owning crate's focused tests named
by its `AGENTS.md` and `make contracts-check` when a wire contract changed.
