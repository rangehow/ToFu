# Conversation sync

## Scope

`packages/tofu-conversation-sync/` owns the conversation-sync domain: snapshot
admission, change pages, attempt/execution identity, turn images/tool results,
worker recovery/control, settings policy, validation and sync protocol.

Entry points: the modules in `src/lib.rs`; the CLI/JSON-lines surface is
`src/rpc.rs`. The wire contract is
`contracts/conversation_sync_v3.yaml`; the browser client is
`frontend/src/core/conversation-sync.ts`.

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
cargo test --locked --offline --manifest-path packages/tofu-conversation-sync/Cargo.toml
make test-contracts
make test-frontend
```
