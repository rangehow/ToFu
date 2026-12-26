# `tofu-node` — Cross-Platform Paired Node Program

## Scope & boundaries

Pure-Rust desktop/edge node binary and library (`packages/tofu-node/`, binary
`tofu-node`, launched via `tofu node`) implementing the `desktop_node_v1`,
`desktop_bridge_v3`, and `device_routing_v1` contracts so any machine joins a
Tofu Home as an equal paired node (`docs/modules/remote_execution.md`).

- **Owns**: pairing & multi-Home link config, long-poll bridge transport,
  permission-tier enforcement, command dispatch & process-tree supervision,
  hardware/network/runtime resource manifests, TCP/public-page relays, and
  native system tray / autostart integration.
- **Does not own**: Home-side HTTP routes (`packages/tofu-front-rs/host/src/routes/devices/`),
  placement planning (`packages/tofu-resource-fabric/`), or model execution loops.

## Key entry points (1-hop map)

- `src/bin/tofu_node.rs` & `src/cli.rs` — CLI entry (`tofu node [--join|--tray|--local-server]`,
  internal `__supervise` child subreaper mode).
- `src/lib.rs`, `src/runtime.rs`, `src/links.rs`, `src/config.rs`, `src/pairing.rs` —
  multi-Home link lifecycle, pairing URL/code redemption, and persisted config.
- `src/contract.rs` — build-time embedded JSON contracts from `contracts/`.
- `src/poll.rs`, `src/http.rs`, `src/permissions.rs`, `src/journal.rs` —
  long-poll bridge loop, fail-closed permission-tier & Home-ceiling checks, and
  replay-safe command call journal.
- `src/commands/` (`src/commands/AGENTS.md`) — single command dispatch table
  covering desktop files/GUI/exec, decomposed `src/commands/project/` (9 modules),
  egress, adapter sidecar, Codex login snapshot, device paper builds, and
  verified workspace transfers.
- `src/inventory/` (`mod.rs`, `hardware.rs`, `network.rs`, `resources.rs`,
  `runtime.rs`) — `contracts/node_manifest_v1.schema.json` snapshot/delta
  assembly and negotiated `protocol_features`.
- `src/relay.rs`, `src/peer_page.rs`, `src/tcp_forward.rs` (+ `src/tcp_forward/{command,web}.rs`,
  `src/tcp_forward_tests.rs`) — Unix TCP service forwarding and paired public-page serving.
- `src/tray/` (`mod.rs`, `i18n.rs`, `menu.rs`, `permissions.rs`, `dialogs.rs`,
  `dialogs_windows.rs`, `dialogs_unix.rs`, `runtime.rs`, `native.rs`, `sni.rs`, `icon.rs`),
  `src/autostart/` (`mod.rs`, `unix.rs`, `windows.rs`),
  `src/post_install.rs`, `src/host_identity.rs` — OS integration (Linux D-Bus
  SNI/X11, macOS AppKit/CoreGraphics, Windows Win32; Chromium/DWM desktop
  surfaces delegated to `tofu-desktop-shell`).

## Core data flow

1. `runtime.rs` loads joined Home links (`links.rs`) and spawns a `poll.rs` loop
   per Home, publishing negotiated `inventory::protocol_features()` and manifest deltas.
2. Incoming poll commands pass `permissions.rs` (local node switch + Home ceiling)
   and `journal.rs` deduplication BEFORE entering `commands::dispatch` (sync),
   `commands::start_run` (streamed), or link-owned workspace/paper/cancel handlers.
3. Streamed processes run under `tofu node __supervise` so node exit or cancel
   kills the entire process tree cleanly.

## Invariants & forbidden zones

- **Untrusted server parameters**: every command validates paths, roots, and
  allowlists locally on the node — server payloads can never widen local permissions.
- **Exact contract coverage**: `commands::tests::every_contract_command_is_implemented`
  pins every command in `x-command-tiers` 1:1 with `commands/mod.rs`.
- **Cross-platform unsafe isolation**: OS bindings (`x11rb`, `objc2`, `windows-sys`,
  `libc`) justify crate-local `unsafe`; keep all non-OS domain logic safe.
- **No hardware-derived concurrency caps**: obey root Design Principle 3.

## Verification

```sh
cargo test --locked --offline -p tofu-node
cargo clippy --locked --offline -p tofu-node --all-targets -- -D warnings
cargo fmt -p tofu-node -- --check
```
