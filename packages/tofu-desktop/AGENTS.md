# `tofu-desktop` — Native Desktop Launcher, Splash/Recovery UI & Join Flow

## Scope & boundaries

First-party desktop orchestration crate (`packages/tofu-desktop/`), invoked as a
thin dispatch target by `tofu-cli` when `argv[0]` is `Tofu` / `Tofu.exe` /
`tofu-desktop` or on `tofu desktop ...`.

- **Owns**:
  - `src/lib.rs` — `DesktopHost` host-port trait isolating launcher startup from `tofu-cli`'s heavy CLI/engine dependency tree.
  - `src/loopback_http.rs` — bounded proxy-free loopback HTTP/1.1 JSON client (`get_json`, `post_json`, `percent_encode`) built on `tofu-bytes-util::http1`.
  - `src/launcher/` — `mod.rs` (arg parsing, startup state machine, supervision loop), `instance.rs` (single-instance lock, bundle `bin/hardlinks.tsv` materialization, `--stop` drain, desktop entry discovery), `port_probe.rs` (IPv4/IPv6 port availability & auto-switch), `manager_rpc.rs` (`tofu-manager` & `tofu-node --tray` spawning/RPC), `log.rs` (`desktop.log` sink & diagnostic formatting), `tests.rs`.
  - `src/shell/` — `mod.rs` (re-exports `tofu-desktop-shell`), `diagnose.rs` (bilingual startup error diagnosis), `splash_server.rs` (loopback CSRF-protected splash/recovery HTTP server), `splash_html.rs`, `tests.rs`.
  - `src/join/` — `mod.rs` (`tofu://pair` URI validation & `tofu-node` join execution), `server.rs` (loopback join consent HTTP server & cancellable child management), `html.rs`, `tests.rs`.
- **Does not own**:
  - Low-level windowing / Chromium `--app=` / Win32 DWM / native dialogs (`packages/tofu-desktop-shell/`).
  - Server lifecycle supervision or Win32 kernel primitives (`packages/tofu-manager/`).
  - System tray or paired node commands (`packages/tofu-node/`).
  - CLI subcommands (`packages/tofu-cli/`).

## Invariants

- Depends only on `tofu-desktop-shell`, `tofu-manager`, and `tofu-bytes-util` — never pulls `tofu-core-rs`, `tofu-browser`, `tofu-server`, or `tokio`, keeping Windows iteration fast and merge-conflict-free from CLI/server work.
- Zero production `.unwrap()`, `.expect()`, or `panic!()` macros.

## Verification

```sh
cargo test --locked --offline -p tofu-desktop
cargo clippy --locked --offline -p tofu-desktop --all-targets -- -D warnings
```
