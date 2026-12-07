# Rust SQL authority guidance

## Scope

This crate is the Rust port of `lib/storage_authority_sql` (Rust rewrite P3b,
`docs/RUST_REWRITE_EVIDENCE.md`): the same `storage.v1` wire contract, the
same SQLite schema (`contracts/sql_authority_schema_v1.json`, generated from
`schema.py` by `scripts/gen_sql_authority_schema.py`) and the same semantics
per catalog operation (`contracts/storage_operations_v1.json`). When the
release binary (`packages/tofu-sql-authority/target/release/tofu-sql-authority`
or `tofu-sql-authority` on `PATH`) is present, `StorageSupervisor` selects it
by default for all SQLite launches (including configured
`TOFU_STORAGE_NATIVE_CHECKPOINT`, when `sql_authority_command` is not
explicitly overridden), `scripts/storagectl.py` delegates SQLite maintenance
subcommands (`status`, `preflight`, `backup`, `baseline`, `integrity-check`,
`restore`, `retire-fastpath`) to it, and `lib/project_mod/offline_integration.py`
delegates read-only integration queries (`integration-status`) to it, falling
back to `python -m lib.storage_authority_sql` / `lib.storage_authority_sql.cli`
when absent or for PostgreSQL / external connection-file mode. Explicit `StorageSupervisor(...,
sql_authority_command=...)` always wins (preserving Python-vs-Rust isolation
in differential tests). Only test fixtures read `TOFU_TEST_SQL_AUTHORITY_BIN`;
product and maintenance launchers ignore it.

## Porting rules

- One `src/ops/<domain>.rs` per `operation_domains/<domain>.py`; submodules
  under `src/ops/<domain>/`. Register every operation with exactly the
  catalog's kind, receipt and timeout (`catalog_tests` enforces it).
- Operations owned end-to-end by the native TofuDB authority are declared in
  `ops::NATIVE_ONLY_OPERATIONS` with the owning document, and `catalog_tests`
  holds both sides exact: adding an unported catalog operation still fails, and
  implementing a declared operation on SQL forces deleting its declaration. The
  unified context ledger (`turn.ledger.*`, `turn.compaction.*`, `turn.frame.fold`,
  `turn.rule_board.mutate`) is the current native-only set
  (`docs/CONTEXT_COMPACTION.md`). Never use the declaration to hide an
  unimplemented SQL operation that the sidecar is expected to own.
- Keep each Python SQL statement verbatim, including whitespace that SQLite
  persists (DDL), parameter order and `ORDER BY`/`LIMIT` placement. Port
  control flow line by line: the same validation order, the same error code
  AND message, the same result keys, the same int-vs-float JSON types.
- Python semantics live in shared helpers: `payload::{required_text, integer,
  number, expected_version}`, `json::{truthy, python_str, python_repr,
  python_float_repr, dumps_sorted}`, `codec::{dump, load, py_eq}`,
  `session::Row` (`dict(sqlite3.Row)`), `params![]`. Stored JSON is orjson
  bytes bound as BLOB (`codec::dump_param`).
- Clocks: `int(time.time() * 1000)` is wall ms; worker leases use
  `session.worker_lease_authority()`. Keep `faults::inject_once` points.
- Never weaken durability: commands run in `BEGIN IMMEDIATE`; a failure rolls
  back before classification; receipts are written in the same transaction.

## Verification

Run build/test/check/clippy and `cargo fmt --check` locally in this crate.
The former source-bound Python oracle entry is temporarily unavailable. Its
original command was:

```sh
python3 scripts/remote_cargo.py -C packages/tofu-sql-authority \
  --after-build release/tofu-sql-authority \
  tests/storage_authority_sql/run_rust_sql_parity.sh --clean-source \
  build --release --bin tofu-sql-authority --locked --offline
```

Do not treat a local build plus manually launched runner as equivalent: the
source archive and binary identity evidence must still be established. A local
build and an explicitly injected binary can debug tests, but cannot certify that
provenance. For example, from the repository root with the default target path:

```sh
(cd packages/tofu-sql-authority && cargo build --release --bin tofu-sql-authority --locked --offline)
TOFU_TEST_SQL_AUTHORITY_BIN="$PWD/packages/tofu-sql-authority/target/release/tofu-sql-authority" \
  PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q -p no:cacheprovider \
  'tests/storage_authority_sql/test_rust_sql_authority_differential.py::test_script_matches_python_authority[record put version CAS conflict then success]'
```

A missing offline dependency remains a failure, not permission to download;
adjust the binary path if Cargo's target is configured elsewhere. This debug
command does not restore the source-bound gate. A future reviewed local runner
must restore these gates. `run_rust_sql_changed.sh` names the bounded identity/wire/replay/launch
witnesses. Both runners require a clean commit/tree and verified source archive,
and the paired fixtures check the
live candidate SHA-256 against the post-build SHA-256. Ordinary work keeps
both `(PID, start ticks)` generations; a SIGKILL replaces only the named role,
with no executable/command drift, and both identities hold through replay.

`run_rust_sql_domain.sh` runs the wider authority-boundary lane;
`run_rust_sql_release_load.sh` reproduces large-turn reads at eight-worker
concurrency with independent directories. For source-bound qualification the
binary must come from the exact verified snapshot, not the live install. Tests require an explicit
`TOFU_TEST_SQL_AUTHORITY_BIN`; they never implicitly compile locally.
The differential requires equal values or equal error codes/messages and
equal durable tables. The outbox replay test uses the Python shadow reader,
decryptor and passive replay target on Rust-produced records.
