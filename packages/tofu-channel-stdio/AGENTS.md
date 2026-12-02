# Rust channel stdio binding

Phase 5 of `docs/RUST_REWRITE_EVIDENCE.md`: the channel protocol's stdio
binding in Rust, and the sole core-side stdio host (`tofu-channel-stdio-link`).
Method directions and error codes come from
`contracts/channel_protocol_v1.schema.json` (`x-methods`, `x-errors`),
embedded at build time. The retired production Python `StdioLink` class has
been deleted from `lib/channels/protocol/stdio.py` (which keeps `_Peer` for
`RustStdioLink` and `serve` for out-of-process Python adapters); a test-only
`_OracleStdioLink` remains in `tests/differential/oracle.py` for the 26-step
differential suite.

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
  `cargo fmt --check`; then
  `PYTHONPATH=<repo> <repo>/.venv/bin/python3 -m pytest -q tests/channels/conformance`
  (builds the binary with Cargo into pytest's temporary root when
  `TOFU_CHANNEL_STDIO_LINK_BIN` is unset and no release/PATH binary exists).
