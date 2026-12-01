# Desktop agent guidance

## Scope

The connected-device node runtime lives in `packages/tofu-node` (the compiled
Rust `tofu-node` binary). This Python package is the thin Tier C shim retained
for the desktop launcher (`desktop/launcher.py`, `desktop/role_window.py`,
`desktop/connect_ui.py`) and the `python -m lib.desktop_agent` CLI delegator:

- `__main__.py`: execs `tofu-node` and fails closed with `RustNodeBinaryError`
  when the Rust binary is absent.
- `links.py`: `RustNodeLinks` supervises one `tofu-node` child process.
- `host_identity.py`: thin wrapper delegating to `tofu-node host-identity --json`.
- `attachments.py`: thin wrapper delegating pairing/redeem/relay to
  `tofu-node attach --stdin --json`.
- `_permissions.py`: reads canonical permission keys and deny-by-default
  baseline directly from `contracts/desktop_node_v1.schema.json`.
- `config.py`: shared local `desktop_agent.json` store compatible with
  `tofu-node config` (`show`, `set-permissions`, `list-services`, `remove-service`).

## Editing rules

- Do not reintroduce Python command handlers, poll loops, or execution/egress/
  GUI/paper/browser-relay implementations here; author all node runtime changes
  in `packages/tofu-node`.
- Keep `import lib.desktop_agent` inert and Windows-safe (no POSIX-only stdlib
  imports at module level, no GUI deps, no config writes at import time).

## Verification

Run `packages/tofu-node` Cargo checks (`cargo fmt --check`, `cargo clippy`,
`cargo test`) plus `tests/desktop/` and `tests/chaos/test_chaos_nodes.py`.
