# Turn lifecycle

## Scope

`packages/tofu-turn-lifecycle/` is the pure domain engine for Turn lifecycle,
projections and conversation-level project coordination. It is embedded by the
front host/server and exposed through a JSON-lines RPC CLI.

Modules:

- `batch`, `turn_ops`, `projection` — Turn batch state, operations and
  projection.
- `continuation`, `restart_session` — resume/continuation identity.
- `commitments`, `progress`, `deliverables` — project board obligations and
  lead deliverables.
- `project_domain`, `review_loops`, `task_history` — Coordinator/project
  domains.
- `project_mailbox_write`, `mailbox_progress_ops`, `conversations_ext` —
  project messages and conversation extensions.
- `folders`, `search_title`, `secrets`, `text`, `diagnostic` — supporting
  conversation domains.

## Boundaries

- This crate owns pure domain logic and projections; durable Turn/conversation
  state belongs to `tofu-storage-client` and the selected authority.
- It does not run a model loop, provider transport or tool executor.
- Project mailbox writes carry explicit owner/project scope; a synthetic event
  never inherits human authority.
- A continuation keeps its original catalog and policy witness; it does not
  widen tools or owner permissions.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-turn-lifecycle/Cargo.toml
make test-project
make test-server
```

The CLI integration test is `tests/cli_integration.rs`; focused domain tests
live beside their modules. A contract change also runs `make contracts-check`.
