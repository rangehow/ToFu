# tofu-front-push guidance

The `WS /api/push` library owns the protocol loop and the shared push hub.
`../host` authenticates standalone sockets and injects the owner and task
abort port. `docs/ARCHITECTURE.md` owns the server composition contract.

- Run this crate's socket and bridge tests and the front host's
  `standalone_push_authenticates_subscribes_and_delivers_native_events` test.
- Preserve the wire encoding in `python_json.rs`. Publishers supply encoded
  frames, and the hub forwards those bytes verbatim.
- Constants are named after their source (`socket.rs`); add no timers,
  retries or caps of our own. The crate spawns no runtime or pool.
- Standalone manifest and lock (own `[workspace]`). If a host adds an enclosing
  workspace, that workspace must `exclude = ["push"]`.

Rust build/check/test/clippy run locally in this crate, following
`docs/RUST_BUILDS.md` and the current task's authorization. For runtime
qualification, an integrating host needs an approved executable path, SHA-256,
exact source identity and applicable paired execution receipt. URL comparisons
alone do not establish binary provenance; the Python bridge fixture does not
qualify Rust.
