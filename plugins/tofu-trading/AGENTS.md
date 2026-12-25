# Trading plugin guidance

## Scope

`plugins/tofu-trading/` owns the optional Rust `tofu-trading` plugin crate
(member of the unified root Cargo workspace): historical replay, fee/fill/risk
modeling, equity metrics, and owner-scoped storage
(`contracts/trading_storage_v1.json`). The live `/trading.html` browser UI is
built by Vite from `frontend/src/application-shell/trading-replays.html`
(`trading-replays.js`, declared in `tofu-plugin.toml`); HTTP route integration
lives in `packages/tofu-front-rs/host/src/routes/trading*.rs`.

## Module map

- `src/lib.rs`, `src/bin/tofu-trading.rs` — public crate API and CLI entrypoint.
- `src/replay.rs`, `src/replay/checkpoint.rs`, `src/session.rs`, `src/scenario.rs` — historical replay and simulation orchestration (`docs/SIMULATION.md`).
- `src/ledger.rs`, `src/fees.rs`, `src/risk.rs`, `src/market.rs` — fills, fees, deterministic risk checks, and market data.
- `src/metrics.rs` — shared equity and performance arithmetic (`docs/METRICS.md`).
- `src/storage.rs`, `src/storage/market_archive.rs` — owner-scoped storage contract (`tofu.trading`).
- `tofu_trading/static/{theme-bridge.css,trading.css,reconcile.css,js/trading/reconcile.js}` — retained theme-token & reconcile UI assets tested by `frontend/src/trading-reconcile.test.ts`.

## Editing rules

- Dependency direction is one-way: core crates never import `tofu-trading`
  directly. Do not add a second registration path.
- Durable access uses the declared storage contract (`contracts/trading_storage_v1.json`)
  and explicit owner identity. Never open a host database directly.
- Outbound HTTP follows the shared network authority (`docs/NETWORK.md`).
- Models propose intent; deterministic risk, permission, idempotency, limit,
  and settlement boundaries authorize execution. Failure defaults to no trade.
- Required simulation records commit together before trade or completion
  publication.

## Verification

```sh
# Focused Rust plugin suite (unified root workspace)
make test-trading
cargo test --locked --offline -p tofu-trading

# HTTP route integration tests
cargo test --locked --offline -p tofu-front-host --test trading_replay_routes --test trading_replay_jobs --test trading_asset_search --test trading_market_history
```
