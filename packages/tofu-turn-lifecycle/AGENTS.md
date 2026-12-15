# Turn lifecycle

## Scope

`packages/tofu-turn-lifecycle/` is the pure domain engine for Turn lifecycle,
projections and conversation-level project coordination, embedded as a
library by the front host/server/engine (no binary or RPC surface).

Modules (exactly the `pub mod` list in `src/lib.rs`):

- `projection`, `structured_projection`, `continuation`, `restart_session` — Turn projection,
  structured read/settlement enrichment (`wakeEvent`, `controlOutcome`, `injectionPayload`,
  `editOutcomes`), and resume/continuation identity (including the restart-storm guard).
- `commitments`, `progress`, `deliverables`, `domain_batch2_ops` —
  project board obligations, progress and lead deliverables.
- `project_domain`, `review_loops`, `task_history` — Coordinator/project
  domains (checkers, mailbox binding, history transitions).
- `project_mailbox_write`, `mailbox_progress_ops` — CAS project-message
  appends and mailbox progress operations.
- `search_title`, `text`, `diagnostic`, `error` — supporting text,
  title, scheduled-compaction diagnostics and the typed error envelope.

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
cargo test --locked --offline -p tofu-turn-lifecycle
make test-project
make test-server
```

The CLI integration test is `tests/cli_integration.rs`; focused domain tests
live beside their modules. A contract change also runs `make contracts-check`.
