# Resident Engine Cross-Stack E2E Suite (`tofu-engine-e2e`)

`packages/tofu-engine-e2e/` (unified root Cargo workspace member) owns the
cross-stack resident `tofu-engine serve` integration test suite
(`tests/engine_resident_serve.rs` and its `tests/support/*.rs` modules) that
composes `tofu-core-rs`, `tofu-server`, `tofu-front-host`, `tofu-db`, and
`tofu-sql-authority`.

The independent `tests/embedded_kv.rs` comparison uses TofuDB and bundled
SQLite in one process. Keep both clients in test dependencies here. Check
the short parity fixture with `cargo test --locked --offline -p tofu-engine-e2e
--test embedded_kv`. The longer measurement and its scope are documented in
`docs/STORAGE_PERFORMANCE_CHARTER.md`.

## Why this crate exists

Keeping `tofu-server` and `tofu-front-host` in `packages/tofu-core-rs/Cargo.toml`
`[dev-dependencies]` created a circular dev-dependency graph
(`tofu-core-rs -> tofu-server -> tofu-core-rs`), forcing every
`cargo test -p tofu-core-rs` invocation to compile `tofu-core-rs` twice plus the
entire HTTP/API/SQL server stack (~1.06M LOC). Moving `engine_resident_serve`
into this top-level test crate breaks the cycle completely while preserving
100% of cross-stack resident engine tests.

## Rules

- Keep `tofu-db` strictly in `[dev-dependencies]` (never `[dependencies]`) to
  honor the storage-engine boundary enforced by `make architecture-check`.
- Put pure engine unit and single-crate integration tests in
  `packages/tofu-core-rs/`; put tests that compose `tofu-server`,
  `tofu-front-host`, or `tofu-sql-authority` here.

## Verification

```sh
cargo test --locked --offline -p tofu-engine-e2e --test engine_resident_serve
cargo clippy --locked --offline -p tofu-engine-e2e --all-targets -- -D warnings
cargo fmt -p tofu-engine-e2e -- --check
```
