# tofu-desktop

Pure-Rust desktop bridge state authority library (`packages/tofu-desktop`,
member of the unified root Cargo workspace).

## Scope

`DesktopEngine` owns every mutable desktop-bridge record: agent registration
and liveness, the last poll timestamp, queued commands and claims, pending
batch ordering, result settlement, output streams and their replay TTLs, and
device-routing decisions. Pure admission/ordering plans are delegated to
`tofu-runtime-ops::desktop::bridge` (`desktop_bridge_*`); this crate applies
those plans to owned state. Contract values (protocol version, liveness window,
replay retention, batch ceiling) are embedded from
`contracts/desktop_bridge_v3.schema.json` and
`contracts/device_routing_v1.schema.json` at compile time.

## Entry points

- `src/state.rs`: `DesktopEngine` state machine.
- `src/rpc.rs`: RPC operation names and dispatch (embedded by `tofu-front-host`
  and `tofu-runtime-ops`).
- `src/config.rs`, `src/error.rs`: configuration bounds and typed errors.
- `src/tests.rs`: executable specs for liveness, queue/claims, streams, device
  routing, settlement, and TTL expiry.

## Verification

```sh
cargo test --locked --offline -p tofu-desktop
cargo clippy --locked --offline -p tofu-desktop --all-targets
```

HTTP/front-host device integration is covered by
`cargo test --locked --offline -p tofu-front-host --test native_routes_wave7`.
