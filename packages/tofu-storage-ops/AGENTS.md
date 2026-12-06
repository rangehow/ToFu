# Storage operations

## Scope

`packages/tofu-storage-ops/` owns storage codecs, offline migration
planner/transforms/verifiers, capability probes, boundary/manifest/connection
file/projection/fastpath helpers and the storage-ops RPC.

Entry points: `src/codecs.rs`, `src/migration/`, `src/storage/`, `src/rpc.rs`.
The live authorities are `tofu-db` and `tofu-sql-authority`; operations here
act on an offline snapshot or a declared operator boundary.

## Boundaries

- Offline tooling never opens the live authority for writes while it is serving.
- A migration verifies source coverage and target identity before publishing;
  an unmapped populated table refuses.
- A codec preserves exact bytes/version; a decode failure is typed.
- An operator report names the source snapshot and the result; it does not
  claim live cutover.
- No second storage authority.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-storage-ops/Cargo.toml
make test-storage
```
