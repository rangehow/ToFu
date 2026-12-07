# Rootless VM guidance

## Scope and first reads

`rootless_vm/` holds guest rootfs lock metadata (`alpine_3_24_x86_64.lock.json`)
for the bounded rootless QEMU sandbox. The Rust runtime implementation lives in
`packages/tofu-runtime-ops/` (under `src/rootless_vm/`) and the egress bridge
source lives in `scripts/rootless_egress_bridge.c`. Read
`docs/ROOTLESS_VM_SANDBOX.md` and `docs/modules/remote_execution.md`.

## Editing rules

- Preserve the rootless trust boundary. Guest commands, images, mounts,
  loopback services, network routes, and host paths are untrusted inputs.
- Egress is default-deny and policy-driven. Validate every destination after
  resolution and redirect; keep credentials out of guest-visible arguments,
  environment, trajectories, and logs.
- Verify image locks, checksums, formats, and cache lineage before use. Never
  silently substitute an unpinned image or widen a mount.
- CPU, memory, disk, process count, network, stdout/stderr, trajectory, and
  session lifetime are explicit budgets with deterministic teardown.
- Preserve cancellation, parent-death handling, orphan cleanup, integrity
  checks, and failure attribution across host/guest boundaries.
- Harness adapters translate protocols; they do not fork the task or tool
  execution state machines.

## Verification

Run `make test-runtime-ops` (`cargo test --locked --offline -p tofu-runtime-ops`).
Live QEMU smoke tests are opt-in and must use a disposable, bounded cache and
workspace.
