# Tofu-DB recency directory (sidebar cardinality path)

**Status:** IMPLEMENTED 2026-09-19 · **Context:** finding S3 in
`STORAGE_PERFORMANCE_CHARTER.md` — `conversation.list` (updated-desc) is the
last workload family that loses to the SQLite sidecar (0.55×/0.45×).

## Problem (quantified on this checkout)

For owners with ≤1,000 live conversations, `conversation.list`
(updated-desc) serves every sidebar page by reading **all** live headers
(several KB of JSON each) and sorting them in memory — 3.97 ms at the
suite's ~250-conversation authority vs SQLite's indexed `LIMIT 50` at
1.60 ms. The read-all+sort exists as a deliberate defense against
updated-index OCC tombstone churn (every turn append rekeys the index).
Sidebar cost therefore follows live cardinality, not page size, and every
turn append makes the next sidebar page slower.

## Decision

One **recency directory** per owner: a single derived document holding the
newest 128 `(updated_at_ms, conversation_id)` entries, sorted exactly like
the legacy comparator (`updated_at` desc, `id` desc), maintained **in the
same transaction** as every recency-affecting mutation.

* **Coverage-gated read path.** `conversation.list` uses the directory only
  when the request is updated-descending, carries no non-timestamp filters
  (`ids` / `project_path` / `title_contains`), the directory state is
  `Complete`, its recorded live count equals the count key, and at least
  one of three coverage conditions holds: (a) `entries.len() == live_count`
  (the directory holds every live conversation for the owner, including
  `live_count == 0`), (b) the directory is non-empty and its oldest entry
  is strictly excluded by the requested `updated_at_gte` (`> oldest`) or
  `updated_at_gt` (`>= oldest`), or (c) no timestamp filter is set and
  `limit ≤ entries.len()`. Matching headers are point-hydrated in
  descending order until `limit` emitted rows are reached or the lower
  `updated_at` bound is passed; every hydrated header's `updated_at` and
  `id` must equal the directory's claim, and any `created_at_lt` bound is
  applied after hydration — any disagreement returns the exact answer from
  the stable-catalog selection (`STORAGE_TOFUDB.md`, "Stable recency
  selection"). The directory is a derived index, never an authority.
* **Bounded inline value.** Entries are `(u64 timestamp)(u8 len)(id bytes)`
  ≈24 B each; 128 entries + 15 B header ≈ 3.1 KB — under the 8 KiB entity
  inline bound, so maintenance rides the write overlay's per-commit delta
  like any other mutation (WAL/append grows from ≈6.1 KiB to ≈9 KiB, still
  ≥5× under the legacy ≈48 KiB).
* **Maintenance funnels, not call sites.** Upserts hook `store_header`
  (every header write: turn settlement, settings, relink, clone parent,
  create) and `restore`; removals hook `delete`/`purge`. All four funnels
  already maintain the count key and the updated index in the same
  transaction, so the directory cannot drift from the paths that matter.
* **Lazy bounded backfill.** State machine `Absent → Backfilling(cursor) →
  Complete` (mirroring the activity-candidate index): the first
  recency-affecting write on an old authority starts a backfill that
  ingests the document namespace in key order, ≤64 rows per commit, never
  in the foreground read path. Until `Complete`, lists take the legacy
  path at all times.
* **Eviction keeps recency.** An upsert re-sorts and truncates at 128; a
  conversation jumping from beyond the tail enters at its sorted position.
  Owners above 128 live conversations keep exact behavior for deep pages
  through the fallback.

## Parallel preparation (2026-09-30)

Problem: preparing the full shared directory value on each snapshot makes
independent conversation writes conflict on one physical index record.
Decision: preparation retains bounded, typed upsert/remove mutations. After
business OCC validation, the exclusive commit stage applies them to the current
directory, in the same WAL transaction as their headers. Reading the index
inside a prepared transaction first applies its pending updates on that snapshot;
the resulting index read witnesses still conflict if another writer changes it.
Creation also defers the owner count and activity-candidate effects. Counts and
activity-index reads flush pending effects against their original snapshot;
commit applies all creation metadata before recency backfill, so independent
creates do not conflict on a shared count and multi-create batches stay exact.
The claim/header/count/activity/directory changes remain one atomic transaction.
Private blob headers publish only after business validation and before index
backfill can read them, under the same exclusive commit hold. Mutation buffers
share the transaction memory budget and drop on cancellation or conflict.

Alternatives rejected: ignoring the directory version loses independent updates;
asynchronous index maintenance weakens same-transaction visibility. Tests cover
concurrent disjoint headers, same-header conflicts, read-your-writes predicates,
and old-or-new header/index recovery at every injected commit I/O fault.

## Catalog pages (2026-10-29)

Problem: the sidebar's `catalog_page` form of `conversation.list` never used
the directory. Owners with at most 1,000 conversations read and sorted every
header for each page, including the storage warm-up's `limit: 1` probe; larger
owners scanned the tombstone-bearing updated index. Production logs between
2026-10-28 03:47 and 2026-10-29 07:08 recorded 261 such calls slower than 2 s
(median 4.6 s, maximum 30.8 s), driven by the 300 s warm-up and page loads.

Decision: unfolded catalog pages whose rows lie inside the directory window
use the same coverage gates as lists, hydrate only their own rows and check
each row's `updated_at` and identity. `total_count` is the gated live count. A
cursor page is resolved by binary search over the directory order; when the
directory is truncated, every conversation outside it is older than all of its
entries, so a cursor that some entry follows determines `has_more` exactly. A
cursor beyond the last entry of a truncated directory, a page extending past the
window, a folder filter or any gate disagreement uses the folder-membership or
stable-catalog selection (`STORAGE_TOFUDB.md`, "Stable recency selection"; see
"Folder membership index" below), which since 2026-11-06 never reads the
updated index at any owner size.

Restore now increments the owner count before its header funnel maintains the
directory. Previously the directory recorded the pre-restore count, so every
directory read fell back to the legacy plan until the next recency write.

Alternatives rejected: folder-filtered pages once needed every header to count
matches, so they kept the legacy plan rather than gaining another index (see
"Folder membership index" below); caching rendered pages in the application
adds a second invalidation owner.

Verification: `catalog_pages_inside_the_directory_window_match_the_legacy_catalog`
compares every cursor (existing and synthetic, including equal-timestamp ties),
limit and settings projection byte for byte with the legacy plan across bump,
delete and restore; `catalog_pages_beyond_a_truncated_directory_fall_back_exactly`
covers a 135-conversation owner and count drift;
`directory_catalog_page_reads_only_its_own_headers` fails if a page reads every
header. The ignored `catalog_page_cold_read_measurement` uses 1,000
conversations, limit 50 and disabled engine hot caches on a fresh debug-build
authority (operating-system file caches were not dropped): five-run medians
drop from 71.4 to 10.8 ms on local XFS and from 69.7 to 10.6 ms on DolphinFS.
These are component timings, not production sidebar or warm-up latency.

## Byte-bounded catalog pages (2026-12-10)

Problem: a catalog page was bounded by row limit only. Once an owner's
projected headers outgrew the 8 MiB legacy document budget, the whole page
was refused (`conversation catalog response exceeds 8 MiB`), so history
growth alone broke every list caller — including coordinator
delegation paths that only needed the newest rows.

Decision: `encode_catalog_page` admits the newest whole rows that fit
`MAX_LEGACY_DOCUMENT_BYTES` and reports `has_more` when bytes truncated the
page, so callers continue from the last returned row's cursor (the
`queueBackgroundPages` page contract in `contracts/tofudb_ir_v1.json`). A
single row that cannot fit an otherwise empty page is still refused. The
coordinator `list_conversations` tool pages this catalog with a
`projectPath`-only settings projection instead of one full-settings list.
Plain (non-catalog) lists keep their fail-closed byte-budget semantics: they
have no `has_more` signal, so silently shortening them would hide rows.

Alternatives rejected: raising the budget moves the same wall; truncating
inside a row breaks the whole-row page contract.

Verification: `catalog_page_shrinks_to_the_byte_budget_and_reports_more`,
`catalog_page_refuses_only_a_single_oversized_row`, and the coordinator
tool's `list_conversations_tests`.

## Timestamp-bounded and full-owner lists (2026-12-17)

Problem: `conversation.list` callers that query recent activity windows with
large limits (such as `GET /api/v4/router/office/payroll`, `daily_report`, and
`oauth_accounts/usage`, passing `updated_at_gte`, `created_at_lt`,
`order_by: "updated_at_desc"`, and `limit: 10_000`) failed the original
`try_directory_list_encoded` gates even when every matching conversation sat
inside the 128-entry directory, forcing a full-history
`scan_complete_candidates` scan against cold caches (2,721 ms cold vs 9 ms
warm on `office/payroll`).

Decision: keep the existing 128-entry directory unchanged and relax
`try_directory_list_encoded` strictly within the monotonic invariant using
`i128` comparisons (exact across signed `i64` bounds and unsigned `u64`
timestamps). When `order` is `UpdatedDescending` and all non-timestamp filters
are absent (checked via exhaustive `ListRequest` destructuring), serve from
the directory whenever `covered_entries` succeeds and either
`entries.len() == live_count` (full owner coverage, including empty
`Complete` owners), the oldest entry strictly fails the `updated_at_gte` /
`updated_at_gt` lower bound (`gte > oldest` or `gt >= oldest`, so no evicted
row can match even when `limit > 128`), or the request is unfiltered with
`limit ≤ entries.len()`. Equal-timestamp boundaries (`updated_at_gte ==
oldest` or `updated_at_gt < oldest` on a truncated directory) and any stale
`updated_at`, mismatched `id`, missing header, or malformed `created_at` fall
back to `newest_list_encoded`.

Alternatives rejected: raising `MAX_RECENCY_DIRECTORY_ENTRIES` or adding a
separate timestamp-window index adds write amplification, tuning knobs, and a
new consistency surface without fixing the exact coverage check.

Verification: five unit specs in `conversation_header::recency::tests` cover
strictly bounded truncated directories with `limit = 10_000` and
`created_at_lt` (including `limit` applied after `created_at_lt`), strict
`gte == oldest` fallback vs `gt == oldest` hit across tied timestamps,
full-owner and empty `Complete` owners up to 128 rows, non-timestamp filter
and `IdAscending` fallbacks, and stale directory timestamp fallback.

## Folder membership index (2026-12-19)

Problem: `GET /api/v4/conversations?folderId=…` (the folder view) bypassed both
the recency directory and the activity candidates and read every live header to
count folder matches. On a multi-thousand-conversation FUSE owner, audit or
online-GC I/O made that scan exceed the 5 s request deadline; the socket
timeout surfaced as `storage.v2 authority is unavailable`, the front host
stamped `storage.unavailable_since`, and the browser showed the storage outage
banner while the authority was healthy.

Decision: maintain an additive owner-scoped folder-membership index keyed by
conversation ID. Each live row encodes an explicit optional `folderId`
(`TDBFR001` magic, length-prefixed UTF-8, empty = unfiled). The same header
write funnels maintain it: create/restore write the row, folder-changing
settings/turn-default merges rewrite it only when the folder actually changed,
and delete/restore range snapshots retire and restore its exact key. Ordinary
turn timestamp writes do not touch it. Existing authorities get a bounded lazy
backfill over the conversation document catalog (64 rows per header write),
with a resumable cursor and completeness marker; no startup scan, new worker or
background RPC is added.

Folder catalog pages join this index with the compact activity-candidate index
in conversation-ID order under one transaction. The owner count, equal key
streams, candidate key identity and totals must agree; only selected headers
are hydrated and each must still carry the indexed `folderId`, `id`,
`created_at` and `updated_at`, otherwise the exact document plan answers. An
absent or still-building folder index (including an authority rolled back to
an older binary that did not maintain it) falls back to the document plan.

Alternatives rejected: a folder-filtered header scan keeps latency proportional
to total owner history; caching rendered folder pages adds a second invalidation
owner; rekeying a folder-sorted index on every turn adds write amplification
the compact candidate join avoids.

Verification: `folder_catalog_page_uses_membership_index_and_falls_back_on_disagreement`,
`folder_index_backfills_lazily_and_tracks_moves_delete_and_restore`,
`catalog_page_exclude_workers_matches_exact_plan_across_directory_candidate_and_folder_paths`,
and the existing semantic `conversation.list` folder-page differential cover
the exact projection, stale-row fallback, lazy backfill, folder moves,
delete/restore and index/build state transitions.

## Delegated worker exclusion on catalog pages (2026-12-26)

Problem: hundreds of delegated `worker-*` conversations updated in a single day
filled the 128-entry recency directory and 50/500-row sidebar catalog pages,
pushing human conversations out of the sidebar (`GET /api/v4/conversations?meta=1`
and `/api/v4/bootstrap`) even though Coordinator groups already paginate worker
inventories via their own project endpoint.

Decision: `conversation.list` (`catalog_page: true`) accepts an optional
`exclude_workers: true` boolean on both TofuDB and SQL authority (wired from
`excludeWorkers=1` on `GET /api/v4/conversations`). Small owners whose recency
directory holds every live conversation filter `!id.starts_with(b"worker-")`
in memory; truncated directories fall through to the compact activity-candidate
and folder-membership indexes, which skip `worker-*` IDs without hydrating
worker headers and report the exact non-worker `total_count` and cursor page.
`document_catalog_page` and SQL (`substr(id, 1, 7) != 'worker-'`) enforce the
exact same predicate.

Alternatives rejected: maintaining a second recency directory for non-workers
adds per-commit write amplification when the compact candidate scan already
avoids header hydration; filtering only in the browser still lets worker bursts
exhaust the 50/500-row HTTP page before any human conversation is returned.

## Invariants (certification surface)

1. A list served from the directory is byte-identical to the legacy
   answer for the same request, or it is not served at all (fallback).
2. Directory maintenance commits atomically with the mutation it indexes;
   a crash exposes old-or-new for both, never a half-maintained directory.
3. Backfill is resumable, bounded per commit, and idempotent; it never
   blocks or fails a foreground write.
4. The fallback detects count drift, state regressions, malformed values,
   and per-page timestamp disagreement without operator action.

## Alternatives considered and rejected

* **Reverse-scan the updated index.** Still reads one stored envelope per
  row to hydrate the page, pays the tombstone churn the read-all+sort
  defends against, and the entity scan is forward-only.
* **Per-turn namespace consolidation** (charter alternative (b) for the
  write path). A physical-schema migration of every conversation domain;
  orthogonal, and no longer blocks this fix now that the overlay makes
  per-commit extra writes cheap.
* **Segmented overflow directory.** Covers pages beyond 128 without the
  fallback, at the cost of a segment chain and its consistency surface.
  Deep pages are a cold path; the exact legacy fallback covers them.

## Measured (2026-09-19, this checkout)

`scripts/ --scale small --retry-backpressure`,
`TOFU_DB_WRITE_OVERLAY=1`, same binary on both volume classes. Reports:
`data/benchmarks/` (+ local twin).

| workload | before (read-all+sort) | after (directory) | SQLite sidecar |
|---|---|---|---|
| sidebar_list_page p50/p99 | 2.35–2.42 / 3.3–4.4 ms | **0.72–0.73 / ~1.0 ms** | 1.27 ms |
| sidebar_with_history p50/p99 | 3.97–4.07 / 5.9–7.3 ms | **0.75–0.76 / 1.2–1.9 ms** | 1.60 ms |
| turn_append_burst p50 (hook cost) | 0.58 local / 0.77 FUSE | 0.60 local / 0.84 FUSE | — |

The sidebar family moved from 0.55×/0.45× against the sidecar to **1.7×/2.1×
faster**, identical on FUSE and local volumes; the per-append maintenance
cost stays inside noise (≤0.07 ms on FUSE). Certification: 7 recency tests
(codec, caps, multi-batch backfill, mutation-script equivalence, count-drift
and deep-owner fallbacks, purge/recreate), the full lib matrix green except
one unrelated in-flight engine-adoption test owned by a concurrent worker,
and the native differential gate 178/178 with the overlay both off and on.
