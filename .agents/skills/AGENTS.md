# Project skill sources

These instruction-only packages support development of this repository.
Runtime discovery and skill execution belong to `packages/tofu-knowledge-studio/`
and `packages/tofu-front-rs/host/src/routes/skills.rs`; selection, bounded reads,
and ownership are specified in `docs/modules/skills.md`.

Keep each description scoped to a real task and its instructions compatible
with Tofu's available tools. Link to current domain docs instead of duplicating
their contracts. Do not assume a host-home skill directory or add install scripts
to these guides. Validate changes with `cargo test --locked --offline -p tofu-knowledge-studio`
and `make test-skill-runtime`.
