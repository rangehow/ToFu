# Model routing

## Scope

`packages/tofu-model-routing/` owns the model-routing v2 domain: creators,
models, providers, access, connections, credentials metadata, offerings,
deployments, candidate compilation, selection, authorization, catalog
reconciliation, template supply, display names, health and migration.

Entry points: `src/registration.rs`, `candidate.rs`, `selection.rs`,
`snapshot.rs`, `authorization.rs`, `catalog.rs`, `template_supply.rs`,
`creator_identity.rs`, `inference.rs`, `health.rs`, `world_catalog.rs`,
`codex_grants.rs`, `revocation.rs`, `metadata_migration.rs` and `rpc.rs`.

## Boundaries

- The machine authority is `contracts/model_routing_v2.schema.json`. Validate
  the document before persisting; never write runtime storage directly.
- Official `Model` facts and actual `Offering` facts are separate. An Offering
  capability/context is a subset of the confirmed Model.
- Never invent a price, context, capability, release date or reasoning effort.
  An incomplete fact set stays a non-callable draft.
- Credential plaintext belongs to the encrypted secret operation; this crate
  sees redacted metadata only.
- Discovery/subscription catalog is supply evidence, not consent. A grant or
  revocation has its own durable history.
- No second route table: browser and request builder consume the same
  projection.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-model-routing/Cargo.toml
make test-contracts
make test-frontend
```

The authority and intake workflow are in `docs/MODEL_REGISTRATION.md`.
