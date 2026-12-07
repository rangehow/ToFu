# tofu-front-push guidance

The `WS /api/push` library (`packages/tofu-front-rs/push`, unified root Cargo
workspace member) owns the WebSocket push protocol loop and shared `PushHub`.
`packages/tofu-front-rs/host/` authenticates sockets and injects the owner and
task abort port. `docs/ARCHITECTURE.md` owns server composition.

- Run `cargo test --locked --offline -p tofu-front-push` and the front host's
  `standalone_push_authenticates_subscribes_and_delivers_native_events` test
  (`make test-api-core`).
- Preserve canonical wire encoding in `src/python_json.rs`. Publishers supply
  encoded frames, and the hub forwards those bytes verbatim.
- Constants are named after their source (`src/socket.rs`); add no timers,
  retries, or caps of our own. The crate spawns no runtime or pool.
- Follow `docs/RUST_BUILDS.md` for local build/check/test/clippy rules.
