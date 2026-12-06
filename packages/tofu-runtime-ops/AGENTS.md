# Runtime operations

## Scope

`packages/tofu-runtime-ops/` owns runtime operations for rootless VMs, desktop
and remote execution, and runtime distribution: process launch/supervision,
desktop bridge helpers, packaging/platform adapters and the runtime-ops RPC.

Entry points: `src/rootless_vm/`, `src/desktop/`, `src/desktop_dist/`,
`src/serverctl/`, `src/rpc.rs`.

## Boundaries

- This crate owns host/runtime mechanics, not model policy or task state.
- A launched process is owned: exact identity, bounded output, cancellation
  and joined exit.
- A desktop distribution artifact is verified (hash/identity) before use.
- No hardware-derived admission cap; process count/parallelism is not sized
  from a probe.
- Do not write another owner's durable state.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-runtime-ops/Cargo.toml
make test-runtime-ops
```
