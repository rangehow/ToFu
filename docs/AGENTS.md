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
  automatic catalog, length or prose gate; `make docs-paths-check` validates
  generated path/catalog references and `make package-map-check` validates crate
  guides.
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

`docs/PACKAGE_MAP.md` is generated from the root workspace members plus
`packages/**/Cargo.toml`; after adding,
renaming, moving or re-describing a crate, run `make package-map` and
`make package-map-check`. The check also fails a new first-party crate without
an `AGENTS.md`/`README.md` owner guide, and a mixed-tail crate whose guide does
not name every public module fails. `docs/crate_guides_baseline.json` is empty;
keep it empty. `make package-map-baseline` is only a recovery tool after a
deliberate owner decision, not a way to accept new debt.

`docs/stale_paths_baseline.json` is empty: every tracked document must contain
only live repository paths. Run `make docs-paths` for the report and
`make docs-paths-check` in a gate. `make docs-paths-baseline` is only a recovery
tool after a deliberate owner decision; do not accept new stale paths.

When architecture ownership changes, run the owning crate's focused tests named
by its `AGENTS.md` and `make contracts-check` when a wire contract changed.
