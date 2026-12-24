# Conversation sync

## Scope

`packages/tofu-conversation-sync/` owns the conversation-sync domain: snapshot
admission, change pages, attempt/execution identity, turn images/tool results,
worker recovery/control, settings policy, validation and sync protocol.

Entry points: `src/lib.rs`, `src/command_policy/` (9 decomposed modules:
`mod`, `turn_creation`, `attempt_start`, `plan_policy`, `file_changes`,
`guidance_resume`, `live_delivery`, `turn_plan_tests`,
`recovery_mutation_tests`), `src/broker_state.rs`, `src/dispatch_contract.rs`,
`src/execution_identity.rs`, `src/schema_validation.rs`, `src/settings_policy.rs`,
`src/tool_results.rs`, `src/turn_image.rs`, `src/usage_recovery.rs`, and
`src/workspace.rs`. The wire contract is `contracts/conversation_sync_v3.yaml`;
the browser client is `frontend/src/core/conversation-sync.ts`.

## Boundaries

- This crate projects and validates sync state; the storage authority owns the
  durable Turn/conversation records.
- A snapshot has one cursor; a later page is ordered after it. A reset/close is
  explicit, never inferred from a missing row.
- Owner scope and Turn/attempt identity are checked at admission.
- An active Turn stays active until its terminal event; disconnect or a quiet
  stream is not completion.

## Verification

```sh
cargo test --locked --offline -p tofu-conversation-sync
make test-contracts
make test-frontend
```
