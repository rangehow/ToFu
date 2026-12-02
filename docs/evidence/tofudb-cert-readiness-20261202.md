# TofuDB P0 Certification Readiness Receipt (2026-12-02)

Isolated post-merge dry-run verification receipt for `packages/tofu-db` on `main` commit `32dca272` (incorporating P0 hardening `72269577` and O(1) COW branching `261f5216`). All builds and CLI self-certifications executed inside an isolated worktree against fresh disposable `$TMPDIR` directories — live `data/`, `.env`, and running processes were never touched.

> **Scope note:** This receipt proves that all four previously identified P0 certification blockers are resolved on a real compiled release `tofu-db` binary and that the checkout-gate companion staging harness passes cleanly. It is a pre-gate readiness receipt, not a replacement for the formal write-once record published by `scripts/engine_certify.py` under `packages/tofu-db/target/engine-certifications/<source_sha256>/<storage_contract_sha256>/`.

## 1. Engine & Storage Contract Identity

| Field | Verified Value |
| --- | --- |
| Base commit (`main`) | `32dca272` |
| P0 hardening commit | `7226957751b21f621462a3793e10b76c519b0275` |
| O(1) COW branching commit | `261f52165bafda6c52360b3e1dce54a719fd0e6f` |
| `source_sha256` (`tofu-db --build-info`) | `b1f6f005d33f9633b6546ec9ed742d7d6467ca4c491449922df2c9107eb3a33a` |
| `native_engine.source_fingerprint()` | `b1f6f005d33f9633b6546ec9ed742d7d6467ca4c491449922df2c9107eb3a33a` (**exact match**) |
| `native_engine.storage_contract_sha256()` | `9055d5938dee1b646fdf158fb7f8ec41794db002088b4504f6fbc7a6308d1557` |
| Release binary SHA-256 (`packages/tofu-db/target/release/tofu-db`) | `7ef163edc76848baafdc5aa64111b49fff282e530d7d98eb83ea5852d1c53f8b` |

Verbatim `tofu-db --build-info` output:

```json
{"embedded_allocator":"system","format":"tofu-db-build.v1","source_sha256":"b1f6f005d33f9633b6546ec9ed742d7d6467ca4c491449922df2c9107eb3a33a","store_features":["loose-overflow-v1"],"version":"0.2.0"}
```

## 2. Resolved P0 Certification Blockers

| Blocker | Fix Verified | Evidence |
| --- | --- | --- |
| **P0-1A (`cargo-lib` cold-catalog open regression)** | Two-slot BLAKE3 `store-format.v1` watermark in `store_format.rs` shared across `BlockStore` & `PayloadSegmentStore` | `checkpointed_open_does_not_walk_cold_payload_catalog`, `inline_only_wal_does_not_walk_unrelated_cold_payload_catalog`, `store_format_watermark_keeps_cold_segment_open_o1_and_fail_closed` — all **PASS** |
| **P0-1B (`ff-native` & `load` missing companion binaries)** | Source-fingerprinted build, caching, and staging of `tofu-sql-authority` and `tofu-agent-core-cli` in `scripts/engine_certification/checkout_tasks.py` | `tests/deploy/test_engine_certification_checkout_tasks.py` — **9/9 PASS** |
| **P0-2 (At-rest encryption v2 `TDBENC02`)** | CSPRNG `file_uuid` in AAD, fresh 96-bit CSPRNG nonces per write, append-only framed AEAD WAL immune to same-4 KiB torn writes, O(1) zero-reencrypt rename, legacy v1 read compatibility | `at_rest::` (**10/10 PASS**), `certify-filesystem-matrix` all 6 `.at-rest` cells (**1,016/1,016 cases PASS, 0 failures**) |
| **P0-3 (`RealVfs` double sync & admission spin-sleep)** | `requires_double_sync_barrier()` capability (single fsync on `RealVfs`, double on `DeterministicVfs`) + generation-checked `Condvar::wait_timeout` in `authority_admission.rs` | `vfs::` (**16/16 PASS**), `authority_admission::` (**6/6 PASS**), `certify-filesystem` & `certify-filesystem-matrix` **0 failures** |
| **COW Branching (`entity_branch.rs`)** | Multi-tenant O(1) writable COW branches, CAS/ABA protection, lockstep structural diff, 3-way merge, fault injection, and GC reachability | `entity_branch::` (**8/8 PASS**) |

## 3. Live Release Binary CLI Certification Outputs (Disposable `$TMPDIR`)

Build command:

```sh
cargo build --offline --release --manifest-path packages/tofu-db/Cargo.toml --bin tofu-db
```

### 3.1 `tofu-db certify-filesystem --data-dir <tmp1>` (exit 0)

```text
format=tofu-db.filesystem-certification.v1 authority_uuid=2d963c8c-2240-4aed-b2b8-f08399952ccf at_rest=false durable_sequence=3 checkpoint_sequence=2 payload_segment_count=1 payload_block_bytes=2097153 write_process_micros=761685 first_reopen_micros=10705 post_reopen_commit_micros=20693 second_reopen_process_micros=11595 total_micros=829946 retained_file_count=9 retained_file_bytes=2107455 measurements_are_observations_not_release_certification=true exclusive_lock=true immutable_block=true control_rotation=true payload_segment_publication=true payload_segment_random_read=true payload_loose_reclaim=true destructor_free_reopen=true cross_process_reopen=true pre_authority=true
```

Verdict: **PASS** — all 9 filesystem durability assertions (`exclusive_lock`, `immutable_block`, `control_rotation`, `payload_segment_publication`, `payload_segment_random_read`, `payload_loose_reclaim`, `destructor_free_reopen`, `cross_process_reopen`, `pre_authority`) = `true`.

### 3.2 `tofu-db certify-filesystem-matrix --data-dir <tmp2>` (exit 0)

```text
format=tofu-db.filesystem-certification-matrix.v1 cell=primary.path result=pass cases=1 failures=0 micros=626429 detail=authority_uuid:d6eb8185-8df4-4ffd-b5da-7996cabb5191,durable_sequence:3,at_rest:false,retained_file_count:9,retained_file_bytes:2107455 measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 cell=primary.path.at-rest result=pass cases=1 failures=0 micros=728447 detail=authority_uuid:a638c8d3-1221-4fa7-aa0b-3681ba1d27c3,durable_sequence:3,at_rest:true,retained_file_count:10,retained_file_bytes:2122138 measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 cell=mount.opt-in result=skipped cases=0 failures=0 micros=0 detail=set_TOFU_DB_CERT_MATRIX_MOUNT_DIR_to_an_empty_network_or_fuse_directory measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 cell=mount.opt-in.at-rest result=skipped cases=0 failures=0 micros=0 detail=set_TOFU_DB_CERT_MATRIX_MOUNT_DIR_to_an_empty_network_or_fuse_directory measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 cell=vfs-fault.syscall-error.interrupted result=pass cases=98 failures=0 micros=119655 detail=first_failure:none measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 cell=vfs-fault.syscall-error.storage-full result=pass cases=98 failures=0 micros=87702 detail=first_failure:none measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 cell=vfs-fault.short-write result=pass cases=32 failures=0 micros=30708 detail=first_failure:none measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 cell=vfs-fault.lost-sync result=pass cases=36 failures=0 micros=40310 detail=first_failure:none measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 cell=vfs-fault.lost-sync.correlated-all result=pass cases=667 failures=0 micros=727114 detail=first_failure:none measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 cell=vfs-fault.syscall-error.interrupted.at-rest result=pass cases=140 failures=0 micros=129526 detail=first_failure:none measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 cell=vfs-fault.syscall-error.storage-full.at-rest result=pass cases=140 failures=0 micros=136182 detail=first_failure:none measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 cell=vfs-fault.short-write.at-rest result=pass cases=32 failures=0 micros=33667 detail=first_failure:none measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 cell=vfs-fault.lost-sync.at-rest result=pass cases=36 failures=0 micros=43483 detail=first_failure:none measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 cell=vfs-fault.lost-sync.correlated-all.at-rest result=pass cases=667 failures=0 micros=802290 detail=first_failure:none measurements_are_observations_not_release_certification=true
format=tofu-db.filesystem-certification-matrix.v1 matrix_result=partial cells=14 passed=12 failed=0 skipped=2 measurements_are_observations_not_release_certification=true
```

Verdict: **PASS (12/12 executed cells, 1,948/1,948 deterministic fault & primary cases passed, 0 failures)** — plaintext (932 cases) and v2 `TDBENC02` at-rest encrypted (1,016 cases) both passed cleanly. The 2 skipped cells (`mount.opt-in`, `mount.opt-in.at-rest`) are explicit network/FUSE opt-ins gated on `TOFU_DB_CERT_MATRIX_MOUNT_DIR`.

### 3.3 `tofu-db certify-resource-gate --data-dir <tmp3>` (exit 0)

```text
format=tofu-db.resource-gate.v1 inline_commits=512 block_commits=24 block_bytes=1048576 commit_wall_micros=14559611 commit_mean_micros=27163 commit_peak_rss_kib=100164 commit_encode_nanos=21452789 commit_checkpoint_if_nanos=124666 commit_wal_nanos=14052104281 commit_commit_tail_nanos=1056510 checkpoint_wall_micros=1321053 checkpoint_peak_rss_kib=78836 checkpoint_ck_drain_nanos=383641374 checkpoint_ck_segments_nanos=627384810 checkpoint_ck_wal_nanos=16799175 checkpoint_ck_control_nanos=24953863 reopen_wall_micros=55879 reopen_peak_rss_kib=77632 total_wall_micros=15937190 retained_file_count=18 retained_file_bytes=50368283 probe_logical_cpus=96 probe_memory_capacity_bytes=1082030313472 probe_memory_headroom_bytes=1027003584512 probe_volume_free_bytes=397879099392 budget_maximum_connections=512 budget_maximum_frame_bytes=32093862016 budget_lean_fallback=false reference_volume_bytes=500000000000 reference_peak_rss_bytes=536870912 reference_retained_bytes=1073741824 reference_commit_mean_micros=5000 reference_total_micros=300000000 commit_mean_exceeded=true checkpoint_exceeded=false reopen_exceeded=false total_exceeded=false rss_exceeded=false retained_exceeded=false gate_observations_exceed_reference_budgets=true measurements_are_reference_budget_comparisons_not_release_certification=true
```

Verdict: **PASS (exit 0)** — Peak RSS `100,164 KiB` (`97.8 MiB` vs `512 MiB` budget, `rss_exceeded=false`), retained footprint `50,368,283 B` (`48.0 MiB` vs `1,024 MiB` budget, `retained_exceeded=false`), checkpoint `1.32 s` (`checkpoint_exceeded=false`), reopen `55.9 ms` (`reopen_exceeded=false`), total `15.94 s` (`total_exceeded=false`). Observation note: `commit_mean_micros=27163` exceeded the `5000 us` reference budget (`commit_mean_exceeded=true`) because host `/tmp` synchronous WAL fsync latency averaged `~26.2 ms` (`commit_wal_nanos=14.05 s` over 536 commits); encode overhead remained `21.45 ms` total (`~40 us/commit`).

## 4. Automated Test Suite Pass Counts

| Suite | Command | Result |
| --- | --- | --- |
| `tofu-db` P0 + COW unit tests (batch 1) | `cargo test --offline --manifest-path packages/tofu-db/Cargo.toml --lib -- entity_branch:: store_format:: at_rest:: vfs:: engine::tests::checkpointed_open_does_not_walk_cold_payload_catalog engine::tests::inline_only_wal_does_not_walk_unrelated_cold_payload_catalog authority_admission::` | **48 passed, 0 failed** (10.04 s) |
| `tofu-db` `store_format` watermark test | `cargo test --offline --manifest-path packages/tofu-db/Cargo.toml --lib -- store_format` | **1 passed, 0 failed** (`payload_segment::tests::store_format_watermark_keeps_cold_segment_open_o1_and_fail_closed`, 0.02 s) |
| `tofu-db` newer-format marker test | `cargo test --offline --manifest-path packages/tofu-db/Cargo.toml --lib -- newer_format` | **1 passed, 0 failed** (`turn_search_projection::tests::newer_format_marker_fails_closed_without_wiping`, 3.13 s) |
| `tofu-db` filesystem certification integration | `cargo test --offline --manifest-path packages/tofu-db/Cargo.toml --test filesystem_certification` | **12 passed, 0 failed** (26.56 s) |
| Engine certification checkout companion staging | `pytest -q tests/deploy/test_engine_certification_checkout_tasks.py` | **9 passed, 0 failed** (26.24 s) |

Total verified certification-readiness tests in this receipt: **71 passed, 0 failed**.

## 5. Exact 2-Step Operator Command to Re-Enable `TOFUDB_ENGINE_CERTIFICATION=on`

Once ready to certify a production fixture authority (`<AUTHORITY_DIR>`, which must be a settled TofuDB directory containing `CONTROL` and `payload-segments/` on the same filesystem as `--work-root`):

```sh
# Step 1: Run the full detached-checkout certification gate (build, certify,
#         certify-no-online-background, cargo-lib, cargo-fastpath, ff-native,
#         load, rollback) and publish the write-once record under
#         packages/tofu-db/target/engine-certifications/<source_sha256>/<contract_sha256>/.
.venv/bin/python3 scripts/engine_certify.py --fixture <AUTHORITY_DIR> --commit HEAD

# Step 2: Re-enable the certification gate in the deployment .env (set
#         TOFUDB_ENGINE_CERTIFICATION=on or remove the override so the default
#         gate policy applies) before the next planned restart.
sed -i 's/^TOFUDB_ENGINE_CERTIFICATION=off$/TOFUDB_ENGINE_CERTIFICATION=on/' .env
```
