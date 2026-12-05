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
