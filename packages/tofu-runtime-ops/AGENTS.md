# Runtime operations

## Scope

`packages/tofu-runtime-ops/` owns runtime operations for rootless VMs and
the desktop bridge: rootless QEMU preflight/bootstrap, desktop
adapter/bridge/device-wait/pairing operations, and shared serverctl helpers.

Entry points: `src/rootless_vm/` (with the `tofu-runtime-ops-cli` binary in
`src/bin/tofu_runtime_ops_cli.rs`), `src/desktop/`
(`adapter`, `bridge`, `device_waits`, `node_registry`, `pairing`, `schemas`),
`src/serverctl/common.rs`, `src/error.rs`.

The shipped desktop payload is staged by `scripts/stage_native_bundle.sh`
and launched by `packages/tofu-cli/src/desktop_launcher.rs`; this crate
owns the bridge operations those payloads speak, not packaging.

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
cargo test --locked --offline -p tofu-runtime-ops
make test-runtime-ops
```
