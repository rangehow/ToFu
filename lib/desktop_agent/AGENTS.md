# Desktop agent guidance

## Scope

The connected-device node runtime lives in `packages/tofu-node` (the compiled
Rust `tofu-node` binary). This Python package is the thin Tier C shim retained
for the desktop launcher (`desktop/launcher.py`, `desktop/role_window.py`,
`desktop/connect_ui.py`) and the `python -m lib.desktop_agent` CLI delegator:

- `__main__.py`: execs `tofu-node` and fails closed with `RustNodeBinaryError`
  when the Rust binary is absent.
- `links.py`: `RustNodeLinks` supervises one `tofu-node` child process.
- `config.py`, `host_identity.py`, `_permissions.py`, `attachments.py`:
  shared local `desktop_agent.json` persistence, host slot digests,
  deny-by-default permission policy, and pairing-link redemption (delegating
  SSO browser-relay pairing to `tofu-node --relay-pair`).

## Editing rules

- Do not reintroduce Python command handlers, poll loops, or execution/egress/
  GUI/paper/browser-relay implementations here; author all node runtime changes
  in `packages/tofu-node`.
- Keep `import lib.desktop_agent` inert and Windows-safe (no POSIX-only stdlib
  imports at module level, no GUI deps, no config writes at import time).

## Verification

Run `packages/tofu-node` Cargo checks (`cargo fmt --check`, `cargo clippy`,
`cargo test`) plus `tests/desktop/` and `tests/chaos/test_chaos_nodes.py`.
