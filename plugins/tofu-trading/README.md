# tofu-trading

## Native scenario runner

`tofu-trading run STORAGE.json SCENARIO.json` attaches to the authenticated
owner in the manager's loopback connection file. A scenario supplies a UUID,
replay configuration, dated bars and optional scripted decisions keyed by
decision date. The runner writes one JSON line per newly settled day and a
terminal status line. Restarting with the same scenario resumes from the last
committed day. Changing the scenario for an existing UUID is refused.

`tofu-trading status STORAGE.json RUN_ID` reads the retained run state.
`tofu-trading day STORAGE.json RUN_ID YYYY-MM-DD` reads an accepted day receipt
without reopening the scenario. All operations are historical simulations.


> **Rust migration status.** Native historical replay, order admission, risk
> exits, fee and equity calculations live in `src/`. Run `make test-trading` for
> executable specifications. The deleted Python test corpus is mapped to these
> native suites in
> [`docs/evidence/rust-migration-status-20261204/retired-test-coverage.json`](../../docs/evidence/rust-migration-status-20261204/retired-test-coverage.json);
> connecting the retained browser UI and `trading-sim` task runtime remains a
> separate integration gap. The install/enable instructions below describe the
> retired Python plugin.

Trading subsystem for **Tofu (豆腐)** — extracted from the core repo into a
installable workspace plugin so trading keeps an explicit boundary from the
core agent backend while changing atomically with host contracts.

It provides portfolio tracking, market intel crawling, an autonomous decision
loop (autopilot), a backtest engine, and a strategy DSL/runner, plus the web
UI and REST surface under `/api/v1/trading/*`.

## How it plugs in

The plugin mounts into a Tofu host purely through **entry points** — core has
no compile-time knowledge of trading. The dependency direction is strictly
one-way: `tofu_trading` uses the host's public runtime/storage seams; core
never imports `tofu_trading`.

| Entry-point group | Registrar | What the host does with it |
|---|---|---|
| `tofu.blueprints` | `tofu_trading.web:register` | mounts the trading API/page Blueprints |
| `tofu.startup` | `tofu_trading.web:start_workers` | verifies storage migration, then starts lifecycle-owned background workers |
| `tofu.task_runtimes` | `tofu_trading.web:get_task_runtimes` | exposes the `trading-sim` task runtime |
| `tofu.storage` | `tofu_trading.storage_manifest:MANIFEST` | exposes a data-only `storage.v1` manifest; no callback or connection crosses the boundary |
| `tofu.flags` | `tofu_trading.flags:register` | declares the `trading_enabled` feature flag |

When the package is installed alongside a compatible `tofu-agent` host, the host's
registries discover these entry points automatically. Nothing else is wired by
hand.

## Install (development)

```bash
# From the Tofu monorepo root:
uv sync --all-packages

# Enable plugin discovery + trading, then (re)start the host:
TOFU_DISCOVER_PLUGINS=1 TRADING_ENABLED=1 uv run server.py
```

On startup the host logs:

```
[BlueprintRegistry] loaded 9 blueprint(s) from plugin 'trading'
[tofu-trading] legacy migration verified tables=36 rows=...
[tofu-trading] sidecar storage ready: migration=legacy-v1 manifest=1 tables=36 rows=...
[tofu-trading] background workers started
```

## Layout

```
tofu_trading/
  trading/                  market data, intel, screening, NAV, portfolio
  trading_autopilot/        autonomous decision loop
  trading_backtest_engine/  backtest simulator
  trading_strategy_engine/  strategy DSL + runner
  trading_signals.py
  trading_risk.py
  trading_tasks.py
  web/
    handlers/               route handler bodies (was routes/trading_*.py)
    v1/                      v1 Blueprint definitions (was routes/api_v1/trading/)
    __init__.py             tofu.blueprints registrar -> register()
  storage_manifest.py       declarative tofu.storage contract
  storage_schema.py         logical row schemas + owner boundaries
  storage.py                owner-bound repository / bounded SQL evaluator
  transactions.py           atomic sidecar transaction boundary
  flags.py                  tofu.flags registrar
  static/ templates/        trading.html, trading.css, static/js/trading/*
```

Historical simulation execution and accounting are documented in
[`docs/SIMULATION.md`](docs/SIMULATION.md).

## Compatibility

The compatible host version range is declared in `pyproject.toml`. Runtime code
does not import `lib.database`, open `data/tofu.db`, choose SQLite/PostgreSQL,
or send SQL over RPC. Existing DB-API-shaped business code runs only against a
private, bounded in-memory evaluator; durable reads and writes are versioned
documents sent through named manifest operations.

## Legacy migration

The Rust `storage::TradingRepository` registers the original `tofu.trading`
v1 manifest and opens existing versioned documents through the selected native
authority. It retains the 36 legacy scan definitions, ordered primary keys and
owner partitions. Its owner-bound operations can read, page and compare-and-set
rows, including committing a group of row mutations in one transaction. The
native repository tests reopen both SQLite and TofuDB after a legacy-format
read, successful writes and an intentionally rolled back batch.

The migration sequence below describes the retired importer.

The first startup after upgrading registers namespace `tofu.trading`, scans
the 36 exactly declared legacy tables inside the sidecar, and copies every row
into the plugin's `rows` collection. Each table is accepted only after its row
count and order-independent SHA-256 digest match. The completion marker is
written last, so a stopped/failed run retries safely.

- Legacy tables are never modified or deleted.
- Rows with an existing `user_id` retain it; older owner-scoped rows are
  assigned to the named default owner (`1`) during this one-time import.
- Runtime keys include logical table + owner + primary key, so one owner's
  repository scan cannot load another owner's rows.
- Migration pages are capped at 500 rows; copy batches are capped at 100 rows
  and 1 MiB. A runtime transaction is atomic across logical tables and capped
  at 1,000 rows / 8 MiB. A query projection is capped at 50,000 rows / 64 MiB.
- The migration is a one-way cutover: old tables remain as recovery evidence
  but are not dual-written after the marker. Back up before downgrading and
  reconcile post-cutover writes explicitly.


Read scheduling uses the shared demand worker kernel, generated into this
plugin's private package so installation has no sibling-checkout dependency.
Legacy worker numbers are idle reuse hints; eligible reads start independently.
Intel queries retain separate owner-bound repository handles, per-query errors
and joined cleanup. Completed receipts have no artificial sleep; actual source
rate rules stay with their clients. Deterministic trade permissions, risk,
limits, idempotency and settlement remain authoritative.
