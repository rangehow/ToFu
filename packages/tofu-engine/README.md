# `tofu-engine`

**Standalone, pure-Rust (`#![forbid(unsafe_code)]`) embedded transactional storage engine** designed for agentic workloads, multi-tenant branching, crash-safe at-rest encryption, and deterministic simulation testing.

## Highlights

- **100% Pure Rust & Standalone**: Zero C SQLite, zero `unsafe`, own Cargo `[workspace]`, dual-licensed `MIT OR Apache-2.0`.
- **Content-Addressed Copy-on-Write B+Tree (`B = 32`)**: Front-coded sorted keys, tombstone-free COW deletion with full rebalancing, **O(1)-subtree-skipping structural diff**, and **3-way structural merge** (`AbortOnConflict`, `SourceWins`, `DestinationWins`).
- **O(1) Writable Multi-Tenant Branching**: Every API takes an explicit `Scope { tenant_id, owner_id }`. Forking a branch clones a single 32-byte `BlockId`.
- **Lock-Free MVCC Reads & OCC Transactions**: `ReadSnapshot` never blocks writers (automatic GC root pinning on drop); `WriteTx` provides read-your-writes + point/prefix/range phantom witness validation + optional strict generation CAS.
- **Crash-Safe, Nonce-Reuse-Free AES-256-GCM Encryption**: Every block and WAL frame is independently sealed with a fresh 96-bit random CSPRNG nonce (`[TENC | v1 | nonce | tag | ciphertext]`) and domain-bound AAD — zero deterministic nonce reuse, zero in-place 4 KiB RMW, zero 2× rename re-encryption.
- **Alternating Dual-Slot `CONTROL` + Hash-Chained WAL**: Two alternating 4 KiB BLAKE3-checksummed superblock slots, `Durability::Strict` & `Durability::Normal` WAL tiers, fail-closed recovery on truncation below `durable_sequence`.
- **Two-Tier Content-Addressed Block & Chunked Blob Store**: Loose blocks (`blocks/<xx>/<hex>.blk`), immutable packed segments (`segments/<uuid>.pseg`) with sorted binary-search indexes & 64-bit Bloom filters, transparent Zstd compression, concurrent `parking_lot::RwLock` clock-LRU cache, and deduplicated 1 MiB chunked blobs with end-to-end SHA-256 verification.
- **Deterministic Simulation Testing (DST) & Zero-Mutation Offline Tools**: `DeterministicVfs` models `working` / `synced` / `durable` layers with parent-directory sync enforcement, fault injection (`ErrorBefore`, `ShortWrite`, `DropSync`), and `crash_fork()`; `ReadOnlyShadowVfs` guarantees `verify_offline` and `salvage_offline` never write a single byte to the source store.

## Quickstart

Run the included example:

```bash
cargo run --manifest-path packages/tofu-engine/Cargo.toml --example quickstart
```

```rust
use tofu_engine::{BranchOrigin, ConflictPolicy, EngineConfig, Scope, TofuEngine, MAIN_BRANCH};

let scope = Scope::new("acme", "alice")?;
let db = TofuEngine::open("./my-store", EngineConfig::default())?;

let mut tx = db.begin_tx(&scope, MAIN_BRANCH)?;
tx.put(b"agent:state", b"ready");
db.commit_tx(tx)?;

// O(1) COW fork
db.create_branch(&scope, "experiment-1", BranchOrigin::Branch(MAIN_BRANCH.into()))?;
let mut exp = db.begin_tx(&scope, "experiment-1")?;
exp.put(b"agent:plan", b"step-1");
db.commit_tx(exp)?;

// Structural diff & 3-way merge
let (diffs, stats) = db.diff_branches(&scope, MAIN_BRANCH, "experiment-1")?;
let merged = db.merge_branch(&scope, "experiment-1", MAIN_BRANCH, ConflictPolicy::AbortOnConflict)?;
```

## Testing & Verification

```bash
cargo test --manifest-path packages/tofu-engine/Cargo.toml
cargo clippy --manifest-path packages/tofu-engine/Cargo.toml --all-targets -- -D warnings
```

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
