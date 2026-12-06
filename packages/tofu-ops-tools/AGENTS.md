# Ops tools

## Scope

`packages/tofu-ops-tools/` owns operator and build tooling: standalone
packaging, Android/desktop environments, Overleaf MCP packaging, TofuDB worker
helpers and pure-logic repository scripts (audit, metrics, golden documents,
i18n, migration, performance).

Entry points: the modules in `src/lib.rs`; `src/bin/tofu_ops_tools_cli.rs` is
the `tofu-ops-tools-cli` operation dispatcher.

## Boundaries

- Tooling only: no application runtime, route or durable user store.
- A packaging/release tool verifies the artifact it publishes; a source build
  alone is not a certified release.
- A migration/audit script is idempotent and reports refusal; it does not
  rewrite authority state outside its declared owner.
- Scripts that inspect Git read the repository; they do not mutate it unless the
  command explicitly says so.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-ops-tools/Cargo.toml
make test-ops-tools
```
