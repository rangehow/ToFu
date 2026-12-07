# Native checkpoint runtime (`tofu-runtime`)

## Scope

`packages/tofu-runtime/` is the lean checkpoint-journal and execution-fence
library shared by `tofu-db` (via direct Rust crate dependency) and
`tofu-sql-authority` (via the `checkpoint-storage-abi` `cdylib` feature). It
owns versioned checkpoint journals, lease/handoff transitions, Goal actor
claim/consume codecs, bounded checkpoint control, writer-process death-proof
adapters, and session/task terminal fences. It owns no HTTP/provider stack,
tokenizer tables, process supervisor, or CLI binary. Read
`docs/ARCHITECTURE.md` and `docs/DEFENSIVE_PATTERNS.md` for repository-wide
lifecycle rules.

## Module map (1-hop entry)

- **Checkpoint journals, leases, lineage & writer proof**:
  - `src/agent_checkpoint.rs` (checkpoint schema validator, lossless pending-call validator, and `Port` / `Identity` / `View` traits).
  - `src/checkpoint_journal.rs`, `src/checkpoint_owned.rs`, `src/checkpoint_wallet.rs`, `src/checkpoint_actor_accounts.rs`, `src/checkpoint_actor_fees.rs`, `src/checkpoint_actor_handoff.rs`, `src/usage.rs`.
  - `src/checkpoint_lineage.rs`, `src/checkpoint_writer.rs` (adapter over `tofu-process-identity` Linux boot/PID-namespace/start-tick + pidfd death proof).
- **Bounded checkpoint control & Goal handoff codecs**:
  - `src/checkpoint_control.rs`, `src/checkpoint_control/AGENTS.md`, `src/checkpoint_control/goal.rs`, `src/checkpoint_control/runtime.rs`.
  - `src/checkpoint_goal_claim.rs`, `src/checkpoint_goal_codec.rs`, `src/checkpoint_goal_consume.rs`, `src/checkpoint_goal_context.rs`, `src/checkpoint_goal_policy.rs`.
- **SQL storage C-ABI (feature `checkpoint-storage-abi`)**:
  - `src/checkpoint_storage_abi.rs`, `src/checkpoint_storage_store.rs`, `src/checkpoint_storage_handoff.rs`, `src/checkpoint_storage_goal.rs`, `src/joined_calls.rs`.
  - `src/generated_checkpoint_storage_abi.rs` derives from `contracts/native_checkpoint_storage_abi_v1.json` via `make contracts`. Never hand-edit it.
- **Session & task terminal fences**:
  - `src/execution_contract.rs`, `src/session/mod.rs`, `src/task.rs`.

## Critical invariants

- **Joined teardown**: Every C-ABI call handle drains and joins active invocations before closing (`src/joined_calls.rs`).
- **Canonical Goal digests**: `src/checkpoint_goal_codec.rs` always sorts JSON object keys when hashing Goal authority documents, independent of workspace `serde_json` feature unification.
- **Explicit recovery proof**: `Journal::recover` and `handoff` require proven writer-process death (`src/checkpoint_writer.rs`), monotonic generations, and exact frontier/wallet validation — elapsed time never grants takeover (`docs/contracts/TOOL_EFFECT_RECOVERY.md`).

## Verification

```sh
# Library & integration tests
cargo test --locked --offline -p tofu-runtime

# C-ABI feature build & tests
cargo test --locked --offline -p tofu-runtime --features checkpoint-storage-abi

# Generated contracts parity
make contracts-check
```
