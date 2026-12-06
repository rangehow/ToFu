# Paper build

## Scope

`packages/tofu-paper-build/` is the shared hardened LaTeX paper compiler:
source snapshot, toolchain resolution, compiler invocation, SyncTeX, timeline
audit, bundle/artifact publication and process supervision.

Entry points: `src/compiler.rs`, `sources.rs`, `toolchain.rs`, `synctex.rs`,
`process.rs`, `bundle.rs`, `audit.rs`, `contract.rs`.

## Boundaries

- This crate owns the TeX process and its receipt; paper-domain policy lives in
  `packages/tofu-paper/`.
- A build names its exact source snapshot, engine/toolchain and artifact hash.
  A failed/missing build is typed; never claim an unbuilt PDF.
- The compiler runs with a bounded environment and no network by default.
- A bundle export is deterministic; do not include a private path or credential.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-paper-build/Cargo.toml
make test-contracts
```

Golden documents: `docs/GOLDEN_DOCUMENTS.md`.
