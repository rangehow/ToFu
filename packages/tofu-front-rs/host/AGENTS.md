# Phase 1 Rust front-door host foundation

## Scope

`packages/tofu-front-rs/host/` owns the Rust front-door host:
listener bind, local `/healthz`, checkout static assets (`GET`/`HEAD`,
contract `Cache-Control`, public root static routes, non-blocking `tokio::fs`,
conditional `ETag`/`Last-Modified` (`304 Not Modified`), single byte-range
`Accept-Ranges`/`Range`/`If-Range` (`206 Partial Content` / `416 Range Not
Satisfiable` with `no-store`) via `static_http.rs`, and fail-closed `no-store`
errors), native storage-backed conversation SSE ownership
(`/api/v4/conversation-events` and `/api/v4/conversations/{id}/events` via
`conversation_sse.rs`), streaming reverse proxy with transparent HTTP/1.1
WebSocket upgrade tunneling to the retained application, the optional native
`/api/push` path, signed client-peer and principal proxy claims, credential
transport selection (`credential.rs`), resolved auth state / scope vocabulary
(`auth.rs`), and RFC 7807 `application/problem+json` v4 gate errors.

`packages/tofu-front-rs/push/` owns the standalone push socket library.

## Boundaries

- `FrontHost` owns `/api/v4/conversation-events`,
  `/api/v4/conversations/{id}/events`, and the native Rust HTTP domain router
  (`routes/mod.rs`, mounted AFTER `AuthGate` and BEFORE `proxy()`) whenever
  `TOFU_STORAGE_CONNECTION_FILE` attaches a `StorageV2Client` (sharing one
  storage client pool across `StorageAuth`, `ConversationSse`, and
  `NativeRoutes`); without a storage connection those routes stay transparently
  proxied to the upstream application.
- `routes/mod.rs` is the Phase 5 strangler-highway router. Read routes (`GET`/`HEAD`)
  inspect only the path/query/headers with zero body buffering so proxy fallthroughs
  never consume the request stream. Native mutation routes (`POST`/`PUT`/`PATCH`/`DELETE`)
  are explicitly opt-in via `NativeRoutes::claims_mutation(method, path)`, which
  collects a bounded JSON body (`MAX_NATIVE_JSON_BODY_BYTES = 2 MiB`, returning
  RFC 7807 `413` if exceeded); every unclaimed mutation or upload streams untouched
  to `proxy()`. `open_storage_client()` installs production write redaction
  (`client.install_credential_redaction(&config_dir)`) on the shared `StorageV2Client`.
  Every storage query/command binds an explicit `owner_user_id` derived from the
  validated `AuthContext` (never falling back to an implicit global owner):
  - `routes/meta.rs` (2 endpoints): `GET`/`HEAD` `/api/v4/meta` (contract constants
    from `contracts/api_v4.yaml` + `tofu_storage_client::contract()`) and
    `GET`/`HEAD` `/api/v4/auth/mode` (`credential.exists` + `auth_mode.rs` +
    conditional weak `ETag`).
  - `routes/conversations.rs` (5 endpoints): `GET`/`HEAD` `/api/v4/conversations`
    (owner-scoped catalog page, strong `ETag`, `X-Total-Count`,
    `Cache-Control: private, max-age=5`, best-effort `worker_job.active.list` busy
    projection, optional `prefetch`), `GET`/`HEAD` `/api/v4/conversations/{id}`
    (single conversation read with complete-read windowed fallback + conditional
    weak `ETag`, excluding static `pending-resume` and `search`),
    `GET`/`HEAD` `/api/v4/conversations/{id}/turns/rounds`, `GET`/`HEAD`
    `/api/v4/conversations/{id}/turns/history` (`segmentPayload=full` natively;
    `segmentPayload=refs` proxied), and `GET`/`HEAD`
    `/api/v4/conversations/{id}/turns/{turnId}` (`turn.get` with read adapters;
    legacy un-normalized rows fall through to proxy). `DELETE /api/v4/conversations/{id}`
    and `PATCH /api/v4/conversations/{id}/settings*` stay proxied because they abort
    active tasks on the resident execution host, publish push invalidations, cancel
    desktop device waits, or reconcile coordinator/project settings.
  - `routes/users.rs` (7 endpoints): `GET`/`HEAD` `/api/v4/users/me` (principal &
    tenant user introspection via `tenant.user.get`), `GET`/`HEAD` `/api/v4/users`
    (admin tenant listing via `tenant.user.list`), `GET`/`HEAD` `/api/v4/users/{id}`
    and `PATCH /api/v4/users/{id}` (`tenant.user.get` / `tenant.user.update`), and
    owner-scoped UI language mirror `GET`/`HEAD` / `POST` / `PUT`
    `/api/v4/users/me/ui-language` (`record.get` / `record.put` in namespace
    `ui_language_settings_v1` with explicit `expectedOwnerId` and optimistic CAS
    `expectedRevision`). Signup/login/logout (`POST /api/v4/users/{signup,login,logout}`),
    `POST /api/v4/users`, and `POST /api/v4/users/{id}/keys` stay proxied because
    they run password hashing, `relay.json` provisioning, welcome-credit billing,
    and session cookie issuance.
  - `routes/credentials.rs` (6 endpoints): `GET`/`HEAD` `/api/v4/keys/whoami`,
    `GET`/`HEAD` & `POST` `/api/v4/keys` (CSPRNG `tofu_live_` / `tofu_admin_` token
    minting via `/dev/urandom` + SHA-256 hashing + `credential.create`), and
    `GET`/`HEAD` / `PATCH` / `DELETE` `/api/v4/keys/{key_id}` (`credential.get` /
    `credential.update` / `credential.revoke`). Local Fernet file vault endpoints
    (`/api/v4/credentials*`) stay proxied.
  - `routes/folders.rs` (1 endpoint): `GET`/`HEAD` `/api/v4/folders` (reads
    owner-filtered normalized presets from `<data_dir>/config/folders.json` with
    deterministic weak `ETag` and `If-None-Match` -> `304`). Folder mutations
    (`POST`/`PUT`/`DELETE /api/v4/folders*`, `POST /api/v4/folders/reorder`) stay
    proxied because they invoke `ProjectLifecycle._ensure_project_router`, file
    locking, and Python `PushHub` `folders_changed` broadcasts.
  - `routes/memory.rs` (3 endpoints): `GET`/`HEAD` `/api/v4/memory` and
    `GET`/`HEAD` `/api/v4/memory/{memory_id}` (global/project flat experience
    markdown reads from `<data_dir>/memories/global/` and `<project>/.tofu/memories/`;
    legacy unmigrated `.tofu/skills/` trees or nested-YAML frontmatter fall through
    to proxy) plus `GET`/`HEAD` `/api/v4/conversations/{conv_id}/working-facts`
    (owner-checked `conversation.get` + `record.get` in `working_facts_v1` + acyclic
    fact-dependency evaluator; active facts citing external live `file`, `tool_result`,
    `artifact`, or `criterion` witnesses fall through to proxy). Flat memory writes,
    `/owner-memory*`, `/context*`, `/profile*`, `/agents/memory/search`, and
    working-facts mutations stay proxied for resident listing/flock/secret-scanning
    and witness capture parity.
  - `routes/scheduler.rs` (9 endpoints): `GET`/`HEAD` `/api/v4/scheduler/tasks`,
    `GET`/`HEAD` & `DELETE` `/api/v4/scheduler/tasks/{id}`, `GET`/`HEAD`
    `/api/v4/scheduler/tasks/{id}/poll-log`, `GET`/`HEAD`
    `/api/v4/scheduler/proactive/status`, `POST` `/api/v4/scheduler/tasks/{id}/{pause,resume}`,
    `GET`/`HEAD` `/api/v4/timer/list`, and `GET`/`HEAD` `/api/v4/timer/{id}/status`
    (directly over `scheduler.task.*`, `scheduler.poll.list`, and `timer.*` with
    pure-safe-Rust RFC 8536 TZif local-time cron evaluation matching `lib/scheduler/cron.py`;
    task rows carrying an active project creator grant fall through to proxy for live
    `creator_state` enrichment). `GET /api/v4/scheduler/tasks/{id}/history` (reads
    Python's in-process `_execution_log` ring buffer), task create/update/trigger,
    and timer cancel/trigger/check stay proxied for in-process scheduler/watcher side effects.
  - `routes/model_routing.rs` (4 endpoints): `GET`/`HEAD` `/api/v4/model-routing`
    (owner-scoped `model_routing.get` snapshot when no derived model/offering pricing
    or legacy `"…"` key-hint refresh is required; populated `models`/`offerings` or
    legacy `"…"` hints fall through to proxy), `GET`/`HEAD` `/api/v4/providers`,
    `GET`/`HEAD` `/api/v4/providers/{id}` (full provider-aggregate projection from
    `model_routing.get` with `model_routing_secrets` key redaction), and `GET`/`HEAD`
    `/api/v4/conversations/{conv_id}/diagnostic` (bounded owner-scoped
    `conversation.diagnostic` read for `header`, `turn`, and `tool`). Model-routing
    and provider mutations, `GET /api/v4/providers/templates`, and conversation
    settings patches stay proxied for registration admission, secret encryption,
    dispatcher hot-reload, and push broadcast parity.
  - `routes/tasks.rs` (5 endpoints): `GET`/`HEAD` `/api/v4/tasks/by-conv/{conv_id}`,
    `GET`/`HEAD` `/api/v4/tasks/{task_id}`, `GET`/`HEAD` `/api/v4/tasks/{task_id}/events`
    (cursor event replay capped at 128 events / 1 MiB per page), `GET`/`HEAD`
    `/api/v4/tasks/{task_id}/trace`, and `GET`/`HEAD` `/api/v4/tasks/{task_id}/requests`
    (metadata-only request inspector read). Active worker jobs from
    `worker_job.active.list` on `?view=current` (or `/by-conv/{id}` first page) and
    unsettled `/trace` reads fall through cleanly to Python so live in-process task
    registries remain authoritative. `GET /api/v4/tasks`, `/tasks/{id}/stream`,
    `/tasks/conv-wire/{conv_id}`, `/requests/{round_num}`, `/raw-archives/{id}/{part}`,
    `/proof`, and all task start/abort/tool-result/delete mutations stay proxied.
  - `routes/projects.rs` (12 endpoints): `GET`/`HEAD` `/api/v4/project/recent`,
    `GET`/`HEAD` `/api/v4/project/board`, `GET`/`HEAD` `/api/v4/project/feed`,
    `GET`/`HEAD` `/api/v4/project/charter`, `GET`/`HEAD` `/api/v4/project/brain/status`,
    `GET`/`HEAD` `/api/v4/project/brain/summary`, `GET`/`HEAD` `/api/v4/project/brain/watch`,
    `GET`/`HEAD` `/api/v4/project/brain/checkers`, `GET`/`HEAD` `/api/v4/project/coordination`,
    `GET`/`HEAD` `/api/v4/project/coordination/reports`, `GET`/`HEAD`
    `/api/v4/project/coordination/messages`, and `GET`/`HEAD`
    `/api/v4/project/coordination/budget` (over `project.recent.list`,
    `project_brain.state.get`, `record.get`, `record.list`, `conversation.get`,
    `turn.list`, `turn.get`, and `task_results.summary_list`). Filesystem/git-worktree/
    subprocess routes (`/api/v4/project/{status,set,paths,browse,mkdir,rmdir,write,
    upload*,undo*,redo,rescan,git-root-hint,gitignore/*,integration/*}`), all brain/
    coordination mutations, and multi-domain continuity/dispatch reads
    (`coordination/{progress*,deliverables,conversations,assignments,batches,
    scope-changes,responsibilities*,shared-files}`) stay proxied.
  - `routes/swarm.rs` (3 endpoints): `GET`/`HEAD` `/api/v4/swarm/config`,
    `GET`/`HEAD` `/api/v4/swarm/status/{task_id}`, and `GET`/`HEAD`
    `/api/v4/agents/swarm/status/{task_id}` (over `swarm.session.get`,
    `swarm.agents.page`, `record.get` in `swarm.run_results.v1`, `turn.get`, and
    `worker_job.active.list`). Running non-interrupted durable sessions and active
    worker jobs fall through cleanly to Python for live execution-host progress.
    Swarm abort/stop mutations (`POST /api/v4/swarm/abort/{id}`,
    `/agents/swarm/abort/{id}`, `/swarm/runs/{id}/agents/{id}/stop`) stay proxied.
  - `routes/knowledge.rs` (4 endpoints): `GET`/`HEAD` `/api/v4/knowledge`,
    `GET`/`HEAD` `/api/v4/knowledge/activity`, `GET`/`HEAD`
    `/api/v4/knowledge/documents/{document_id}/content`, and `GET`/`HEAD`
    `/api/v4/knowledge/assets/{asset_id}` (raw binary asset reads over
    `knowledge.asset.get` + owner-isolated `<data_dir>/knowledge/...` files with
    `Cache-Control: private, no-store` and `X-Content-Type-Options: nosniff`;
    `?thumbnail=1|true|yes` falls through to Python for Pillow resizing). Multipart
    upload/ingest, reindex, delete, settings, and BM25 search stay proxied.
  - `routes/billing.rs` (4 endpoints): `GET`/`HEAD` `/api/v4/billing/wallet`,
    `GET`/`HEAD` `/api/v4/billing/ledger`, `GET`/`HEAD` `/api/v4/billing/redeem-codes`,
    and `GET`/`HEAD` `/api/v4/billing/payments` (owner-scoped over
    `billing.wallet.get`, `billing.ledger.list`, `billing.redeem.list`,
    `billing.payment.list`, with admin-only cross-user `?user_id=` / redeem-code
    checks). `GET /api/v4/billing/pricing` (dynamic rate-card engine), all billing
    mutations/checkout/webhooks, and `GET /api/v4/usage` + `/api/v4/usage/summary`
    (Python's in-process `lib/usage_tracker.py` ring buffer) stay proxied.
  - `routes/devices.rs` (6 endpoints): `GET`/`HEAD` `/api/v4/devices/defaults`,
    `GET`/`HEAD` `/api/v4/devices/permissions`, `GET`/`HEAD`
    `/api/v4/desktop/device-waits`, `GET`/`HEAD` `/api/v4/desktop/nodes`,
    `GET`/`HEAD` `/api/v4/desktop/devices`, and `GET`/`HEAD`
    `/api/v4/desktop/client-diag` (over `record.get`/`record.list` in
    `desktop.{device_policy,node,device_wait,device_wait.pending}.v1`,
    `credential.list`, and owner-filtered `<logs_dir>/desktop_client_diag.log`).
    `FrontHost` notes proxied `POST /api/desktop/poll` (and `/api/v4/desktop/poll`)
    activity so `/devices/permissions`, `/desktop/nodes`, and `/desktop/devices`
    fall through cleanly to Python during the 30s live bridge presence window.
    `/desktop/status`, `/devices/fabric*`, `/desktop/streams/*`, `/desktop/build`,
    `/desktop/download/*`, and all pairing/node/policy/wait mutations stay proxied.
  - Cumulative native surface: **71 native API v4 endpoints** across 14 domain
    modules (`meta`, `conversations`, `users`, `credentials`, `folders`, `memory`,
    `scheduler`, `model_routing`, `tasks`, `projects`, `swarm`, `knowledge`,
    `billing`, `devices`). `v4_conditional_read_response` escapes non-ASCII JSON
    code points (`\uXXXX` / surrogate pairs) before hashing weak ETags to match
    Quart's `DefaultJSONProvider(ensure_ascii=True)` byte-for-byte.
- `static_http.rs` implements deterministic strong Adler-32 `ETag`
  (`"<mtime>-<size>-<adler32>"`, matching `lib/static_serving.py`), RFC 9110
  HTTP-date parsing/formatting, `If-None-Match`/`If-Modified-Since` -> `304`,
  and single byte-range `Range`/`If-Range` -> `206`/`416` using streaming file
  reads (never buffering full assets for `HEAD`/`304`/`416` or large slices).
  Unrendered `index.html` templates containing `<!-- TOFU_APP_ASSETS -->` fall
  through to the upstream renderer.
- `conversation_sse.rs` owns `GET /api/v4/conversation-events` and
  `GET /api/v4/conversations/{id}/events` directly over `StorageV2Client`
  (`turn.sync.changes`, `event.list`, `conversation_watch`) via `spawn_blocking`
  with an explicit `ConversationSyncStore` port trait, explicit `owner_user_id`
  isolation from validated `AuthContext`, `Last-Event-ID` > `after` precedence,
  zero-buffered SSE frame streaming, and immediate cancellation of subscriptions
  and in-flight storage calls on downstream disconnect.
- `auth.rs` owns identity/scope state only. It does not authenticate a token,
  read storage, allocate owners or coerce an account subject into a repository
  owner. `owner_user_id` is the only repository identity. Owner ids accept
  ASCII and the Arabic-Indic, Extended Arabic-Indic, Devanagari and Fullwidth
  decimal blocks; other Unicode Nd blocks and values above `i64` are an
  intentional narrowing recorded here, not silent parity.
- `authz.rs` reads `public` / `required_scopes` from the generated
  `tofu_contracts::generated_api_v1::OPERATIONS` (with `HEAD` falling back to
  `GET` and known-path wrong-method returning `405`); never add a second
  route-scope table. `files`, `capabilities`, `agents:bridge`, `agents:mcp`,
  `agents:trading`, `conversation.execute`, `skills:read` and `skills:install`
  are capability/below-route scopes, not HTTP route scopes.
- `storage_auth.rs` is the enforcing credential path: it validates through the
  storage client's `credential.validate`, returns `GateDecision::Allow(Option<AuthContext>)`,
  and treats `credential.touch` as a best-effort audit write that never rejects
  a validated principal. The host connects as `TOFUDB_OWNER_ID` (default
  personal id `1`) through the loopback storage connection; that is an
  authority identity, not a request principal.
- `credential.rs` selects a transport candidate; it never validates it.
- `proxy_identity.rs` strips all client-supplied peer/principal claim headers
  before proxying and signs both the real client peer (`x-tofu-proxy-peer*`)
  and storage-validated principals (`x-tofu-proxy-principal*`, domain-separated
  HMAC-SHA256 over unpadded base64url canonical JSON) when
  `TOFU_FRONT_PROXY_SECRET` is set. Python (`lib/trusted_proxy.py`,
  `routes/api_v1/auth.py`) verifies both behind `TOFU_BEHIND_TRUSTED_PROXY`,
  adopts valid principal claims without repeating `credential.validate`, and
  fails closed on any invalid/expired/tampered/malformed claim.
- Keep the host streaming: do not buffer SSE, uploads or proxied responses.

## Verification

```sh
cd packages/tofu-front-rs/host
cargo test --offline --locked
cargo clippy --offline --locked --all-targets -- -D warnings
cargo fmt --check
```

The auth-state tests mirror `lib/api_keys/_context.py` and
`lib/identity.require_user_id`. Static, SSE, native route, and proxy integration
suites (`tests/static_serving.rs`, `tests/conversation_sse.rs`,
`tests/native_routes.rs`, `tests/native_routes_wave2.rs`, `tests/proxy.rs`) pin
wire parity alongside the live `tests/blackbox` differential gate.
