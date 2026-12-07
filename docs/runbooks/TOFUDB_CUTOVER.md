# SQLite to TofuDB cutover

[Storage authority](../STORAGE.md) owns backend selection. The lifecycle
manager starts the selected authority and applies changes through the existing
human-approved restart flow. Each backend owns separate durable data. Changing
the selection cannot transfer that data.

## Current migration status

The full SQLite-to-TofuDB importer was removed with the Python runtime. The
native storage tools can settle an offline SQLite snapshot and verify an
independent TofuDB authority. A production cutover still requires a complete
native import and cross-authority content verification. The database settings
backend switch does not perform a storage migration. Retain the
configured authority and the backups associated with it.

`bash cutover_tofudb.sh --status` reads an existing legacy receipt, if present.
The script rejects the former launch and internal run operations before
touching the lifecycle manager, data, or previous receipt.
The legacy migration planning and import-command operations return
`migration_import_unavailable` before replacing a checkpoint or progress file.

## Native verification on isolated copies

Use the authority-owned backup path to make the SQLite snapshot. Retain that
backup as the rollback anchor. Use a separate disposable copy for any
settlement, with no server or sidecar using the copy. The SQL authority CLI
reports pending Attempts and projection checkpoints on an absolute database
path. Its explicit execute mode settles interrupted work on the copy.

```bash
tofu sql-authority settle-source --db "$sqlite_test_copy" --json
tofu sql-authority settle-source --db "$sqlite_test_copy" --json --execute
```

Run the source admission check on the closed, checkpointed copy before any
transfer:

```bash
tofu sql-authority preflight-import-source --db "$sqlite_test_copy" --json
```

This read-only check reports the source authority UUID, file length and SHA-256,
schema version, and the native v29 plan's table/domain inventory. It requires the
current SQL authority schema and directs owners of recognized older schemas to
upgrade a disposable copy. It refuses unknown or missing tables, incompatible
table shapes, populated tables without a recognized plan disposition, unsettled
work and unmaterialized Turn projections. A nonempty WAL can contain committed
data absent from the main file and stops preflight. An empty WAL or stale SHM
does not participate in the file fingerprint and is left untouched. Eligibility
here covers the offline source only. Namespace and row mapping, target parity,
and migration approval remain separate requirements.

The native import target can bind a tenant to the admitted snapshot before any
operator reads or writes. Open the target's private `tofu-db migration-session`
with `--execute` and explicit tenant and owner IDs. Use the session's target
UUID in the request envelope and issue `migration.source.bind` with this payload:

| Field | Source |
| --- | --- |
| `sourceAuthorityUuid` | Preflight `authorityUuid` |
| `sourceSchemaVersion` | Preflight `schemaVersion` |
| `sourceSha256`, `sourceBytes` | Exact SQLite file fingerprint from preflight |
| `planId` | Preflight `legacyPlanId`, checked against the native plan ID |
| `planSha256` | Canonical digest from native `migration.plan.build` |

The target commits the receipt before accepting other requests. After an
interruption, rerun source preflight on the offline copy, rebuild the plan and
submit that same tuple before resuming any target operation. The exact tuple
replays the original receipt. A different snapshot or plan conflicts with the
receipt. Owners within the same target tenant share the binding. The receipt
establishes provenance for subsequent verification and contains no row coverage
or completion evidence.

For one point check in the v29 generic records domain, add both source record
selectors to preflight.

```bash
tofu sql-authority preflight-import-source --db "$sqlite_test_copy" \
  --record-namespace "$namespace" --record-key "$record_key" --json
```

The resulting `record` is the exact `migration.record.restore` payload. It
preserves the JSON string, version and timestamp under the same offline source
lease and fingerprint. Namespaces that require dedicated adapters are refused.
In particular, `model.continuation.v1` uses the dedicated continuation replay
operations and its owner-bound record key. The native
`migration.import.doc.continuation_restore_payload` transform supplies the
canonical projection expected by that adapter.
Use the explicit, verified target tenant and owner mapping, then compare the
whole record with `migration.record.get`. This point check covers one key.
The generic SQLite record table has no owner column. Owner-attributed
enumeration requires a separately verified source ownership mapping.
Namespace catalog and complete domain verification remain separate steps.

For one v29 conversation header, provide both the conversation ID and its
persisted SQLite owner ID.

```bash
tofu sql-authority preflight-import-source --db "$sqlite_test_copy" \
  --conversation-id "$conversation_id" --conversation-owner-id "$owner_id" --json
```

The `conversation` result contains the seven v29 source columns from the same
fingerprinted snapshot. Pass the row through the native
`migration.import.doc.conversation` transform before restoring it under the
matching explicit target owner. The native
`migration.import.doc.conversation_from_target` transform normalizes the
`conversation.get` result for comparison. This witness covers one header.
Turn history and independent catalog coverage require separate checks.

For one settled active Turn, use its Turn ID and persisted SQLite owner ID.

```bash
tofu sql-authority preflight-import-source --db "$sqlite_test_copy" \
  --turn-id "$turn_id" --turn-owner-id "$owner_id" --json
```

The `turn` result carries the raw stored projection and settlement JSON,
ordinals, clocks, and the persisted model-context display offset. Pass it
through `migration.import.doc.turn` to decode the storage projection. Verify
the document's owner against the target session before removing the source
`user_id` field for `migration.turn.restore`. Compare with
`migration.turn.get` under the same session scope. The target requires the
conversation header and any referenced terminal Attempt to be restored first.
This check covers the selected Turn. Attempt and event catalogs, archived
Turns, and wide-payload transfer require independent verification.

For a closed, independent TofuDB authority, the native verifier checks the
control and WAL state plus reachable stored data.

```bash
tofu db verify --data-dir "$tofudb_test_copy"
```

These checks cover each individual store. Completion of a future import
requires matching source identity, target authority identity, and independently
verified counts and content digests across the migrated domains before the
manager selects the target. A failed or interrupted migration must preserve the
original authority and its backup.
