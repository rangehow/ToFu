# Contract guidance

## Scope and authority

This directory contains machine-readable wire, storage, ABI, and schema
authorities. Read `docs/README.md` and the owning authority document before
changing a contract. Generated clients, Rust modules, C headers, and golden
fixtures are consumers — never alternative sources of truth and never edited
by hand.

`make contracts` (backed by `packages/tofu-xtask`) regenerates every retained
Rust, TypeScript, Kotlin, Swift, C header, JSON mirror, and golden wire fixture
artifact in one command; `make contracts-check` verifies all 159 generated
files are byte-for-byte fresh against their canonical contracts.

Authority by surface:

- **HTTP surface (`contracts/api_v1.yaml`)**: generated OpenAPI 3.1 document.
  Never edit it; edit `contracts/api_v1.paths.yaml` (paths/operations) and
  `packages/tofu-api-contracts/src/openapi_components.rs` (components) instead.
  OpenAPI paths use `{parameter}`; route rules use `<parameter>` in
  `route_registry.rs`. Generated `OPERATIONS` is the runtime registration table
  consumed by authz and the debug dispatch fence.
- **HTTP paths (`contracts/api_v1.paths.yaml`)**: hand-authored paths,
  parameters, request/response documents and descriptions. It contains only a
  component marker; `make contracts` renders the full `api_v1.yaml` by injecting
  the Rust component registry.
- **OpenAPI components (`packages/tofu-api-contracts/src/openapi_components.rs`)**:
  hand-authored single source for every schema, response, parameter and
  security scheme. `tofu-xtask contracts` renders them into `api_v1.yaml`.
- **Route registration (`packages/tofu-api-contracts/src/route_registry.rs`)**:
  hand-authored single source for method, rule, transport, scopes, owner and
  handler. `tofu-xtask contracts` generates `OPERATIONS` and
  `contracts/api_endpoint_index_v1.json` from it; `api_v1.yaml` is checked
  against the table.
- **API v4 bootstrap & SDK (`contracts/api_v4.yaml`)**: canonical for the
  v4 bootstrap metadata, minimum desktop/Android builds, SSE streaming byte
  budgets, and v4 product paths. Generates TypeScript, Kotlin, and Swift SDK
  bootstrap clients.
- **Events & `/api/push` (`contracts/events_v1.json`)**: canonical for
  streaming task events, `phase` values, `PushTransportEnvelope`, and all live
  owner-scoped `/api/push` channels (`notify`, `oauth`, `office`, `swarm`,
  `compaction`, `project`, `timer`, `translate`, `update`, `command_output`,
  `orchestration`, `motion`, `paper`).
- **Conversation Sync (`contracts/conversation_sync_v3.yaml`)**: canonical for
  sync snapshot/page/stream DTOs, system-note vocabulary, change-page byte
  bounds, and golden sync fixtures.
- **Storage & IR (`contracts/storage_operations_v1.json`,
  `contracts/storage_v2.json`, `contracts/tofudb_ir_v1.json`,
  `contracts/conversation_search_v2.json`,
  `contracts/worker_job_lifecycle_v1.json`)**: canonical for Tofu-DB storage
  operations (including `operationCount` and `operationsSha256`), storage.v2
  wire framing/limits, IR namespaces/tables, search bounds,
  and worker-clock constants. Never hand-edit `generated_storage_operations.rs`
  or any other `packages/tofu-db/src/generated_*.rs` module — edit the JSON
  authority and run `make contracts`.
- **Domain DTOs & native ABIs**: canonical JSON Schemas and ABI JSON specs in
  `contracts/` generate their TypeScript DTO mirrors in `frontend/src/api/`
  and Rust/C ABI bindings in `packages/tofu-db/src/` and
  `packages/tofu-runtime/src/`.
- **Environment knobs (`contracts/config_knobs_v1.json`)**: authored inventory
  of documented environment configuration variables and their owners; update it
  in the same change when adding or renaming an environment variable.

## Contract -> consumer map (`make contracts` / `make contracts-check`)

| Canonical contract(s) | Generated consumer(s) |
|---|---|
| `contracts/api_v1.paths.yaml` + `packages/tofu-api-contracts/src/openapi_components.rs` | `contracts/api_v1.yaml` |
| `packages/tofu-api-contracts/src/route_registry.rs` + `contracts/api_v1.paths.yaml` | `packages/tofu-api-contracts/src/generated_api_v1.rs`, `contracts/api_endpoint_index_v1.json` |
| `contracts/events_v1.json` | `packages/tofu-contracts/src/generated_events_v1.rs`, `frontend/src/api/event-contract.generated.ts` |
| `contracts/events_v1.json` + `contracts/conversation_sync_v3.yaml` | `contracts/fixtures/events/*.json` (71), `contracts/fixtures/push/*.json` (37), `contracts/fixtures/sync_v3/*.json` (9) |
| `contracts/storage_operations_v1.json` | `packages/tofu-contracts/src/generated_storage_operations.rs` |
| `contracts/storage_v2.json` | `packages/tofu-contracts/src/generated_storage_v2.rs` |
| `contracts/api_v4.yaml` | `clients/typescript/src/api-v4.generated.ts`, `android/app/src/main/java/com/tofu/client/api/ApiV4Generated.kt`, `ios/Sources/TofuClientCore/ApiV4Generated.swift` |
| `contracts/api_v1_model_routing.yaml` (+ `contracts/model_routing_v2.schema.json`, `contracts/provider_offering_recipe_v1.schema.json`) | `frontend/src/api/api-v1-model-routing.generated.ts` |
| `contracts/model_catalog_bundle_v1.schema.json` | `packages/tofu-contracts/src/generated_model_catalog_bundle.rs`, `frontend/src/api/model-catalog-bundle.generated.ts` |
| `contracts/execution_spec_v1.schema.json` | `packages/tofu-contracts/src/generated_execution_spec.rs` |
| `contracts/supply_resilience_v1.schema.json` | `packages/tofu-contracts/src/generated_supply_resilience.rs`, `frontend/src/api/supply-resilience.generated.ts` |
| `contracts/conversation_sync_v3.yaml` (+ `contracts/api_v4.yaml`) | `packages/tofu-db/src/generated_system_note_vocabulary.rs`, `packages/tofu-db/src/generated_conversation_change_page.rs`, `frontend/src/api/conversation-sync.generated.ts` |
| `contracts/tofudb_ir_v1.json` (+ `contracts/storage_operations_v1.json`, `contracts/conversation_search_v2.json`, `contracts/worker_job_lifecycle_v1.json`, `contracts/paper_build_v1.schema.json`, `contracts/automation_*.json`) | `packages/tofu-db/src/generated_paper_build.rs`, `packages/tofu-db/src/generated_tofudb_ir.rs`, `packages/tofu-db/src/generated_conversation_search.rs`, `lib/storage_authority_sql/native_worker_clock/generated_clock_contract.h` |
| `contracts/automation_v1.schema.json` (+ `contracts/automation_actions_v1.json`, `contracts/automation_management_v1.schema.json`) | `frontend/src/api/automation.generated.ts` |
| `contracts/oauth_accounts_v1.schema.json`, `contracts/oauth_usage_v1.schema.json` | `frontend/src/api/oauth-accounts.generated.ts`, `frontend/src/api/oauth-usage.generated.ts` |
| `contracts/project_dispatch_v1.schema.json` | `frontend/src/api/project-dispatch.generated.ts` |
| `contracts/project_scope_change_v1.schema.json` (+ `contracts/project_responsibility_v1.schema.json`, `contracts/project_shared_files_v1.schema.json`) | `frontend/src/api/project-continuity.generated.ts` |
| `contracts/project_coordination_v1.schema.json` (+ `contracts/project_messages_v1.json`) | `frontend/src/api/project-coordination.generated.ts` |
| `contracts/router_v1.schema.json` | `frontend/src/api/router.generated.ts` |
| `contracts/project_dispatch_storage_v2.json` | `packages/tofu-db/src/generated_project_dispatch_storage.rs` |
| `contracts/delivery_manifest_v1.schema.json` | `packages/tofu-contracts/src/generated_delivery_manifest.rs`, `frontend/src/api/delivery-manifest.generated.ts` |
| `contracts/channels_v1.schema.json` | `frontend/src/api/channels.generated.ts` |
| `contracts/artifact_review_v1.schema.json` | `frontend/src/api/artifact-review.generated.ts` |
| `contracts/working_facts_v1.schema.json` | `frontend/src/api/working-facts.generated.ts` |
| `contracts/paper_build_v1.schema.json` + `contracts/project_file_receipts_v1.schema.json` | `frontend/src/api/paper-build.generated.ts`, `contracts/generated/paper_build_v1.json`, `contracts/generated/file_receipts_v1.json` |
| `contracts/model_context_v1.schema.json` | `packages/tofu-db/src/generated_model_context_projection.rs` |
| `contracts/task_event_delivery_v1.json` | `packages/tofu-db/src/generated_task_event_delivery.rs` |
| `contracts/worker_control_v1.json` + `contracts/conversation_control_v1.json` | `packages/tofu-db/src/generated_worker_control.rs` |
| `contracts/request_inspector_projection_v1.json` | `packages/tofu-db/src/generated_request_inspector_projection.rs` |
| `contracts/native_checkpoint_control_v1.schema.json` | `packages/tofu-db/src/generated_checkpoint_transport.rs`, `packages/tofu-db/contracts/native_checkpoint_control_v1.schema.json` |
| `contracts/tool_result_surfaces_v1.json` | `frontend/src/conversation/presentation/tool-result-surfaces.generated.ts` |
| `contracts/browser_command_timeouts_v1.json` | `packages/tofu-browser/src/generated_command_timeouts.rs`, `browser_extension/worker/command-timeouts.generated.js` |
| `contracts/native_checkpoint_storage_abi_v1.json` | `packages/tofu-runtime/src/generated_checkpoint_storage_abi.rs` |

Frontend-only contract scripts in `package.json` (`npm run generate:i18n`,
`npm run generate:note-presentation`, `npm run generate:rich-response`,
`npm run generate:ui-nav`) own the UI-only generated files under
`frontend/src/`.

## Editing rules

- Edit the canonical schema/YAML/JSON in `contracts/` first, then run
  `make contracts`. Never patch a generated consumer to conceal contract drift.
- Preserve compatibility deliberately. Breaking removals or renames require
  explicit migration, versioning, and fail-closed behavior rather than
  permissive fallback parsing scattered across consumers.
- Keep identity, ownership, bounds, nullability, defaults, and error shapes
  explicit and machine-checkable.
- Update every server, frontend, SDK, documentation, and fixture consumer in
  the same change. Delete superseded generated output.
- Add new JSON/YAML authorities and their verification guards to
  `docs/catalog.json`.
- `contracts/native_aggregate_cost_v1.schema.json` describes original Goal
  credits without settlement authority; keep it aligned with
  `contracts/native_checkpoint_control_v1.schema.json` and the native
  checkpoint/fee suites in `packages/tofu-db` and `packages/tofu-runtime`.

## Verification

Run these gates from the repository root after editing any contract:

1. `make contracts && make contracts-check`
2. `cargo test --locked --offline -p tofu-xtask -p tofu-contracts`
3. `cargo check --workspace --locked --offline`
4. `make test-api-core` (covers `tofu-front-host` including its push module,
   including `/api/push` frame routing tests)
5. `make test-sdk` (TypeScript SDK build + unit tests)
6. `npm run check:api-contract && npm run typecheck`
