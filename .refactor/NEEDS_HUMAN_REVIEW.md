# Items Requiring Human Review (Potential Dead Code / Ambiguous Contracts)

> Per Guardrail #1: Suspected dead code that may be referenced dynamically, via serde/RPC/FFI, held as an RAII guard, or representing an unwired contract/invariant MUST NOT be blindly deleted. Below is the complete static-reachability audit of all 18 baseline `#[allow(dead_code)]` / `#[allow(unused*)]` sites across the workspace (completed in P0-03).

## A. Items Retained & Flagged for Human Decision (Not Deleted)

| Location | Symbol | Audit Findings | Recommendation |
|---|---|---|---|
| `packages/tofu-db/src/turn/projection_residency.rs:167` | `ResidentProjections::forget_prefix()` | Unit-tested at line 547 (`forget_prefix_releases_purged_conversation_immediately`), but **0 production callers**. Doc comment states it exists to evict dead conversations on delete/purge so heap is not retained. | **High-value human review**: Wire into conversation delete/purge path or remove if LRU byte-budget eviction is considered sufficient. |
| `packages/tofu-db/src/turn/projection_residency.rs:67` | `process_evictions()` | `pub(crate)` atomic counter getter; asserted in unit test (line 536) with 0 production callers. | Wire into `tofu-db` health/metrics reporting or gate under `#[cfg(test)]`. |
| `packages/tofu-media-studio/src/motion/cinema/budget.rs:38` | `MediaPricing::currency` | `#[derive(Deserialize)]` field loaded from media pricing JSON fixtures (`"currency": "USD"`). Not currently read in cost math. | Confirm whether retained for future multi-currency validation or safe to remove from deserialized struct. |
| `packages/tofu-core-rs/src/engine/tools/web_evidence.rs:49` | `SearchHit::verified` | `pub` boolean set in `from_json_with_status` and asserted in unit tests (lines 1332, 1338), but not read by production formatting. | Confirm whether external callers or upcoming dossier formatting expect `hit.verified`, or narrow to `#[cfg(test)]`. |
| `packages/tofu-db/src/server_command_continuation.rs:10` | `OwnedCommandOutcome::Fallback(OwnedAdmittedRequest)` | Variant returns ownership of `OwnedAdmittedRequest` on fallback paths across `server_command_continuation.rs`, though the caller currently drops/ignores the inner value. | Confirm whether planned fallback dispatch will reuse the returned `OwnedAdmittedRequest` or whether the payload can be omitted. |

## B. Legitimate Structural Guards (Audited & Retained)

| Location | Symbol | Why Retained |
|---|---|---|
| `packages/tofu-mcp/src/vendor.rs:1039` | `NpmCacheLock(std::fs::File)` | RAII `flock(LOCK_EX)` guard — descriptor MUST stay open until `Drop`. |
| `packages/tofu-manager/build.rs:2` | `#[path = "src/source_identity.rs"] mod source_identity;` | Shared source-fingerprint module compiled by both `build.rs` and `lib.rs` (each compiles a subset). |
| `packages/tofu-project/build.rs:9` | `#[path = "src/landing_source_pin/source_identity.rs"] mod source_identity;` | Shared landing source-pin module compiled by both `build.rs` and `lib.rs`. |
| `packages/tofu-core-rs/tests/engine_storage_v2.rs:5` | `#[path = "../../tofu-storage-client/tests/fake_daemon/mod.rs"] mod fake_daemon;` | Shared integration test fixture module across crates. |
| `packages/tofu-front-rs/host/tests/support/strict_storage.rs:9` | `#![allow(dead_code)]` | Shared integration test harness compiled into multiple `tests/*.rs` targets. |
| `packages/tofu-front-rs/host/tests/native_routes.rs:38` | `struct RecordedCommand` | Test recorder fields inspected via `Debug` / assertions in `native_routes`. |
| `packages/tofu-server/tests/native_host.rs:711` | `fn _store_trait_object(...)` | Compile-time trait-object soundness anchor (`Arc<MemoryStore> -> Arc<dyn DurableStore>`). |
| `packages/tofu-core-utils/src/llm_sanitize/messages.rs:461` | `#[allow(clippy::unused_enumerate_index)]` | `_offset` is read inside `#[cfg(test)]` lines 463–466. |

## C. Provably Unreachable / Stale Sites Resolved in P0-03

| Location | Resolution |
|---|---|
| `packages/tofu-db/src/certification_matrix.rs:206` (`initialize_fault_fixture`) | Deleted (0 callers in prod or tests; all callers use `initialize_fault_fixture_with_key`). |
| `packages/tofu-manager/src/lockstatus.rs:381` (`listener_pids_procfs`) | Replaced `#[allow(dead_code)]` with `#[cfg(all(target_os = "linux", test))]` (only called in unit test line 507). |
| `packages/tofu-front-rs/host/src/routes/translate_agents_ext.rs:790-793,840` (`seq`, `created_at_ms`, `next_translate_seq`) | Deleted write-only private fields, dead sequence counter, and unused `AtomicU64`/`Ordering` imports. |
| `packages/tofu-front-rs/host/src/routes/fernet.rs:615` (`VaultError::BadInput`) | Removed unread `&'static str` tuple field (ignored with `_` at all 6 match sites) and dropped `#[allow(dead_code)]`. |
| `packages/tofu-front-rs/host/tests/native_routes_wave5.rs:66` (`seed_record`) | Removed stale `#[allow(dead_code)]` (actively called at lines 4758, 5145). |
