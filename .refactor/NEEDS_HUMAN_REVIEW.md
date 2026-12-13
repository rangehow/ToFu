# Items Requiring Human Review (Potential Dead Code / Ambiguous Contracts)

> Per Guardrail #1: Any suspected dead code that might be referenced dynamically, via serde/RPC/FFI, held as an RAII guard, or representing an unfinished/intended invariant MUST NOT be blindly deleted. Each item is audited and recorded here with file, line, evidence, and recommendation.

## Initial Candidates from Phase 1 `#[allow(dead_code)]` Census

*(To be updated with full static-reachability proofs during P0-03.)*

| Location | Symbol | Observation | Status |
|---|---|---|---|
| `packages/tofu-db/src/turn/projection_residency.rs:67` | `process_evictions()` | `pub(crate)` metric counter accessor; check whether observability metrics should expose it or delete if unused. | Pending P0-03 audit |
| `packages/tofu-db/src/turn/projection_residency.rs:167` | `ResidentProjections::forget_prefix()` | Doc comment states: "Drop any resident entries whose raw key starts with `prefix` (e.g., on conversation delete/purge so dead conversations never retain heap)." Currently `#[allow(dead_code)]` — may indicate an unwired cache-eviction call on delete/purge rather than dead code! | Pending P0-03 audit |
| `packages/tofu-media-studio/src/motion/cinema/budget.rs:38` | `MediaPricing::currency` | `#[derive(Deserialize)]` field loaded from pricing JSON; may be retained for schema parity/future multi-currency support. | Pending P0-03 audit |
| `packages/tofu-db/src/server_command_continuation.rs:10` | `Fallback(OwnedAdmittedRequest)` | Enum variant payload; check whether retained for ownership/drop semantics or future fallback wiring. | Pending P0-03 audit |
| `packages/tofu-core-rs/src/engine/tools/web_evidence.rs:49` | `SearchHit::verified` | Public field documented as preserving dossier source distinction; verify if read in formatting or tests. | Pending P0-03 audit |
| `packages/tofu-mcp/src/vendor.rs:1039` | `NpmCacheLock(std::fs::File)` | Legitimate RAII flock guard — field is intentionally held until `Drop` closes the descriptor. Do NOT delete. | Retain (RAII guard) |
| `packages/tofu-manager/build.rs:2`, `packages/tofu-project/build.rs:9` | `#[path = "..."] mod source_identity;` | Shared source-fingerprint module included by both `build.rs` and `src/`; subset of items used in `build.rs`. Do NOT delete. | Retain (shared `build.rs` module) |
| `packages/tofu-core-rs/tests/engine_storage_v2.rs:5`, `packages/tofu-front-rs/host/tests/support/strict_storage.rs:9` | Shared test-fixture modules | Integration test helpers shared across multiple `tests/*.rs` targets where each target compiles a subset. Do NOT delete. | Retain (shared test fixture) |
