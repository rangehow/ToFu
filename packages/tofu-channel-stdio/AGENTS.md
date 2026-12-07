# Rust channel stdio binding (`tofu-channel-stdio`)

## Scope

`packages/tofu-channel-stdio/` (binary `tofu-channel-stdio-link`) owns the
native stdio binding for Tofu's channel protocol. Method directions and error
codes come from `contracts/channel_protocol_v1.schema.json` (`x-methods`,
`x-errors`), embedded at build time.

## Modules & invariants

- `src/peer.rs` & `src/pyjson.rs`: preserve canonical wire JSON formatting
  (`ensure_ascii=False` separators and float formatting): a response with a
  non-integer `id` matches nothing, a malformed error response fails only its
  own request, and the binding closes only at EOF. `NaN`/`Infinity` tokens and
  nesting deeper than 128 are rejected; error `code` outside `i64` fails its
  request as malformed.
- `src/link.rs` (core side) and `src/serve.rs` (adapter side) use dedicated
  `std::thread` workers (reader, dispatcher, stderr drain, exit waiter per
  child) rather than a bounded pool.
- `src/bin/tofu-channel-stdio-link.rs` serves `$/close`, `$/status`, and
  `$/exit` controls; `tofu` (`packages/tofu-cli`) dispatches it via
  `tofu channel-stdio-link` (`TOFU_CHANNEL_STDIO_LINK_BIN` overrides discovery
  and fails closed if invalid).

## Verification

```sh
cargo test --locked --offline -p tofu-channel-stdio
make test-channel-stdio
cargo clippy --locked --offline -p tofu-channel-stdio --all-targets -- -D warnings
cargo fmt -p tofu-channel-stdio -- --check
```

Rust integration tests in `tests/` exercise live child processes, both protocol
directions, nested calls, errors, and golden wire bytes (`tests/json_wire.rs`).
