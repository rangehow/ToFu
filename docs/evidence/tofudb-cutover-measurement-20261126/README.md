# TofuDB cutover: empty-authority guard and live-shape import measurement

Status: measurement complete (2026-11-26); the sync-event batch follow-up was
measured 2026-11-27 and is recorded in
`docs/evidence/tofudb-sync-batch-20261127/README.md`. This record covers the
guard, the consistency method, the snapshot/settle baseline, the partial
import, and the rollback/verify evidence.

Scope: read-only against the production authority. No production write, no
pruning, no `.env` edit, no restart, and no `data/tofudb-authority` creation
was performed by this measurement. All writes below are under
`/mnt/rangehow/github-recovery-2026-11/tofudb-cutover-scratch-ab1f5368`,
outside the live checkout.

## 1. Empty-authority guard

The dangerous path was: explicit `TOFU_PERSONAL_STORAGE_BACKEND=tofudb` while
`data/tofudb-authority` is absent and `data/tofu.db` holds the installation.
`native_launch._bootstrap_fresh_authority` used to run `tofu-db init` for that
state, so the process served an empty native authority and the SQLite history
became invisible (not deleted, but unreachable).

The guard makes that state fail closed at the launch boundary:

- `lib/storage_authority_sql/native_launch.py:33-60` —
  `_refuse_unimported_sqlite(authority)`: a native authority with content (or
  a relocated `FASTPATH` marker) is admitted; otherwise any bytes in
  `data/tofu.db` or `data/tofu.db-wal` raise `FreshAuthorityRefused` with the
  import remedy. `None` means no authority; `-1` (unreadable) is treated as
  data.
- `lib/storage_authority_sql/native_launch.py:76` — the check runs before
  `tofu-db init` in the bootstrap.
- `lib/storage_authority_sql/native_launch.py:152` — the same check runs in
  the supervised daemon entry point before `serve`.
- `lib/storage/supervisor.py:1957` — the same check runs in the embedded
  transport before opening the authority.
- `lib/storage_authority_sql/native_launch.py:234-257` — the refusal is
  published as a structured `storage.error` / `database_unavailable`
  diagnostic (`retryable: false`) before the process fails.
- `runtime_guards.py:880-903` — `sqlite_authority_bytes` counts the main file
  and WAL; a zero-byte file with no WAL is not an authority.

Fresh install vs import therefore has one decision point at launch: native
content ⇒ serve it; native empty/absent and SQLite bytes present ⇒ refuse and
name the offline import; native empty/absent and no SQLite bytes ⇒ initialize
a true fresh install. The default selector
(`runtime_guards._personal_storage_selection`, `runtime_guards.py:940-955`)
still chooses SQLite with `storage_migration_required` when only SQLite has
data; the launch guard also covers a direct `backend='tofudb'` supervisor
construction and a bare `.env` edit.

Tests (all passing; see final report for the exact commands):

- `tests/storage/test_native_launch_fresh_install_guard.py` — 8 cases:
  populated SQLite, WAL-only, zero-byte, true fresh install, init-only
  authority, imported authority, FASTPATH marker, structured diagnostic.
- `tests/storage/test_storage_supervisor_tofudb.py::test_explicit_native_selection_refuses_populated_sqlite_authority`
  — starts the real supervisor with `TOFU_PERSONAL_STORAGE_BACKEND=tofudb`,
  a populated `tofu.db`, and no authority; expects `StorageError`
  `database_unavailable`, `retryable=False`, the import instruction, and no
  authority directory.
- `tests/storage/test_storage_supervisor_tofudb.py` — 41 passed.
- `tests/deploy/test_deployment_configuration.py` +
  `tests/deploy/test_storage_authority_selection.py` — 104 passed.
- `tests/storage/test_native_launch_fresh_install_guard.py` +
  `tests/storage/test_native_fastpath_launch.py` — 10 passed, 3 skipped
  (platform-gated).

## 2. Consistency of the source

The production authority is WAL-mode SQLite and actively writing. At
2026-11-26 18:12 +08:00 the main file was 11,834,314,752 bytes and the WAL
58,903,672 bytes; during the 91.6 s snapshot the WAL grew to 236,413,872
bytes while the main file stayed at 11,834,314,752. A read transaction fixes
its WAL end mark and therefore sees one point in time
(<https://www.sqlite.org/wal.html>, "a single read transaction only sees the
database content as it existed at a single point in time"). `VACUUM INTO`
writes a new database from that read snapshot and leaves the source file
unchanged (<https://www.sqlite.org/lang_vacuum.html>).

| Scheme | What the target sees | Downtime | Extra disk | Source writes | Prerequisites |
|---|---|---|---|---|---|
| `VACUUM INTO` from `mode=ro` (used) | One transactionally consistent point-in-time image, including committed WAL frames | None; writers continue | Snapshot size (11,763,699,712 bytes here) | None | Readable `tofu.db`, `-wal`, `-shm` (or a writable containing directory); do not use `immutable=1`, which would ignore the WAL |
| stop-the-world | The exact quiesced source, with no post-snapshot writes | Stop + settle + backup + import + verify + restart | Source backup + target (+ source) | Settle is one intentional write: running Turns become `interrupted` with a terminal settlement, exactly as boot recovery does | Owner-authorized maintenance window; no server process; `.server.lock` absent. The settle tool refuses while the lock exists (`scripts/tofudb_settle_source.py:84-86`) |

The snapshot is not itself a cutover: the importer has no delta/catch-up
mode, so a real switch must still run the full import inside the maintenance
window. The snapshot is the correct way to measure the import and rehearse it
without touching production.

The live snapshot captured in-flight work: 11 `pending`/`running` attempts,
11 running Turns, and 11 `storage_turn_projection_checkpoints`. The importer
refused it exactly as designed:

```text
REFUSED: source retains Turn projection checkpoints; settle or recover source
attempts before offline import
```

The refusal is from `_require_source_table_coverage` /
`tofudb_migration_projection.require_materialized_turns`. Settling the scratch
copy (never production) took 3.39 s and moved 11 attempts + 11 checkpoints to
zero, adding 11 terminal attempt events:

```text
{"after":{"projectionCheckpoints":0,"runningAttempts":0,
 "runningConversationAttempts":0,"runningTurns":0},
 "before":{"projectionCheckpoints":11,"runningAttempts":11,
 "runningConversationAttempts":11,"runningTurns":11},
 "executed":true,"ok":true,"settled":11}
```

## 3. Snapshot and settlement numbers

Production source at snapshot start (`VACUUM INTO`, 2026-11-26 18:12 +08:00):

| Item | Value |
|---|---:|
| `data/tofu.db` before | 11,834,314,752 bytes (11.02 GiB) |
| `data/tofu.db-wal` before | 58,903,672 bytes |
| `VACUUM INTO` wall clock | 91.577 s |
| snapshot | 11,763,699,712 bytes (10.96 GiB) |
| `PRAGMA integrity_check` on snapshot | `ok` (15.421 s) |
| `storage_conversations` | 352 |
| `storage_conversation_turns` | 1,625 |
| `storage_generation_attempts` | 1,423 (completed 1,254, failed 94, interrupted 64, running 11) |
| `storage_attempt_events` | 1,095,826 |
| `storage_events` | 1,839,847 |
| `storage_conversation_changes` | 1,099,442 |
| `storage_command_receipts_v2` | 131,678 |
| `storage_turn_projection_checkpoints` | 11 |
| `storage_raw_archives` | 25,850 |
| WAL after snapshot | 236,413,872 bytes (active writes during the read) |

Settlement changed only the in-flight state: attempts 11 running → 0,
checkpoints 11 → 0, attempt events 1,095,826 → 1,095,837. Conversations,
Turns, attempts, storage events, changes, and receipts were unchanged.

## 4. Source-shape blocker: 129-character `presentation_id`

The untouched snapshot cannot pass the Turns domain. Nine Turns carry a
129-character `presentation_id`
(`steer-requeue:injection:user-steer:router-watchdog-review:<64-hex>:output`).
The importer rejects it at `tofudb_migration_import.py:2344`
(`len(presentation_id) > 128`), mirroring the native migration restore at
`packages/tofu-db/src/turn/migration.rs:108`. The live write contract accepts
512 characters (`lib/storage_authority_sql/operations_pkg/_turns_write.py:318`,
`packages/tofu-db/src/semantic_executor.rs:2542-2548`), so the migration
restore cap is the inconsistent one. The correct fix is to widen the restore
contract to 512, not to truncate user data.

For this measurement only, the nine values were truncated by one character
on the scratch copy and the originals were saved in `normalized_ids.json`.
Counts and integrity were unchanged; all 1,625 Turns then pass
`_turn_document`. This is a rehearsal deviation, not a cutover procedure:
production was not modified.

After the measured run started, main commit `f980c674` ("share the live
presentation-id bound with offline restore") widened the contract bound to
512 in `contracts/tofudb_ir_v1.json`, consumed by live creation, the SQL
write path, the importer and the native restore. The untouched production
shape now passes that contract. This measurement used the pre-fix engine
copy (128-character restore bound), so the scratch target retains the nine
one-character truncations; the production source was never modified and the
full import was not re-run with the fixed engine.

## 5. Import measurement

### Attempt 1 (2026-11-26 18:16–23:00 +08:00)

| Item | Value |
|---|---:|
| wall clock (`/usr/bin/time -v`) | 4:43:32 (17,014.6 s) |
| user / system CPU | 8,184.19 s / 616.58 s (51%) |
| maximum RSS | 3,877,276 KiB |
| target bytes | 16,987,593,619 (16 GiB) |
| conversations | 352 complete |
| attempts | 1,423 complete |
| attempt events | 1,095,837 complete |
| Turns | 1,625 complete |
| storage events (checkpoint) | 1,839,840 of 1,839,847, incomplete |

Attempt 1 failed after the storage-event row import with
`MigrationImportError: storage_events catalog cursor did not advance`. The
checkpoint publishes every 16 rows, so its 1,839,840 was seven rows stale:
a native catalog walk of the target returned 14,374 pages / 1,839,847
identities, final page 103 rows, final cursor `null`. The defect was a label
typo: the importer checked `cursor_label='storage_events:'` while the native
scan returns `storage-events:`
(`packages/tofu-db/src/indexed_stream/migration.rs:234`). Fixed in commit
`4639844c`; `tests/tofudb/test_tofudb_migration_import.py`'s fake scan now
returns the native prefix, so the existing round-trip/resume test catches the
regression.

### Resume (2026-11-26 23:10 → 2026-11-27 01:50 +08:00)

The cursor fix allowed the checkpoint to resume. `storage_events` completed
after a domain-completion scan of 14,374 pages / 1,839,847 rows (about
1 h 50 m). The next domain, `conversation_sync_events`, has no native batch
restore: each source row is one `migration.conversation.sync.event.restore`
with a strict commit. Measured rate: 13,056 → 40,112 rows in 26.5 min
(1,022/min), then 40,112 → 56,352 in 15.9 min (1,025/min). The run was
stopped with SIGTERM at 57,552 rows; the checkpoint is durable and resumable.

| Item | Value |
|---|---:|
| resume wall clock | 2:39:37 (9,577 s) |
| resume maximum RSS | 611,780 KiB |
| target bytes at stop | 18,847,477,773 (17.55 GiB) |
| sync events / changes | 57,552 of 1,099,442 |
| projected remaining sync rows | (1,099,442 − 57,552) / 1,015 ≈ 1,026 min ≈ 17.1 h |

The import did not produce `ok`/`planId`. The key domains are complete; the
sync-event domain is not.

### Rollback and native verify (partial target)

`--rollback` (2:39.02, 189,640 KiB max RSS): `rollbackSafe=true`,
`sourceUntouched=true`, `completeDomains=7` (`tenant_users`, `trash`,
`conversations`, `attempts`, `attempt_events`, `turns`, `storage_events`),
`incompleteDomains=['conversation_sync_events']`, `unchangedDomains=64`.

`tofu-db verify` (3:43.64, 7,092,720 KiB max RSS): `verdict=ok`,
`missing_blocks=0`, `payload_segments_ok=467/467`, `pages_verified=782550`,
`semantic_verified=107069`, `history_blocks_verified=2384365`,
`wal_blocks_verified=10884`.

### Key counts

| Table | Source (settled copy) | Target | Evidence |
|---|---:|---:|---|
| conversations | 352 | 352 | native `conversation_headers` |
| turns | 1,625 | 1,625 | checkpoint `turns` complete |
| attempts | 1,423 | 1,423 | checkpoint `attempts` complete |
| attempt events | 1,095,837 | 1,095,837 | checkpoint `attempt_events` complete |
| storage events | 1,839,847 | 1,839,847 | checkpoint + 14,374-page catalog walk |
| sync events / changes | 1,099,442 | 57,552 | incomplete, stopped |
| command receipts | 131,678 | 0 | unchanged domain |
| raw archives | 25,850 | 0 | unchanged domain |

The partial target's SQL catalog refused global `generation_attempts` and
`conversation_turns` (`database_protocol_error`); `conversation_headers`
answered 352. The completed-domain checkpoint counts are the importer's own
independent target enumeration, and `rollbackSafe`/`sourceUntouched` are true.

## 6. Maintenance-window estimate

Measured components:

- clean server stop: 1.4 s after SIGTERM (observed in
  `logs/server-manager.log`; not issued by this task);
- restart request-to-ready: 35.3 s (8.9 s to spawn, 25.7 s boot), same log;
- settle: 3.39 s for 11 running attempts/checkpoints;
- import work so far: 4:43:32 (through the storage-event rows) + 1 h 50 m
  (storage-event catalog scan) + 2:39:37 (resume to 57,552 sync rows) ≈
  9 h 13 m;
- rollback: 2:39.02; native verify: 3:43.64;
- `.env` edit: sub-second;
- backup: 10.73 s for the 11,776,622,592-byte settled snapshot with
  `cp --reflink=auto`; the volume refused reflink (`Operation not supported`),
  so this was a full copy.

The remaining sync rows alone project to ~17.1 h from the measured rate, and
the sync domain still needs its own catalog scan (the storage-event scan ran
1,839,847 rows in ~1 h 50 m, i.e. ~16.7k rows/min). The 64 unchanged domains
(command receipts 131,678, raw archives 25,850 and the rest) are additional.
At this measurement's strict per-row sync-event lane the minimum full
maintenance window was therefore **>27 h** (about 9 h 13 m already measured +
17.1 h sync rows + ~1.1 h sync scan + the remaining domains), before backup,
verify, rollback and restart. That was the pre-batch state.

Superseded 2026-11-27: `migration.conversation.sync.event.restore_batch` now
restores the domain at 23,485 rows/min (46.8 min for 1,099,442 rows) and the
full domain, including its two complete per-row verification passes, completes
in 4:10:25. The follow-up measurement and the revised all-72-domain window are
in `docs/evidence/tofudb-sync-batch-20261127/README.md`. The snapshot still
cannot be pre-loaded because the importer has no delta mode.

## 7. Scratch location and cleanup

Scratch root:
`/mnt/rangehow/github-recovery-2026-11/tofudb-cutover-scratch-ab1f5368`.

It is a sibling of the live checkout, not inside it. This follows the same
isolation rule as `scripts/tofudb_load_test.py:127-136`: a root containing a
live `data/native-storage-connection.json` (or lying under a checkout that
does) is refused. The scratch root has no such marker and is on the same
large data volume as the production checkout. Cleanup (after evidence is
copied into the repository):

```sh
rm -rf /mnt/rangehow/github-recovery-2026-11/tofudb-cutover-scratch-ab1f5368
```

## 8. Verification runs (final tree)

| Command | Result |
|---|---|
| `PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q tests/storage/test_native_launch_fresh_install_guard.py tests/storage/test_native_fastpath_launch.py tests/storage/test_storage_supervisor_tofudb.py::test_explicit_native_selection_refuses_populated_sqlite_authority tests/deploy/test_storage_authority_selection.py tests/deploy/test_deployment_configuration.py` (with `TOFUDB_BIN` pointing at the engine) | **118 passed** in 3.27 s |
| `TOFUDB_BIN=<engine> PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q tests/storage/test_storage_supervisor_tofudb.py` | **41 passed** in 8.69 s |
| `PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q tests/tofudb/test_tofudb_migration_import.py` | **150 passed, 1 skipped** in 813.65 s |
| `... -k 'presentation or 129 or 513'` | **2 passed** (merged 512 bound) |
| `python3 scripts/gen_tofudb_ir_contract.py --check` | exit 0 |
| `python3 scripts/check_architecture.py` | exit 1 on two pre-existing findings: `_archives.py:12` imports `lib.agent_core`, and `lib/` top-level modules 110 -> 111. Neither is in this diff; `lib/*.py` is 111 at the base commit `1511c15b` and `_archives.py` is unchanged. The touched-module suites above pass. |

Raw logs: `artifacts/tests-supervisor-final.log`,
`artifacts/tests-import-final.log`, `artifacts/tests-guard.log`.
