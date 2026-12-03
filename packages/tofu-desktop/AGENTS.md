# tofu-desktop

Pure-Rust desktop bridge state authority for the Tofu server side.

## Scope

`DesktopEngine` owns every mutable desktop-bridge record: agent registration
and liveness, the last poll timestamp, queued commands and claims, pending
batch ordering, result settlement, output streams and their replay TTLs, and
device-routing decisions. `lib/desktop/bridge.py` is a thin fail-closed
JSON-lines RPC facade over `tofu-desktop-cli`; it keeps only process-local wake
notifications and relay selection.

Pure admission/ordering plans are delegated to
`tofu-runtime-ops::desktop::bridge` (`desktop_bridge_*`); this crate applies
their plans to owned state. Contract values (protocol version, liveness window,
replay retention, batch ceiling) are embedded from
`contracts/desktop_bridge_v3.schema.json` and
`contracts/device_routing_v1.schema.json` at compile time.

## Entry points

- `src/state.rs`: `DesktopEngine` state machine.
- `src/rpc.rs`: `tofu-desktop-cli` operation names and dispatch.
- `src/bin/tofu_desktop_cli.rs`: single-shot operations and `jsonl` daemon.
- `src/tests.rs`: executable specs for liveness, queue/claims, streams, device
  routing, settlement and TTL expiry.

## Verification

```sh
cargo test --locked --offline
cargo clippy --locked --offline --all-targets
```

The owning Python boundary is verified by `tests/desktop/` (bridge addressing,
v3 negotiation, bounded streams, exec streaming, device routing/waits, node
registry/protocol/pairing, relay) and the task/browser/paper callers that use
`lib.desktop.bridge`.
