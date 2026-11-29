# SQLite → TofuDB cutover runbook

Owner of the procedure: this document. Import semantics:
`docs/STORAGE_TOFUDB.md` (offline importer). Selection: `docs/STORAGE.md`
(`TOFU_PERSONAL_STORAGE_BACKEND`; `TOFU_STORAGE_MODE` is retired). Engine
deployment: `docs/NATIVE_STORAGE_LIFECYCLE.md` ("Engine certification gate").

Status: prepared 2026-11-25 against the `feat/native-swarm-lifecycle` tree
merged with `main`. The equivalent drill (section "Rehearsal evidence") ran on
copies only. **No step here has been executed against the live instance.**

Every step fails closed. A failure before step 6 leaves SQLite selected and the
source untouched; a failure after step 6 is rolled back by step 9. Nothing in
this runbook deletes `data/tofu.db`, `data/tofudb-authority`, or a backup.

The Settings → Database switch now implements the same boundary interactively:
`system.begin_migration` drains and pauses SQLite writes; the verified backup is
copied to `data/migration/tofudb-migration-source.sqlite3` and that copy is
settled offline before the import, so the backup stays a pristine rollback
anchor. The panel shows phase/domain/row progress, refuses a bare switch while
SQLite holds data and no native authority exists, and after a restart offers
`Resume migration` on the journal's pinned snapshot or `Abandon migration`
(releases the pause and removes only migration-owned artifacts). Resume freezes
writes immediately and excludes writes made since the interruption. The manual
procedure below remains the certification/rollback authority and the path for a
fully stopped deployment.

---

## 0. Preconditions

Run from the project root. `PY=.venv/bin/python3`.

### P1 — the deployable commit has a certification record

```sh
PYTHONPATH=$PWD $PY - <<'PY'
from pathlib import Path
from serverctl_pkg import native_engine, engine_certification
root = Path('.').resolve()
source = native_engine.source_fingerprint(root)
contract = native_engine.storage_contract_sha256(root)
record, why = engine_certification.passing_record(root, source, contract)
print(f'source={source}\ncontract={contract}')
print(f'record={record.directory}' if record else f'MISSING: {why}')
print(f'binary={record.binary}' if record else '')
PY
```

Success: `record=packages/tofu-db/target/engine-certifications/<source>/<contract>`
and a `binary=` line. Failure: stop here; produce the record with
`python3 scripts/engine_certify.py --fixture <settled authority> --commit HEAD`
(the gate takes 1–2 h). A restart with no record is refused by
`UncertifiedEngineRefusedError`; **never** use
`serverctl restart --deploy-uncertified-engine` for a planned cutover.

Record the resolved `source`, `contract`, and `binary` path in the operator
log. Step 4 imports with that exact binary.

### P2 — headroom

```sh
stat -c 'source_bytes=%s' data/tofu.db
df -k --output=avail data | tail -1
```

Success: available KiB ≥ 2.5 × `source_bytes`. The import writes a new
authority while the source, its backup, and the WAL still exist.

### P3 — target is absent or empty

```sh
ls -A data/tofudb-authority 2>/dev/null || echo 'absent (ok)'
```

Success: absent or empty. A non-empty authority is either already imported
(verify it, don't re-import) or user content (never overwrite).

### P4 — no stale cutover state

```sh
test ! -e data/.cutover_tofudb_status || cat data/.cutover_tofudb_status
test ! -e data/tofudb-import-checkpoint.json || echo 'resume checkpoint present'
```

A resume checkpoint is acceptable only for the exact same source and target
UUID; the importer re-verifies the already-restored prefix.

---

## 1. Quiesce writes (silent window)

Goal: no writer can change the source between the settle, the backup, and the
snapshot.

```sh
touch data/.tofu_guard_disabled          # keep the watchdog from relaunching
python3 serverctl.py stop                # interactive confirmation, or the UI approval
for i in $(seq 1 30); do ss -ltn | grep -q ':15000 ' || break; sleep 1; done
ss -ltn | grep ':15000 ' && echo 'PORT STILL BOUND'
ps -eo pid,args | grep -E '[s]erver\.py|[t]ofu-db serve' || echo 'no server process'
```

Success: no `:15000` listener, no `server.py`, no `tofu-db serve`. Failure:
stop the residual process through `python3 serverctl.py stop`; do not snapshot.

Rollback (any failure before step 6):
`rm -f data/.tofu_guard_disabled && python3 serverctl.py start`.

---

## 2. Settle checkpoint

The importer refuses running Attempts and populated Turn projection
checkpoints (`settle or recover source attempts before offline import`). Boot
recovery leaves `conversation-attempt:` rows to their resume owner, so a
source stopped mid-Turn keeps them. `scripts/tofudb_settle_source.py` settles
them with the same transaction `turn.recover` uses.

```sh
python3 scripts/tofudb_settle_source.py --db "$PWD/data/tofu.db"            # dry run
python3 scripts/tofudb_settle_source.py --db "$PWD/data/tofu.db" --execute
```

Success (JSON lines):

- dry run: `{"executed":false,...,"before":{...}}`, no write;
- execute: `"ok":true`, `"after":{"projectionCheckpoints":0,"runningAttempts":0,"runningConversationAttempts":0,"runningTurns":0}`,
  `"settled":N`.

The tool takes `BEGIN IMMEDIATE` before writing, refuses a directory holding
`.server.lock`, commits one bounded chunk per transaction, checkpoints the WAL
(`PRAGMA wal_checkpoint(TRUNCATE)`) and is idempotent.

Verify independently:

```sh
sqlite3 data/tofu.db "SELECT COUNT(*) FROM storage_turn_projection_checkpoints; \
SELECT COUNT(*) FROM storage_generation_attempts WHERE status IN ('pending','running'); \
SELECT COUNT(*) FROM storage_conversation_turns WHERE status IN ('pending','running');"
ls -l data/tofu.db-wal 2>/dev/null || echo 'no WAL file'
```

Success: `0`, `0`, `0`, and a 0-byte or absent WAL. Failure: do not proceed.
The source is still authoritative; `python3 serverctl.py start` restores
service on SQLite.

> Every running Turn becomes `interrupted` with its exact folded projection and
> one `terminal_settlement` attempt event — exactly the recovery settlement.
> This is the one intentional source write. It is idempotent and never deletes
> user content.

---

## 2a. Expired transport retention (before the snapshot)

The importer copies every remaining transport row, including rows that the
retention contract has already expired: 6-hour streaming task events, 1-day
settled attempt events, 1-day conversation-sync replay rows, and 1-day command
receipts. On the
2026-11-28 live-shape source those expired rows were 5.1 GiB of attempt events
plus 2.6 GiB of streaming events — roughly a quarter of the 30 GB import and
most of its slowest domain. Delete them while the server is stopped:

```sh
python3 scripts/storage_deep_clean.py --offline --no-vacuum --confirm
```

Success: it prints a retention/compaction report with the deleted transport
rows and the deferred-index transition; the command is idempotent and deletes
only expired transport rows, never turns, messages, records, credentials, or
other user content. `--no-vacuum` leaves the file's free pages in place (the
importer scans live rows, so physical compaction is unnecessary before an
import; use `--offline --confirm` only when the SQLite authority itself must
shrink). A failed command leaves the source untouched: do not snapshot; retry
or stop the cutover here.

Structural task evidence (`messages_snapshot` request/state,
`tool_wire_projection`, `round_usage`, `round_start/end`, `flow_iteration`) now
retains for 1 day, aligned with the conversation-sync replay window, instead
of the former 30-day window. This was the largest long-term tier (full model context per round,
~1.6 GiB/day on the same source); the former 30-day window retained it long
after replay ended.

## 3. Backup (checksum + location)

```sh
export STAMP=$(date +%Y%m%d-%H%M%S)
export BK="data/backups/cutover-$STAMP"
mkdir -p "$BK"
cp --reflink=auto data/tofu.db "$BK/tofu.db"
for ext in wal shm; do [ -f "data/tofu.db-$ext" ] && cp --reflink=auto "data/tofu.db-$ext" "$BK/tofu.db-$ext"; done
cp -p .env "$BK/env.before"
sha256sum data/tofu.db "$BK/tofu.db" | tee "$BK/SHA256SUMS"
stat -c '%s %n' data/tofu.db "$BK/tofu.db" | tee -a "$BK/SHA256SUMS"
sqlite3 "$BK/tofu.db" 'PRAGMA integrity_check;' | tee "$BK/integrity.txt"
echo "backup=$BK source_sha256=$(sha256sum data/tofu.db | cut -d' ' -f1)" | tee -a "$BK/SHA256SUMS"
```

Success: the two SHA-256 digests are equal, the two byte sizes are equal, and
`integrity_check` prints `ok`. Record `$BK` and the digest in the operator log.
Failure: fix the copy; never import without a verified backup.

The rollback anchor is `$BK/tofu.db`; `$BK/env.before` restores the selection.

---

## 4. Import

```sh
BIN='<binary from P1>'
INIT=$(packages/tofu-db/target/release/tofu-db init --data-dir data/tofudb-authority 2>/dev/null \
  || "$BIN" init --data-dir data/tofudb-authority)
echo "$INIT"
UUID=$(printf '%s\n' "$INIT" | tr ' ' '\n' | sed -n 's/^authority_uuid=//p')
test -n "$UUID" || { echo 'init produced no authority_uuid'; exit 1; }
```

If `data/tofudb-authority` is absent, `init` is required. Use the certified
`$BIN` for both `init` and `--binary` (exact bytes the restart will deploy).

```sh
TOFU_DB_PAYLOAD_SEGMENT_CACHE_BYTES=4294967296 \
TOFU_DB_CHECKPOINT_MATERIALIZE_BATCH_BYTES=67108864 \
TOFU_MIGRATION_SKIP_ROW_VERIFY=1 \
$PY -m lib.storage_authority_sql.migration.tofudb_migration_import \
  --source "$PWD/data/tofu.db" \
  --checkpoint "$PWD/data/tofudb-import-checkpoint.json" \
  --binary "$BIN" \
  --target "$PWD/data/tofudb-authority" \
  --owner-id 1 --tenant-id 1 \
  --authority-uuid "$UUID" \
  --batch-rows 128 \
  | tee data/backups/cutover-$STAMP/import-result.json
```

Success: `{"ok":true,"planId":"tofu-db.offline-import.v29",...}` and exit 0.
Failure: retry once with the same command (the checkpoint and target resume;
the importer re-verifies the restored prefix). A second failure rolls back via
step 9; keep `data/tofudb-authority` and the checkpoint as evidence.

The four environment values above are the cutover's documented bulk lane
(`cutover_tofudb.sh`); they bound transfer buffers, not correctness.
`TOFU_MIGRATION_SKIP_ROW_VERIFY=1` elides the per-write row re-read for
eligible domains; conversation sync events now always receive their batched
body/version/clock check before checkpoint progress. Domain-completion and
resume verification remain for every domain. An older incomplete checkpoint
written with the skip setting is not evidence that its prefix was already
verified; resume rechecks it.

---

## 5. Verify

### 5a — rollback safety and source integrity

```sh
$PY -m lib.storage_authority_sql.migration.tofudb_migration_import \
  --source "$PWD/data/tofu.db" \
  --checkpoint "$PWD/data/tofudb-import-checkpoint.json" \
  --authority-uuid "$UUID" \
  --rollback | tee data/backups/cutover-$STAMP/rollback.json
```

Success: `"rollbackSafe":true`, `"sourceUntouched":true`,
`"incompleteDomains":[]`. This re-hashes the pinned source against the
checkpoint binding: it proves the source was never modified and every domain
is complete.

### 5b — native store integrity

```sh
"$BIN" verify --data-dir data/tofudb-authority
```

Success: `verdict=ok` and `missing_blocks=0`.

### 5c — counts and digests per domain

```sh
PYTHONPATH=$PWD $PY - <<'PY'
import json, sqlite3, sys
from lib.storage_authority_sql.migration.tofudb_migration_import import PLAN
checkpoint = json.load(open('data/tofudb-import-checkpoint.json'))
domains = checkpoint['body']['domains']
source = sqlite3.connect('file:data/tofu.db?mode=ro', uri=True)
tables = {row[0] for row in source.execute(
    "SELECT name FROM sqlite_schema WHERE type='table'")}
problems = []
for domain in PLAN['domains']:
    entry = domains.get(domain['name'])
    names = [table['name'] for table in domain['tables'] if table['name'] in tables]
    if set(names) & {'storage_records'}:
        # task_results, continuation, records and the paper budgets are
        # namespace-filtered views of one physical table. The importer's own
        # per-domain target enumeration (and 5a) verifies those rows; a
        # table-wide count would count the same bytes once per namespace.
        ok = bool(entry) and entry['complete']
        print(f"{'ok ' if ok else 'BAD'} {domain['name']:36s} namespace rows={entry and entry['rows']}")
    else:
        rows = sum(source.execute(f"SELECT COUNT(*) FROM {name}").fetchone()[0]
                   for name in names)
        ok = bool(entry) and entry['complete'] and entry['rows'] == rows
        print(f"{'ok ' if ok else 'BAD'} {domain['name']:36s} source={rows:>7} recorded={entry and entry['rows']}")
    if not ok:
        problems.append(domain['name'])
print('PROBLEMS:', problems or 'none')
sys.exit(1 if problems else 0)
PY
```

Success: every line `ok`, `PROBLEMS: none`, exit 0. `entry['rows']` is the
source row count the importer independently matched against the target digest
before publishing each domain.

### 5d — key-table spot checks

```sh
sqlite3 data/tofu.db "SELECT COUNT(*) FROM storage_conversations; \
SELECT COUNT(*) FROM storage_generation_attempts;"
printf 'SELECT COUNT(*) AS n FROM conversation_headers;\n'  | "$BIN" sql --data-dir data/tofudb-authority --tenant-id 1 --owner-id 1
printf 'SELECT COUNT(*) AS n FROM generation_attempts;\n'    | "$BIN" sql --data-dir data/tofudb-authority --tenant-id 1 --owner-id 1
```

Success: `conversation_headers` equals the source conversation count and
`generation_attempts` equals the source attempt count. The native SQL catalog
is key-prefix scoped: a global `COUNT(*) FROM conversation_turns` is refused
by design, so turns and the other durable tables are covered by 5a (the
importer independently enumerated every target domain) and 5c.

Any mismatch: **do not edit `.env`**; go to step 9.

---

## 6. Change `.env`

Use the product writer (atomic, preserves unrelated lines):

```sh
PYTHONPATH=$PWD $PY - <<'PY'
from tofu_dotenv import update_dotenv_file
update_dotenv_file('.env', {'TOFU_PERSONAL_STORAGE_BACKEND': 'tofudb'})
PY
grep -n '^TOFU_PERSONAL_STORAGE_BACKEND=' .env
grep -n 'TOFU_STORAGE_MODE' .env && echo 'RETIRED KEY PRESENT — remove it'
```

Success: exactly one line `TOFU_PERSONAL_STORAGE_BACKEND=tofudb`, and no
`TOFU_STORAGE_MODE` (retired; the selection is only the backend key). Optionally
set `TOFUDB_TRANSPORT=auto` (default); do not set it to `embedded` unless the
authority volume is local.

When the default-selection resolver (`docs/STORAGE.md`, "Default selection and
upgrades") is present, an installation whose `data/tofudb-authority` holds
content already selects `tofudb` without this line; the explicit line remains
an owner override and makes the window unambiguous. Before that resolver
lands, the line is mandatory.

Failure: `cp -p "$BK/env.before" .env`, stay on SQLite.

**Startup guard.** A completed import, not the key edit, is what makes the
native authority servable. If `data/tofudb-authority` is absent or still empty
while `data/tofu.db` holds bytes, `lib/storage_authority_sql/native_launch.py`
refuses before `tofu-db init`/`serve` and reports `existing SQLite authority …
Import it first`. The same guard covers an interrupted step 4 (init done,
import failed) and a bare `.env` edit. Do not delete or move `data/tofu.db` to
silence it.

---

## 7. Restart on the native authority

```sh
rm -f data/.tofu_guard_disabled
python3 serverctl.py restart
```

Success:

- `curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:15000/api/health`
  → `200`;
- `data/native-storage-service.json` shows `"plan": {"backend": "tofudb", ...}`
  and `"state": "ready"`;
- `data/native-storage-connection.json` names the native transport;
- the restart output carries a `TOFU_ENGINE_DECISION` line that selects the
  P1 record (not a keep, not an override).

Failure `UncertifiedEngineRefusedError`: the record does not cover the
restarted commit/contract; **do not** override. Go to step 9.

Failure `StorageError database_unavailable` naming an existing SQLite
authority: the import did not complete, or the target is still init-only.
Return to step 4; never delete either authority to get past the refusal.

---

## 8. Post-cutover verification

```sh
curl -s http://127.0.0.1:15000/api/health
curl -s -o /dev/null -w '%{http_code}\n' 'http://127.0.0.1:15000/api/v4/conversations?limit=1'   # 200
curl -s 'http://127.0.0.1:15000/api/v4/conversations?limit=1' | head -c 400
```

Then in the UI: open a recent conversation (history renders), run one search,
and send one short Turn. Success: history, search, and a settled reply, with
no `StorageError` / `database_protocol_error` / `database_integrity` in
`logs/server-console.log`.

Before the next planned restart of the native authority, run
`python3 scripts/tofudb_prestop_check.py --json` (WAL windows within the
contract threshold).

Keep `$BK`, `data/tofudb-import-checkpoint.json`, and the pre-cutover
`data/tofu.db` indefinitely; the SQLite authority is the rollback anchor and a
switch deletes nothing.

---

## 9. Rollback

**Before step 6** (source not yet selected): `python3 serverctl.py start`
(SQLite). The source was never modified by the import.

**After step 6 / a failed restart:**

```sh
python3 serverctl.py stop
cp -p "$BK/env.before" .env                      # restores sqlite (or removes the key)
rm -f data/.tofu_guard_disabled
python3 serverctl.py start
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:15000/api/health   # 200
```

`data/tofu.db` is untouched (verified by 5a); `data/tofudb-authority` is
retained as evidence. Do not delete either.

**Engine rollback while staying on TofuDB**: follow
`docs/STORAGE_OPERATIONS.md`, "Engine rollback across routing-root version 2"
(stop, `rewrite-history-routing` with the deployed binary, `verify`, then
start the older certified engine). A plain binary downgrade after the first
compaction slice exits with `history routing root header mismatch`.

---

## Known defects found while preparing this runbook

Fixed in this preparation (production-shaped drill):

1. The v29 importer sent `occurred_at_ms`/`committed_at_ms`/`payload_json` to
   `migration.conversation.sync.event.restore`, whose native request requires
   `created_at_ms` and the exact event bytes. Most source rows are
   `attempt.event` references (`{}` + `attempt_sequence`); the importer now
   rebuilds the envelope the SQL authority returns and preserves inline bytes.
2. The sync-event catalog verifier required the `conversation_sync_events:`
   cursor while the native scan returns `sync-events:`; heads likewise needed
   `sync-heads:` and the `updated_at_ms` restore field.

Still blocking certification (pre-existing on `main`, not caused by the lane):

3. `maintenance::tests::idle_rounds_commit_sync_marker_release_after_conversation_delete`
   fails deterministically (`maintenance never settled`, 200 rounds) on
   `main` alone. The engine certification gate cannot publish until it is
   fixed; do not weaken the test.
4. `maintenance::tests::a_long_scope_round_never_starves_the_background_overlay_drain`
   and `embed::query_cache_tests::query_result_cache_snapshot_tracks_acknowledged_turns_and_exact_window_identity`
   are load-sensitive: each passes serially on some runs and fails on others.
   Reproduce with the exact commands in the final report before attributing
   them to a change.

Legacy operator tool (do not use):

5. `cutover_tofudb.sh` step `[1.5]` calls
   `scripts/tofudb_normalize_source.py`, which does not exist in this tree (and
   never appears in its history), so the script rolls back before the import.
   It also imports without settling in-flight conversation attempts. Use this
   runbook.
6. The database-panel switch (`lib/database_panel/switch.py`) imports against a
   live `system.backup` snapshot; that snapshot can contain running attempts,
   so a mid-Turn switch fails with the settle refusal. Use the maintenance
   window above when any Turn is active.

Fixed during the 2026-11-26 live-shape measurement:

8. Large `storage_events.event_json` rows are stored in the SQL authority's
   private `tofu.task-event.zlib.v1` envelope. The importer forwarded the
   envelope bytes to `migration.storage.event.restore`, whose indexed JSON
   projection rejected them with `database_integrity_error: indexed event JSON
   is invalid`. `_storage_event_document` now decodes through
   `lib/storage_authority_sql/task_event_codec.py`; the native target receives
   the exact decoded JSON bytes. Covered by
   `tests/tofudb/test_tofudb_migration_import.py::test_import_storage_events_decodes_compressed_task_payload`.

9. The turns-domain refusal (`turn snapshot is invalid`, former blocker 7) is
   fixed by one contract bound: `conversation_turns.maximumPresentationIdCharacters`
   in `contracts/tofudb_ir_v1.json` (512 characters, the existing live-create
   limit). Live native creation, the SQL write path, the offline importer and
   the native restore all consume the generated constant; restore accepts the
   129-character production identity and preserves it byte-for-byte, while a
   513-character value is still refused rather than truncated. The full
   7.66 GiB import was not re-run in this change; the turns-domain validation
   that produced the refusal no longer rejects these rows.

10. `conversation_sync_events` had no batch restore, so each of its 1,099,442
    rows paid one `migration.conversation.sync.event.restore` with a strict
    commit. `contracts/tofudb_ir_v1.json` now declares
    `migration.conversation.sync.event.restore_batch`. The native handler
    (`packages/tofu-db/src/turn/sync_event_migration.rs`) decodes and
    envelope-checks every row before one transaction, preserves insert-or-match
    on exact bytes and the retention/age plus Attempt-reference indexes, and
    commits the bounded run once; a failing row aborts the whole batch.
    `_import_conversation_sync_events` batches 128 rows, keeps the single-row
    path for events larger than the frame-derived hex bound, and still verifies
    every target row byte-for-byte through its completion catalog. Measured on
    the 11.76 GB production-shaped snapshot: 23,485 rows/min restore (46.8 min
    for 1,099,442 rows) and 4:10:25 for the full domain including its two
    complete per-row verification passes. Coverage:
    `turn::sync_event_migration::tests::sync_event_batch_*` and
    `test_offline_child_sync_event_batch_resumes_after_verified_prefix`.

---

## Rehearsal evidence (2026-11-25, copies only)

Exact commands and outputs are in the final report. Summary:

- Consistent live snapshot: `VACUUM INTO` from a read-only connection
  (5,160,902,656 bytes), WAL-safe and non-restarting. It held 15 running
  conversation attempts and 15 projection checkpoints.
- Unsettled snapshot: the importer refused with the settle instruction; the
  preflight now names that instruction before the generic unmapped-table
  refusal.
- Settlement: `scripts/tofudb_settle_source.py` took 15 attempts + 15
  checkpoints to 0, idempotently.
- Full drill on a production-shaped SQLite authority (117 conversations, 838
  turns, 419 attempts, 948 sync changes, 1,115 command receipts, created by the
  load harness through the application storage code): import `ok`, 86
  checkpoint domains, 4,191 rows, `--rollback` `rollbackSafe=true`,
  `sourceUntouched=true`, `incompleteDomains=[]`, `tofu-db verify`
  `verdict=ok missing_blocks=0`, and 117/419 key-table counts.
- Certification gate on the final tree: build, both isolated certifications,
  ff-native (227 passed), load (624 s, clean stop, empty WAL) and the
  multi-engine rollback drill (8 legs, one digest) pass; only `cargo-lib`
  fails, on the pre-existing maintenance tests above. No record was published.
- Not rehearsable here: stopping the live server, the live settle, the `.env`
  flip, engine deployment and restart, and the live-census import duration
  (4.7 GB: 142 conversations, 615 turns, 489k attempt events, 726k storage
  events, 487k sync changes, 51k receipts; a partial attempt-events import was
  stopped after the preflight and is not a certification result).

## Live-shape import measurement (2026-11-26, read-only snapshot)

This measured the actual `data/tofu.db` without stopping or writing it. The
source was 8,228,982,784 bytes (7.66 GiB) plus a 42,493,712-byte WAL when the
snapshot started; it grew to 8,250,949,632 bytes plus a 145,584,352-byte WAL
during the 51-second snapshot window, confirming active writes.

- `VACUUM INTO` from a `mode=ro` connection: 42.43 s, 8,184,565,760 bytes,
  `PRAGMA integrity_check=ok` (9.10 s). Snapshot counts: 268 conversations,
  1,236 turns, 1,041 attempts, 752,366 attempt events, 22 running attempts,
  22 projection checkpoints.
- Settling the scratch copy: 3.39 s; 22 running attempts and 22 checkpoints to
  zero, 22 attempt events added (752,388). The live source was not settled:
  `scripts/tofudb_settle_source.py` refuses while `data/.server.lock` exists.
- First import pass: 4,515.79 s (75.3 min), 2.9 GB target, five complete
  domains (752,388 attempt events, 1,041 attempts, 268 conversations). It then
  failed `turn snapshot is invalid` on the 129-character presentation IDs
  (since fixed; see item 9). This is a measured lower bound for the import phase, not the full
  window.
- A scratch-only normalization of the seven IDs (integrity still `ok`, counts
  unchanged; the live source held nine by 18:12) completed the turns domain
  (1,236) and then exposed blocker 8;
  the decode fix is in this tree. A further resume imported 403,968 of
  1,017,139 `storage_events` rows before it was stopped to verify the partial
  target; no full-import wall-clock total is claimed here.
- Partial-target verification: `--rollback` in 104.25 s returned
  `rollbackSafe=true`, `sourceUntouched=true`,
  `incompleteDomains=["storage_events"]`, six complete domains and 65 unchanged
  domains. `tofu-db verify` in 33.72 s returned `verdict=ok missing_blocks=0`
  on the 6.3 GB target at that point; `conversation_headers` was 268 and one
  coordinator conversation matched the source exactly at 168 turns / 85
  attempts. The importer never printed `ok/planId`, because the source blockers
  above prevent a complete pass.
- The production server restarted at 15:42 (manager log) while this measurement
  ran; this task did not issue it. The production selection stayed SQLite,
  `data/tofudb-authority` stayed absent, and `.env` kept its 2026-11-24 mtime
  and no backend key. By 15:50 the live source had grown to 11,188,944,896
  bytes, 330 conversations, 1,483 turns, 1,281 attempts and 1,022,279 attempt
  events; a cutover must freeze a source of that current size, not this
  snapshot's.
