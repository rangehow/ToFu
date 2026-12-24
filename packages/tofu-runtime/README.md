# `tofu-runtime`

Lean Rust library crate providing checkpoint-journal ownership, bounded
checkpoint control, Goal actor claim/handoff validation, writer-process death
proof adaptation, session/task terminal fences, and the feature-gated
`checkpoint-storage-abi` C-ABI (`cdylib`) consumed by `tofu-db` and
`tofu-sql-authority`.

See `AGENTS.md` in this directory for the module map, invariants, and test
commands.
