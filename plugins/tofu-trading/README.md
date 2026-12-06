# tofu-trading

The native plugin owns historical replay, order admission, risk exits, fees,
equity and durable daily settlement. Its production inputs are historical bars
and scenario decisions. The host reads published receipts through the shared
storage contract, without a compile-time dependency on the trading engine.

## Run and view a replay

Build the local executable from the plugin directory.

```sh
cargo build --locked --offline --bin tofu-trading
```

Run from a manager-issued storage connection file for the replay owner. Pass a
JSON scenario with a UUID `run_id`, replay `config`, dated `bars`, and optional
`decisions` keyed by decision date and a fee policy. The runner emits one JSON
line per newly settled day after the checkpoint and receipt commit together,
followed by one terminal run status for an opened run, including cancellation.
The status and day commands read the accepted
records without reopening the scenario. Pass `-` in place of `SCENARIO.json` to
read the same scenario document from standard input. Both entry points use
the shared scenario runner and receipt publisher.

A scenario can select retained prices with `"archive_symbols": ["600519"]`.
Provide exactly one market source, `bars` or `archive_symbols`. The archive
reader requires bars for each symbol within the configured dates. It uses the
retained NAV for the close and preserves unavailable opens. Archived inputs
come from the same configured storage authority and enter the run fingerprint.

To fill the code and name of a new holding, open **搜索标的** inside the
holding editor. Public catalogue results distinguish Shanghai, Shenzhen,
and open-end funds. Selecting a result fills the holding draft. The usual
holding form confirms and saves it.

Open **历史行情** and select a source. The local archive reads the same
observations used by the replay runner. Selecting Shanghai, Shenzhen or an
open-end fund reads historical observations from Eastmoney for the supplied
dates. The page identifies unadjusted exchange prices and published fund NAV.
The provider view reads directly and does not write to the simulation archive.

`GET /api/v4/trading/nav_history` takes a symbol and
a pair of inclusive dates, or the legacy `days` range ending on the server’s
local calendar date. It returns the observed close or NAV in date order.
An unavailable opening price appears as an empty cell.
The archive reader accepts the retired import’s signed integer primary keys
and symbol/date keys. When a date has both, the symbol/date record wins.
Repeated integer-key dates use the greatest original ID. Multi-symbol replay
shares the legacy key scan and uses the same date selection as the page.

Open **归档数据覆盖** to check a set of symbols and an inclusive interval
before running a replay. The report uses the retained archive to count
prices, indices, macro observations and dated intelligence.

```sh
tofu-trading run STORAGE.json SCENARIO.json
tofu-trading status STORAGE.json RUN_ID
tofu-trading day STORAGE.json RUN_ID YYYY-MM-DD
tofu-trading cancel STORAGE.json RUN_ID
```

Open **正在处理的回放** to find queued and running scripted jobs after navigation
or a restart. GET `/api/v4/trading/replay-jobs` reads the owner’s active jobs.
Each link opens the durable status and cancellation controls for that run.

Use **交易** in the application header or open `/trading.html` to view a run.
Enter its ID and optionally a trading date. The page reads the owner-scoped
status and daily receipt via `GET /api/v4/trading/replays/{run_id}` and
`GET /api/v4/trading/replays/{run_id}/days/{date}`. The account needs the `tasks`
API scope and the `agents:trading` capability. The page accepts `run` and `date`
query parameters for returning to an existing receipt.
The status endpoint requests a thin projection from the selected authority.
It reads the retained run’s status without transmitting the replay checkpoint
over storage.v2. Older authorities can still return their existing run row.

Open **回放表现** after a run completes or is cancelled to view the accepted
equity and cash curve and cumulative fees. The report API uses first observed
equity for return and the shared observed-equity drawdown calculation.
Lost or inconsistent accepted receipts cause an integrity error.


Install the compiled `tofu-trading` executable next to the resident executable
or on its startup PATH to enable **运行历史回放**. Upload the same scenario JSON
used by the command line. The server admits an owner-bound job through
`POST /api/v4/trading/replays` once per run UUID and immutable scenario.
Use **刷新状态** to read the job or **取消** to request cancellation. The
job receipt is accessible at `GET /api/v4/trading/replay-jobs/{run_id}`.
Each accepted job retains the scenario once in the shared worker queue.
The payload follows the storage worker protocol’s size limit. Accepted days
are published through the replay receipt endpoints and remain available
when the job is cancelled.

Open **持仓** on the same page to read saved positions and available cash.
`GET /api/v4/trading/holdings` projects the owner’s book records in purchase
date order. The row IDs are decimal strings, and purchase prices are the
recorded book amounts. The page loads the portfolio on demand.

Use **新增持仓** to record a position and its purchase journal entry.
`POST /api/v4/trading/holdings` commits both rows with a durable receipt and
returns the holding ID as a decimal string. Reuse the same `Idempotency-Key`
to recover that ID. Reusing the key with different inputs returns a conflict.
Each accepted addition retains one receipt for the life of the book so a later
retry can recover the original command. Its compact JSON payload is at most
203 bytes, excluding the storage key and document envelope.

Open **编辑** beside a position to replace shares, purchase price, date and
note. `PUT /api/v4/trading/holdings/{holding_id}` takes the version from the
list result and rejects a stale version. An accepted edit keeps the original
asset and purchase transaction. Its receipt has the same 203-byte payload
bound and lets a retry recover the original result after a newer edit.

Use **移除** to close a position in the book. The
`DELETE /api/v4/trading/holdings/{holding_id}` command compares its version and
commits the removal with a sell entry at the retained purchase price and an
immutable acceptance receipt. Available cash has its own update command. The
journal uses the application server’s local calendar date.

Use **清空当前持仓** to review and remove the displayed holding versions.
The server saves the exact selection before processing it. Each accepted
removal records its sale at book price and preserves an independent retry
receipt. A newer version or missing holding is returned for review.
The complete result stays available under the same `Idempotency-Key`.
An interrupted browser can resume the saved selection without sending a
new snapshot. The book remains scoped to the authenticated owner.
A clear retains one plan for its exact selection and final result. The
three-selection fixture retains 285 JSON payload bytes after settlement,
excluding the storage key, envelope and each sale’s existing receipt.

Use **保存** beside available cash to update its retained book amount.
`GET /api/v4/trading/cash` returns the current amount and row version.
`POST /api/v4/trading/cash` accepts `amount` and the previously read
`expected_version`. The browser always sends that version. Repeating the exact
accepted update returns its receipt while the current balance stays at the
latest committed version.

Open **交易记录** to view recent book transactions. The
`GET /api/v4/trading/transactions` route reads verified rows in the current
owner’s partition and preserves the retained journal’s 200-entry window.

Open **归档模拟** to read an imported simulator session, its report and its
decision journal. The page lists recent session IDs and accepts a bookmarked
`sim` query parameter or a manually entered ID. Both native storage authorities
scan compact indexes over the existing migrated rows and preserve their
original identifiers and order. The journal query parameter `type` selects
entries such as `step_summary` in ascending date order.

Open **归档策略** to read saved strategy definitions and their historical
win rate, average return and observation count. Analytics join observations
to an existing owned strategy before computing its results.

Running the same scenario again resumes accepted work. The cancel command acts
on the current owner and run ID. Accepted days stay readable. Any unsettled day
must still pass the checkpoint version fence before publication. A completed
run keeps its terminal result.

The stored run identity binds the configuration, market bars, fees and decisions, so changed inputs
require a new run ID. See [simulation](docs/SIMULATION.md) and
[performance metrics](docs/METRICS.md) for the accounting rules.

## Storage and verification

`storage::TradingRepository` registers the original `tofu.trading` v1 manifest
and opens versioned documents through the configured native authority. It
retains the 36 legacy scan declarations, ordered primary keys and owner
partitions. Trading writes use owner-scoped compare-and-set and atomic batches.
The replay API projects only published status and day receipts. The repository
tests reopen real SQLite and TofuDB stores after reading a legacy-format row,
settling a replay and rolling back a conflicting batch.

The retired importer copied legacy tables without modifying them and wrote a
completion marker after checking each copy. An existing `user_id` was preserved.
For owner-scoped rows without an ID, the importer used owner `1`. The native
repository consumes the resulting versioned documents.

Run `make test-trading` from the repository root. The
[retired test inventory](../../docs/evidence/rust-migration-status-20261204/retired-test-coverage.json)
records parity evidence and the remaining `trading-sim` task, live market acquisition,
model-driven simulation, and full portfolio and backtest workflows.
