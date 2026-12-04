# Rust channel stdio binding

Phase 5 of `docs/RUST_REWRITE_EVIDENCE.md`: the channel protocol's stdio
binding in Rust, and the sole core-side stdio host (`tofu-channel-stdio-link`).
Method directions and error codes come from
`contracts/channel_protocol_v1.schema.json` (`x-methods`, `x-errors`),
embedded at build time. Rust integration tests exercise live child processes,
the two protocol directions, nested calls and errors. `tests/json_wire.rs`
pins the legacy JSON wire bytes with fixed inputs and expected results.

- `peer.rs` keeps Python's wire bytes (`pyjson.rs`: `json.dumps(ensure_ascii=False)`
  separators and `float.__repr__`) and its answers: a response with a
  non-integer `id` matches nothing, and a malformed error response fails only
  its own request (Python `_response_error`); the binding closes only at EOF.
- `link.rs` (core side) and `serve.rs` (adapter side) use std threads only:
  reader, dispatcher, stderr drain and exit waiter per child, never a pool.
- `src/bin/tofu-channel-stdio-link.rs` serves `lib/channels/protocol/rust_stdio.py`
  (`RustStdioLink`, binary discovered via `link_binary()`: `TOFU_CHANNEL_STDIO_LINK_BIN`
  (fail-closed if invalid) > `PATH` > `packages/tofu-channel-stdio/target/release/tofu-channel-stdio-link`).
  `lib/channels/protocol/stdio.py::stdio_link` and `AdapterHost.from_stdio`
  require `tofu-channel-stdio-link` and fail closed with `RuntimeError` naming
  `packages/tofu-channel-stdio` when no binary exists. Its `$/close`,
  `$/status` and `$/exit` controls are defined in `rust_stdio.py`'s header.
- Known differences from Python: `NaN`/`Infinity` tokens and nesting deeper
  than 128 are not JSON here; an error `code` beyond i64 fails its request
  as a malformed error response (Python keeps the big integer); `repr` escapes only
  controls and whitespace beyond Latin-1.
- Standalone manifest and lock; build with a `CARGO_TARGET_DIR` on local disk
  (`$TMPDIR`). Verify from this directory: `cargo test --locked --offline`,
  `cargo clippy --locked --offline --all-targets -- -D warnings`,
  `cargo fmt --check`.
