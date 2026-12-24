# TofuDB Online GC (`packages/tofu-db/src/authority_gc_online/`)

Parent guide: [`../../AGENTS.md`](../../AGENTS.md). Authority spec: [`docs/TOFUDB_ONLINE_GC.md`](../../../../docs/TOFUDB_ONLINE_GC.md).

## Scope

Non-blocking online garbage collection and block reclamation for `tofu-db`:
epoch tracking, reachable-set traversal across entity/payload/turn roots,
reclaim scheduling, and crash-safe epoch fences without stalling live writes.

## Invariants

- Never reclaim a block referenced by any live snapshot, pending overlay,
  active backup epoch, or open WAL barrier.
- Reclamation stays strictly evict-only with zero hardware-based concurrency caps
  (`docs/RESOURCE_CONTROL.md`).

## Verification

```sh
cargo test --locked --offline -p tofu-db --lib authority_gc_online::
make test-tofudb
```
