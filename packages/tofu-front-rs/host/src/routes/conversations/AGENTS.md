# Conversation Routes (`packages/tofu-front-rs/host/src/routes/conversations/`)

Parent guide: [`../AGENTS.md`](../AGENTS.md). Authority spec: [`docs/contracts/CONVERSATION_SYNC_V3.md`](../../../../../../docs/contracts/CONVERSATION_SYNC_V3.md).

## Scope

Core `/api/v4/conversations/*` read, sync v3 snapshot/history pagination,
queue/branch control, lifecycle mutations, export, and multi-conversation
supervision HTTP/SSE endpoints.

## 1-hop module map

- `sync_projection.rs`, `history_page.rs`, `snapshot_projection.rs` — zero-clone `*_in_place` sync v3 & turn history projections with bounded fallback on `database_resource_exhausted`.
- `read_list.rs` — conversation catalog listing with single-pass ETag + zero-copy gzip.
- `supervision.rs` — contracted 5-primitive HTTP/SSE API (`/snapshot`, `/tail`, `/intervene`, `/watches`, `/watch-events`).
- `queue_and_branches.rs`, `chat_control.rs`, `lifecycle_mutations.rs`, `turn_mutations.rs` — queue management (`?scope=pending`), branch/delete/restore/clone, and turn edits.
- `settings_resolution.rs`, `turn_artifacts.rs`, `export_markdown.rs`, `reference_export.rs`, `usage_recovery_preview.rs`, `helpers.rs`.

## Verification

```sh
cargo test --locked --offline -p tofu-front-host --lib routes::conversations::
make test-api-core
```
