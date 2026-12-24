# Conversation header subtree ownership

- `recency.rs` owns the per-owner recency directory (derived sidebar index;
  `docs/TOFUDB_RECENCY_DIRECTORY.md`): head-128 newest entries, same-transaction
  maintenance through the `store_header`/create/delete/restore funnels, bounded
  lazy backfill, and every coverage gate falling back to the legacy
  read-all+sort path. Prepared writes retain logical index mutations; index reads
  flush them against the snapshot, commit applies them after business validation.
  Creation count/activity mutations share this deferred queue; counts and
  activity-index reads flush it on the original snapshot. All creation metadata
  applies before recency backfill, including multi-create transactions.
  Unfolded catalog pages inside the window share the same gates through
  `covered_entries`; funnels update the owner count before maintaining the
  directory. Verify with `cargo test --lib recency`.
- `migration.rs` imports source logical header state. It also exposes the same
  transaction-local insert-or-match operation for trash staging.
- `trash_migration.rs` owns one pending capsule per owner, its durable seal,
  pinned-source inspection and the daemon readiness fence. Range pins capture
  committed roots; never combine pending header writes and pin extraction and
  assume those writes are in the capsule.
- Shared header/index helpers remain in `../conversation_header.rs`. The
  additive folder-membership index (`conversation_folder_memberships_v1`) and
  its lazy bounded backfill live there too; folder catalog pages join it with
  activity candidates and validate every selected header. Turn and frozen-page
  modules own their codecs, physical catalogs and range definitions.
- Start verification with `cargo test --locked --offline -p tofu-db --lib
  trash_migration` and `cargo test --locked --offline -p tofu-db --lib recency`;
  neighboring tests are header migration, Turn migration, frozen transcripts,
  and the process-level suites in `packages/tofu-db/tests/`.
