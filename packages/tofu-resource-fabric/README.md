# tofu-resource-fabric

The Rust authority for cross-node resource inventory, `tofu://` workspace
resolution, placement, service topology, file-version checks and execution
receipts. Read [the domain map](../../docs/modules/resource_fabric.md) first;
the contracts are `contracts/resource_fabric_v1.schema.json`,
`contracts/distributed_workspace_v1.schema.json` and
`contracts/service_resource_v1.schema.json`.

## Boundaries

- Identity, pairing, model registration and task lifecycle keep their existing
  owners. `inventory::InventoryProjection` is built from their read models; the
  resulting `Inventory` is an ephemeral snapshot, never a second registry.
- The Agent keeps one project-tool vocabulary. `adapters` maps the same
  operation to Local, Native, SSH or Service.
- Placement is deterministic. Hard constraints precede scoring, and a write or
  environment-bound execution is never relocated to another node.
- A lost reply is `Unknown`; a write with an unknown result is reconciled, not
  replayed.

## CLI

```sh
cargo build --locked --offline -p tofu-resource-fabric
echo '{}' | ../../target/debug/tofu-fabric self-check
```

Every command reads one JSON object and writes one JSON object. A refusal is
`{"ok":false,"error":{"code","message","reasons"}}` with exit code 2. Run
`tofu-fabric --help` for the command list. The Home's Python boundary is
`packages/tofu-front-rs/host/src/desktop_domain`; it is a transport, not a second implementation.

## Verification

```sh
cargo test --locked --offline
cargo clippy --locked --offline --all-targets -- -D warnings
cargo fmt --check
```

`tests/contract.rs` validates every emitted fixture/decision/receipt shape
against the three JSON schemas with a small purpose-built validator; adding a
schema keyword without extending the guard fails the build rather than
silently weakening the check. `tests/acceptance.rs` maps the design checklist
to executable evidence. The SSH adapter's command construction, operand
escaping, path containment and exit-code mapping are tested; a live SSH host
and a real multi-host soak are not part of this suite.
