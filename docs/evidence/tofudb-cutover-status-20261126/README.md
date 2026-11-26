# TofuDB cutover status — 2026-11-26 (read-only)

Scope: answer whether the live instance has switched to TofuDB, prove the
current storage authority, judge the engine-certification gate, and turn
`docs/runbooks/TOFUDB_CUTOVER.md` into an executable checklist.

Method: read-only. SQLite was opened with `mode=ro` and
`PRAGMA query_only=ON`; no live data, `.env`, process, or service state was
changed. The only write was a throwaway empty authority under `$TMPDIR` to
prove that the certification gate can be given a fixture (removed by the
task's scratch lifecycle). `packages/tofu-db/target/release/tofu-db init`
was run only against that temporary directory.

## Bottom line

**No — the instance has not switched to TofuDB, not even partially.** The
running application still selects the SQLite authority. None of the nine
runbook steps has been executed against the live instance
(`docs/runbooks/TOFUDB_CUTOVER.md:7-9` states this explicitly).

The product **default** has changed to TofuDB, but an existing SQLite
authority is deliberately kept readable and writable under
`storage_migration_required` until the certified import runs. "Default is
now TofuDB" and "this instance is on TofuDB" are two different facts.

Do **not** switch now. The hard blockers are:

1. there is no engine-certification record for HEAD (`P1` fails);
2. `data/tofudb-authority` does not exist, so `P3` is "absent" but steps 2-5
   have not run;
3. the instance is actively writing: at `2026-11-26T05:54:14Z`, 19
   `pending`/`running` attempts, 18 projection checkpoints, and the SQLite
   file grew from 7,649,054,720 to 7,798,177,792 bytes during this inspection;
4. `data/.server.lock` exists, so the settle tool would refuse
   (`scripts/tofudb_settle_source.py:84-86`), and the settle is a live write
   that needs an owner-authorized maintenance window;
5. flipping `.env` and restarting before the import would bootstrap an
   **empty** native authority (`lib/storage_authority_sql/native_launch.py:29-56,117-118`;
   `lib/storage/supervisor.py:1955-1957`). The 7.8 GB SQLite data would not
   be deleted, but the instance would come up without it.

## 1. What the running process actually uses

Processes (live, read-only):

```text
$ ps -o pid,ppid,etimes,rss,args -p 4028348,4028361,4160793
    PID    PPID ELAPSED    RSS COMMAND
4028348  254154   20255  31120 ... -m serverctl_pkg.native_storage_host ... --state-file .../native-storage-service.json
4028361  4028348   20255 793116 ... -m lib.storage_authority_sql
4160793  254154   14338 518696 ... server.py
```

- API host: `server.py`, PID 4160793.
- Storage owner: `serverctl_pkg.native_storage_host` PID 4028348, with the
  **SQL sidecar** PID 4028361 running `lib.storage_authority_sql`.
- `data/native-storage-service.json:16-21`:

```json
"plan": {
  "backend": "sqlite",
  ...
},
"state": "ready",
```

- `data/native-storage-connection.json` (token redacted):
  `{"backend":"sqlite","format":"tofu.storage-connection/v1","host":"127.0.0.1","port":48749,"protocol":"storage.v1",...}`
- `data/tofudb-authority` is **absent** (`ls -A` prints nothing; the
  directory does not exist). The authority in use is `data/tofu.db`.
- `.env` has **no** `TOFU_PERSONAL_STORAGE_BACKEND` line
  (`grep -n '^TOFU_PERSONAL_STORAGE_BACKEND=' .env` → exit 1). No explicit
  override is in effect.

Resolving the selection with the process owner's own code:

```text
$ PYTHONPATH=$PWD .venv/bin/python3 - <<'PY'
from runtime_guards import load_deployment_configuration, storage_data_directory
d = storage_data_directory()
c = load_deployment_configuration(data_dir=d)
print('personal_storage_backend=', c.personal_storage_backend)
print('storage_backend_source=', c.storage_backend_source)
print('storage_migration_required=', c.storage_migration_required)
PY
personal_storage_backend= sqlite
storage_backend_source= legacy_sqlite
storage_migration_required= True
```

The startup log says the same thing (`logs/app.log.2026-11-26.00001:84548`):

```text
2026-11-26 08:07:43 [WARNING] tofu.storage.supervisor [MainThread]:
Storage upgrade required: an existing SQLite authority in
/mnt/rangehow/github-recovery-2026-11/ToFu/data is served read/write so its
data stays available; the default is now TofuDB. Start the certified
sqlite→tofudb import (Settings → Database, or the database panel switch with
migrate=true), then restart. Startup never writes a native authority over it.
```

That warning is emitted by `lib/storage/supervisor.py:1841-1849`.

### Data volume at `2026-11-26T05:54:14Z`

| Item | Value |
|---|---:|
| `data/tofu.db` | 7,798,177,792 bytes (7.26 GiB) |
| `data/tofu.db-wal` | 22,454,032 bytes |
| `data/tofudb-authority` | absent |
| `storage_conversations` | 256 |
| `storage_conversation_turns` | 1,183 |
| `storage_generation_attempts` | 998 |
| — `completed` / `failed` / `running` / `interrupted` / `pending` | 899 / 65 / 18 / 15 / 1 |
| `storage_attempt_events` | 721,474 |
| `storage_events` | 951,743 |
| `storage_conversation_changes` | 721,286 |
| `storage_command_receipts_v2` | 83,418 |
| `storage_turn_projection_checkpoints` | 18 |
| `storage_raw_archives` | 16,963 |
| `storage_search_conversations` / `storage_search_turns` | 0 / 0 |

The counts moved during the inspection: at the first snapshot
(`05:45:55Z`) conversations were 251, attempt events 697,257 and events
895,594; by the final snapshot (`05:54:14Z`) they were 256, 721,474 and
951,743, and SQLite had grown from 7,649,054,720 to 7,798,177,792 bytes.
This is a live, writing instance, not a quiesced one.

## 2. Default vs. instance

The single authority for the default is
`runtime_guards.PERSONAL_STORAGE_DEFAULT_BACKEND = 'tofudb'`
(`runtime_guards.py:838`), asserted by
`tests/deploy/test_storage_authority_selection.py:154`, and documented in
`docs/STORAGE.md:37-56`.

The resolver is `_personal_storage_selection` (`runtime_guards.py:926-941`):

- native authority holding content → `tofudb` / `default`;
- existing SQLite content and no native content → `sqlite` / `legacy_sqlite`;
- no authority data → `tofudb` / `default`.

`DeploymentConfiguration.storage_migration_required` is true only for the
`legacy_sqlite` case (`runtime_guards.py:978-981`). That is exactly the live
state. The default-change commit did not and cannot migrate this instance;
the migration is the runbook's import step.

## 3. Engine certification gate

### 3.1 P1 now: no record

```text
$ PYTHONPATH=$PWD .venv/bin/python3 - <<'PY'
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
source=1d6b23ac1182feee65b5f085e83bcdf82ed8b975698ad5b3f42fc23cd096e8dd
contract=98b6f102a5376e57fe2bc1db0414cda68e70cadb56fffe41644fa2204aa7252e
MISSING: no certification record exists for it with storage contract 98b6f102a537
```

`packages/tofu-db/target/engine-certifications/` contains only
`.gate.lock`; there is no published record. The same source and contract
fingerprint were produced from a clean worktree at HEAD (`1a7fe8ce`), so
certifying HEAD would cover the live deployable engine inputs (the shared
checkout's uncommitted changes are docs/frontend/static only).

### 3.2 The cargo-lib blocker

The deterministic maintenance failure is addressed at HEAD by commit
`60349b4f` (`test(tofu-db): measure maintenance and cache specs on progress,
not mount speed`, 2026-11-26 05:27 +0800, ancestor of HEAD). The test
`packages/tofu-db/src/maintenance.rs:2420` still has its 200-round bound
(`:2466`), but now finishes each committed physical drain with
`merge_entity_overlay_for_test()` instead of waiting for the mount-paced
background slices. The commit message states the semantic assertions are
unchanged.

The coordinator-supplied equivalent full run (2695 passed / 0 failed) is
consistent with that change, but it is **not recorded in this checkout**,
and this task did not rerun cargo: `scripts/remote_cargo.py` is absent
(`ls scripts/remote_cargo.py` → No such file), and repository policy forbids
running cargo locally outside the engine-preparation path. That is a tooling
gap for agents, not a gate input: `scripts/engine_certification/gate.py:271-299`
resolves and runs cargo itself (`cargo 1.100.0` is available at
`/mnt/rangehow/.cargo/bin/cargo`).

### 3.3 Can `engine_certify.py` pass now?

It can be **run**, after creating a fixture, and the known deterministic
failure is gone. It has **not** passed: no record exists, so the honest
answer to "can it pass" is "all known blockers are cleared, but the gate
must be rerun for HEAD before anyone may call it certified."

Gate inputs and prerequisites:

- `--fixture` is required (`scripts/engine_certification/gate.py:544-548`)
  and must contain `CONTROL` and `payload-segments/` (`:596-598`). No
  settled native authority exists on this host, so one must be created.
  An empty authority is sufficient: the load check seeds its own synthetic
  workload (`scripts/tofudb_load_test.py:60-80`, `LOAD_ARGS` at
  `gate.py:76`), and `tofu-db init` on a scratch path produced a valid
  authority that `tofu-db verify` accepted (`verdict=ok`, `missing_blocks=0`).
- `--work-root` must be on the fixture's filesystem (`gate.py:604-608`) and
  **outside the live checkout**: `tofudb_load_test` refuses a root inside a
  checkout that has `data/native-storage-connection.json`
  (`scripts/tofudb_load_test.py:128-136`).
- The gate takes 1-2 h (`docs/NATIVE_STORAGE_LIFECYCLE.md:935-936`).
  The 2026-11-25 rehearsal passed build, both isolated certifications,
  ff-native (227 passed), load (624 s) and the multi-engine rollback drill;
  only `cargo-lib` failed (`docs/runbooks/TOFUDB_CUTOVER.md:440-447`).

Concrete first run (does not touch live data; writes only the fixture,
work root, and a record on success):

```sh
cd /mnt/rangehow/github-recovery-2026-11/ToFu
mkdir -p /mnt/rangehow/tofu-engine-fixture-20261126
packages/tofu-db/target/release/tofu-db init \
  --data-dir /mnt/rangehow/tofu-engine-fixture-20261126/tofudb-authority
python3 scripts/engine_certify.py \
  --fixture /mnt/rangehow/tofu-engine-fixture-20261126/tofudb-authority \
  --work-root /mnt/rangehow/tofu-engine-certify-20261126 \
  --commit HEAD --note 'first live cutover certification'
```

If that `init` binary is considered too old, build HEAD's engine via the
gate's own `checkout_tasks.py build` first and use that binary for `init`;
the fixture is empty either way. Do not point `--work-root` at
`data/` or anywhere inside the checkout.

Expected residual risks (not known failures): the load/ff-native checks are
timing-sensitive but have a serial rerun; `previous_engines()` will drill the
stale `packages/tofu-db/target/release/tofu-db` as the "deployed" engine
(`gate.py:412-435`), whose source is `0e96a9e1…`, not HEAD's `1d6b23ac…`.
The 2026-11-25 rehearsal drilled previous engines successfully, but this
exact HEAD + binary pair is unverified.

## 4. Cutover checklist

Source of truth: `docs/runbooks/TOFUDB_CUTOVER.md`. "Owner" marks steps the
owner must execute or explicitly authorize; the rest can be run by an
operator/agent after the owner opens the maintenance window.

### P1 — certification record (runbook:22-46)

- Command: the P1 snippet in §3.1.
- Success: `record=packages/tofu-db/target/engine-certifications/<source>/<contract>`
  and a `binary=` line.
- Failure: stop; run `engine_certify.py` as in §3.3.
- Rollback: none (read-only).

### P2 — headroom (runbook:48-56)

```sh
stat -c 'source_bytes=%s' data/tofu.db
df -k --output=avail data | tail -1
```

- Success: available KiB ≥ 2.5 × `source_bytes`.
- Current: 7,798,177,792-byte source; 70,409,216,436 KiB available
  (≈ 9,341× source). Pass.
- Rollback: none.

### P3 — target absent or empty (runbook:58-65)

```sh
ls -A data/tofudb-authority 2>/dev/null || echo 'absent (ok)'
```

- Success: absent or empty. Current: absent.
- Rollback: none.

### P4 — no stale cutover state (runbook:67-77)

```sh
test ! -e data/.cutover_tofudb_status || cat data/.cutover_tofudb_status
test ! -e data/tofudb-import-checkpoint.json || echo 'resume checkpoint present'
```

- Success: neither exists. Current: neither exists.
- Rollback: none.

### 1. Quiesce writes (runbook:79-98) — OWNER

```sh
touch data/.tofu_guard_disabled
python3 serverctl.py stop          # interactive confirmation / UI approval
for i in $(seq 1 30); do ss -ltn | grep -q ':15000 ' || break; sleep 1; done
ss -ltn | grep ':15000 ' && echo 'PORT STILL BOUND'
ps -eo pid,args | grep -E '[s]erver\.py|[t]ofu-db serve' || echo 'no server process'
```

- Success: no `:15000` listener, no `server.py`, no `tofu-db serve`.
- Rollback: `rm -f data/.tofu_guard_disabled && python3 serverctl.py start`.
- Why owner: this takes the live instance down and interrupts running Turns.
- Current: the server is listening; `data/.server.lock` exists.

### 2. Settle checkpoint (runbook:100-141) — OWNER AUTHORIZATION

```sh
python3 scripts/tofudb_settle_source.py --db "$PWD/data/tofu.db"            # dry run
python3 scripts/tofudb_settle_source.py --db "$PWD/data/tofu.db" --execute
```

- Success: dry run prints `executed:false`; execute prints `ok:true` and
  `after` with `projectionCheckpoints`, `runningAttempts`,
  `runningConversationAttempts`, `runningTurns` all 0.
- Rollback: start the server on SQLite; the source is still authoritative.
- This is the one intentional live source write; `scripts/tofudb_settle_source.py:84-86`
  refuses while `.server.lock` exists, so step 1 must complete first.

### 3. Backup (runbook:143-164) — operator

The full command block is in the runbook. It copies `data/tofu.db` (plus WAL
and SHM), `sha256sum`s source and copy, and runs `PRAGMA integrity_check`.

- Success: equal SHA-256 and byte sizes; `integrity_check` prints `ok`.
- Rollback anchor: `$BK/tofu.db`; `$BK/env.before` restores `.env`.
- Current source: 7,798,177,792 bytes → plan for a ~7.8 GB copy (plus WAL).

### 4. Import (runbook:166-203) — operator

```sh
BIN='<binary from P1>'
INIT=$("$BIN" init --data-dir data/tofudb-authority)
UUID=$(printf '%s\n' "$INIT" | tr ' ' '\n' | sed -n 's/^authority_uuid=//p')
TOFU_DB_PAYLOAD_SEGMENT_CACHE_BYTES=4294967296 \
TOFU_DB_CHECKPOINT_MATERIALIZE_BATCH_BYTES=67108864 \
TOFU_MIGRATION_SKIP_ROW_VERIFY=1 \
.venv/bin/python3 -m lib.storage_authority_sql.migration.tofudb_migration_import \
  --source "$PWD/data/tofu.db" \
  --checkpoint "$PWD/data/tofudb-import-checkpoint.json" \
  --binary "$BIN" \
  --target "$PWD/data/tofudb-authority" \
  --owner-id 1 --tenant-id 1 \
  --authority-uuid "$UUID" | tee data/backups/cutover-$STAMP/import-result.json
```

- Success: `{"ok":true,"planId":"tofu-db.offline-import.v29",...}`, exit 0.
- Failure: retry once with the same command (checkpoint/target resume); a
  second failure goes to step 9. Keep the target and checkpoint as evidence.

### 5. Verify (runbook:205-285) — operator

- 5a `--rollback`: `rollbackSafe:true`, `sourceUntouched:true`,
  `incompleteDomains:[]`.
- 5b `"$BIN" verify --data-dir data/tofudb-authority`: `verdict=ok`,
  `missing_blocks=0`.
- 5c domain counts/digests: every line `ok`, `PROBLEMS: none`, exit 0.
- 5d key-table spot checks: native `conversation_headers` = 256,
  `generation_attempts` = 998 (values at the snapshot above; re-read them
  immediately before the import because the source is live until step 1).
- Any mismatch: **do not edit `.env`**; go to step 9.

### 6. Change `.env` (runbook:287-313) — OWNER

```sh
PYTHONPATH=$PWD .venv/bin/python3 - <<'PY'
from tofu_dotenv import update_dotenv_file
update_dotenv_file('.env', {'TOFU_PERSONAL_STORAGE_BACKEND': 'tofudb'})
PY
grep -n '^TOFU_PERSONAL_STORAGE_BACKEND=' .env
grep -n 'TOFU_STORAGE_MODE' .env && echo 'RETIRED KEY PRESENT — remove it'
```

- Success: exactly one `TOFU_PERSONAL_STORAGE_BACKEND=tofudb`, no
  `TOFU_STORAGE_MODE`.
- Rollback: `cp -p "$BK/env.before" .env`, stay on SQLite.
- Why owner: explicit task constraint; this is the selection flip.

### 7. Restart on the native authority (runbook:315-335) — OWNER

```sh
rm -f data/.tofu_guard_disabled
python3 serverctl.py restart
```

- Success: `/api/health` → 200; `data/native-storage-service.json` shows
  `"backend": "tofudb"`, `"state": "ready"`; the connection file names the
  native transport; the restart prints `TOFU_ENGINE_DECISION` selecting the
  P1 record (not a keep, not an override).
- Failure `UncertifiedEngineRefusedError`: do not override; go to step 9.
- Why owner: restart of the live instance.

### 8. Post-cutover verification (runbook:337-358) — operator + owner UI

```sh
curl -s http://127.0.0.1:15000/api/health
curl -s -o /dev/null -w '%{http_code}\n' 'http://127.0.0.1:15000/api/v4/conversations?limit=1'
```

- Success: health JSON, v4 conversations 200; owner opens a recent
  conversation, runs one search, sends one short Turn; no `StorageError` /
  `database_protocol_error` / `database_integrity` in
  `logs/server-console.log`.
- Before the next planned restart: `python3 scripts/tofudb_prestop_check.py --json`.

### 9. Rollback (runbook:360-384) — OWNER for `.env`/restart

- Before step 6: `python3 serverctl.py start` (SQLite).
- After step 6 / failed restart:

```sh
python3 serverctl.py stop
cp -p "$BK/env.before" .env
rm -f data/.tofu_guard_disabled
python3 serverctl.py start
curl -s -o /dev/null -w '%{http_code}\n' http://127.0.0.1:15000/api/health   # 200
```

- `data/tofu.db` is untouched (5a); `data/tofudb-authority` is retained as
  evidence. Delete neither.

## 5. Data volume and duration estimate

- Source at snapshot: 7,798,177,792 bytes (7.26 GiB), plus a 22 MB WAL.
  The runbook's P2 budget is 2.5 × source ≈ 19.5 GB free; the host has
  ~65.6 TiB free, so headroom is not a constraint.
- Certification: **1-2 h** (`docs/NATIVE_STORAGE_LIFECYCLE.md:935-936`),
  independent of the maintenance window because it uses a private checkout
  and a fixture.
- Backup: a 7.8 GB copy; with `cp --reflink=auto` on ext4 this is a full
  copy. At a conservative 50-200 MB/s that is roughly 40 s to 3 min of pure
  I/O; checksum and `integrity_check` add another full read.
- Import: **not measured at this size**. The runbook explicitly says the
  live-census import duration was not rehearsed
  (`docs/runbooks/TOFUDB_CUTOVER.md:447-450`). Do not promise a number.
  Measure it on a copy first: `VACUUM INTO` a snapshot, settle the copy,
  import it, and extrapolate; only then choose the maintenance window.
- The only measured gate component is the 2026-11-25 load check at 624 s on
  a production-shaped fixture; it is not the import.

## 6. Recommendation

1. Run the engine gate now (before any downtime) with the empty fixture and
   an external work root; expect 1-2 h and require a published record.
2. Re-run P1; only a `record=` + `binary=` result opens the cutover.
3. Pick a quiet window with no `pending`/`running` Turns (the current
   instance had 19 at 05:54Z and is growing). Stop the server (owner).
4. Rehearse the import on a `VACUUM INTO` copy to measure duration and to
   produce the exact expected counts; then run steps 2-5 on the live source
   inside the window.
5. Owner flips `.env` (step 6) and restarts (step 7) only after 5a-5d pass.
6. Update the runbook's "Still blocking certification" item 3
   (`docs/runbooks/TOFUDB_CUTOVER.md:401-406`) after the gate passes; it is
   stale as of commit `60349b4f`, but do not rewrite it before the gate
   actually publishes a record.

**Do not switch today.** The certification record is missing, the target
authority does not exist, and the instance is actively writing.
