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
  - `routes/conversations.rs` (25 endpoints: 11 reads + 14 writes): `GET`/`HEAD`
    `/api/v4/conversations` (owner-scoped catalog page, strong `ETag`, `X-Total-Count`,
    `Cache-Control: private, max-age=5`, best-effort `worker_job.active.list` busy
    projection, optional `prefetch`), `GET`/`HEAD` `/api/v4/conversations/{id}`
    (single conversation read with complete-read windowed fallback + conditional
    weak `ETag`, excluding static `pending-resume` and `search`), `GET`/`HEAD`
    `/api/v4/conversations/{id}/preview`, `GET`/`HEAD`
    `/api/v4/conversations/{id}/messages/by-id/{msg_id}/activity`, `GET`/`HEAD`
    `/api/v4/conversations/{id}/compactions`, `GET`/`HEAD`
    `/api/v4/conversations/{id}/compactions/{archive_id}` (`download=true` falls
    through), `GET`/`HEAD` `/api/v4/conversations/{id}/turns/rounds`, `GET`/`HEAD`
    `/api/v4/conversations/{id}/turns/history` (`segmentPayload=full` natively;
    `segmentPayload=refs` proxied), `GET`/`HEAD` `/api/v4/conversations/{id}/turns/{turnId}`,
    `GET`/`HEAD` `/api/v4/chat/queue/{conv_id}`, `GET`/`HEAD`
    `/api/v4/chat/autopilot/report`, plus native CRUD mutations
    `PATCH /api/v4/conversations/{id}/title`, `PATCH /api/v4/conversations/{id}/settings`,
    `PATCH /api/v4/chat/tool-state/{conv_id}`, `POST /api/v4/conversations/branches/classify`,
    `DELETE /api/v4/conversations/{id}` (falls through when an active durable worker
    job exists; otherwise executes `conversation.delete`, best-effort cancels desktop
    device waits, and emits `ConversationWakeBroker` + `PushHub` `conv_changed` wakes),
    `POST /api/v4/conversations/{id}/restore`, `POST /api/v4/conversations/{id}/clone`,
    `DELETE /api/v4/chat/queue/{conv_id}/{queue_id}`,
    `DELETE /api/v4/chat/queue/{conv_id}`, `DELETE /api/v4/conversations/{id}/compact/scheduled/{request_id}`,
    and raw `conversation-sync/v3` mutations `POST /api/v4/conversations/{id}/turns/delete`,
    `POST /api/v4/conversations/{id}/turns/{tid}/lanes`,
    `DELETE /api/v4/conversations/{id}/turns/{tid}/lanes/{lid}`, and
    `DELETE /api/v4/conversations/{id}/queue/{qid}` (queue deletes fall through when a
    queued row carries a live `attemptId` or an active worker job exists).
  - `routes/users.rs` (8 endpoints: 4 reads + 4 writes): `GET`/`HEAD` `/api/v4/users/me`
    (principal & tenant user introspection via `tenant.user.get`), `GET`/`HEAD`
    `/api/v4/users` (admin tenant listing via `tenant.user.list`), `GET`/`HEAD`
    `/api/v4/users/{id}`, `PATCH /api/v4/users/{id}` (`tenant.user.get` /
    `tenant.user.set_role` / `tenant.user.set_status`), `POST /api/v4/users/{id}/keys`
    (admin key minting honoring `relay.json` / `TOFU_RELAY_MODEL` `model_relay_enabled`
    BYO scope stripping), and owner-scoped UI language mirror `GET`/`HEAD` / `POST` /
    `PUT` `/api/v4/users/me/ui-language` (`record.get` / `record.put` in namespace
    `ui.language.mirror.v1` with explicit `expectedOwnerId` and optimistic CAS
    `expectedRevision`). Signup/login/logout (`POST /api/v4/users/{signup,login,logout}`)
    and `POST /api/v4/users` stay proxied for password hashing, welcome-credit billing,
    and session cookie issuance.
  - `routes/credentials.rs` (6 endpoints: 3 reads + 3 writes): `GET`/`HEAD` `/api/v4/keys/whoami`,
    `GET`/`HEAD` & `POST` `/api/v4/keys` (CSPRNG `tofu_live_` / `tofu_admin_` token
    minting via `/dev/urandom` + SHA-256 hashing + `credential.create`), and
    `GET`/`HEAD` / `PATCH` / `DELETE` `/api/v4/keys/{key_id}` (`credential.get` /
    `credential.update` / `credential.revoke`). Local Fernet file vault endpoints
    (`/api/v4/credentials*`) stay proxied.
  - `routes/folders.rs` (5 endpoints: 1 read + 4 writes): `GET`/`HEAD` `/api/v4/folders`
    (owner-filtered normalized presets from `<data_dir>/config/folders.json` with
    deterministic weak `ETag` and `If-None-Match` -> `304`), `POST /api/v4/folders`,
    `PUT /api/v4/folders/{folder_id}` (with `expectedRevision` -> `409`),
    `DELETE /api/v4/folders/{folder_id}`, and `POST /api/v4/folders/reorder` (atomic
    JSON file write + `PushHub` `folders_changed` broadcast; `POST`/`PUT` with a
    non-empty `projectPath`/`projectPaths` root dynamically fall through to Python so
    `ProjectLifecycle._ensure_project_router` provisions the project router).
  - `routes/memory.rs` (6 endpoints: 5 reads + 1 write): `GET`/`HEAD` `/api/v4/memory`,
    `/api/v4/memory/{memory_id}`, and `/api/v4/memory/actions/clear` (403 in multi-user
    mode; global/project flat experience markdown reads from `<data_dir>/memories/global/`
    and `<project>/.tofu/memories/`; legacy unmigrated `.tofu/skills/` trees or
    nested-YAML frontmatter fall through to proxy), `GET`/`HEAD` & `POST`
    `/api/v4/conversations/{conv_id}/working-facts` (owner-checked `conversation.get` +
    `record.get`/`record.put` in `working_facts_v1` for fact-only `record` and owner
    decisions `confirm`/`correct`/`retract`; active facts or commands citing external
    `file`/`tool_result`/`artifact`/`criterion` witnesses fall through to proxy), and
    `GET`/`HEAD` `/api/v4/conversations/{conv_id}/working-facts/consumers`. Flat memory
    writes, `/owner-memory*`, `/context*`, `/profile*`, and `/agents/memory/search` stay proxied.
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
  - `routes/tasks.rs` (7 endpoints: 7 reads): `GET`/`HEAD` `/api/v4/tasks/by-conv/{conv_id}`,
    `GET`/`HEAD` `/api/v4/tasks/{task_id}`, `GET`/`HEAD` `/api/v4/tasks/{task_id}/events`
    (cursor event replay capped at 128 events / 1 MiB per page), `GET`/`HEAD`
    `/api/v4/tasks/{task_id}/trace`, `GET`/`HEAD` `/api/v4/tasks/{task_id}/requests`,
    `GET`/`HEAD` `/api/v4/tasks/{task_id}/requests/{round_num}` (full snapshot payload
    with `fold=1` shared prefix + `rawArchives`; huge/toolsRef streams or active workers
    fall through), and `GET`/`HEAD` `/api/v4/tasks/{task_id}/raw-archives/{archive_id}/{part}`.
    Active worker jobs from `worker_job.active.list` on `?view=current` (or `/by-conv/{id}`
    first page) and unsettled `/trace` reads fall through cleanly to Python.
    `GET /api/v4/tasks`, `/tasks/{id}/stream`, `/tasks/conv-wire/{conv_id}`, `/proof`,
    and all task start/abort/tool-result/delete mutations stay proxied.
  - `routes/projects.rs` (23 endpoints: 12 reads + 11 writes): `GET`/`HEAD`/`POST`/`DELETE`
    `/api/v4/project/recent`, `POST /api/v4/project/recent/relink`,
    `POST /api/v4/project/git-root-hint`, `GET`/`HEAD` `/api/v4/project/board`,
    `/project/feed`, `/project/charter`, `POST /api/v4/project/charter/decision/promote`,
    `GET`/`HEAD` `/api/v4/project/brain/{status,summary,watch,checkers}`,
    `POST /api/v4/project/brain/watch/{add,update,delete}`,
    `POST /api/v4/project/brain/checkers/register`, `GET`/`HEAD`
    `/api/v4/project/coordination{,/reports,/messages,/budget}`,
    `POST /api/v4/project/coordination/bind`, and
    `POST /api/v4/project/coordination/reports/read` (emitting `PushHub` `project` and
    `conv_changed` hints). Filesystem/git-worktree/subprocess routes
    (`/api/v4/project/{status,set,paths,browse,mkdir,rmdir,write,upload*,undo*,redo,
    rescan,gitignore/*,integration/*}`, `checkers/run`) and multi-domain dispatch/continuity
    routes stay proxied.
  - `routes/swarm.rs` (3 endpoints: 3 reads): `GET`/`HEAD` `/api/v4/swarm/config`,
    `GET`/`HEAD` `/api/v4/swarm/status/{task_id}`, and `GET`/`HEAD`
    `/api/v4/agents/swarm/status/{task_id}` (over `swarm.session.get`,
    `swarm.agents.page`, `record.get` in `swarm.run_results.v1`, `turn.get`, and
    `worker_job.active.list`). Running non-interrupted durable sessions and active
    worker jobs fall through cleanly to Python.
  - `routes/knowledge.rs` (7 endpoints: 4 reads + 3 writes): `GET`/`HEAD` `/api/v4/knowledge`,
    `/knowledge/activity`, `/knowledge/documents/{id}/content`, `/knowledge/assets/{id}`
    (`?thumbnail=1|true|yes` falls through), `POST /api/v4/knowledge/settings` (`enabled`
    natively; `visual_enrichment` falls through), `POST /api/v4/knowledge/search` (lexical
    BM25 + 5-shingle dedup), and `DELETE /api/v4/knowledge/documents/{id}`.
  - `routes/billing.rs` (9 endpoints: 4 reads + 5 writes): `GET`/`HEAD` `/api/v4/billing/{wallet,ledger,redeem-codes,payments}`,
    `POST /api/v4/billing/{redeem,deposit,debit,redeem-codes}`, and
    `PUT /api/v4/billing/pricing` (explicit `require_owner_id` + `admin` scope check +
    atomic `pricing.json` update). `GET /api/v4/billing/pricing`, checkout/webhooks, and
    `/usage*` stay proxied.
  - `routes/devices.rs` (11 endpoints: 8 reads + 3 writes): `GET`/`HEAD`
    `/api/v4/devices/{defaults,permissions}`, `/desktop/{device-waits,nodes,devices,client-diag,build}`,
    `GET`/`HEAD` `/api/v4/desktop/download/{filename}` (conditional/Range raw download),
    `POST /api/v4/desktop/device-waits/{wait_id}/cancel`, `POST /api/v4/desktop/token`,
    and `POST /api/v4/desktop/client-diag`. Live desktop poll presence falls through for
    `/devices/permissions`, `/desktop/nodes`, and `/desktop/devices`.
  - `routes/channels.rs` (17 endpoints: 11 reads + 6 writes): `GET`/`HEAD`
    `/api/v4/channels/{github,wecom,qq,wechat}`, `GET`/`HEAD`/`PUT`
    `/api/v4/channels/{dx,github,wecom,qq,wechat}/threads*`, `GET`/`HEAD`
    `/api/v4/channels/{outbox,audit}`, and `POST /api/v4/channels/outbox/{item_id}/discard`.
  - `routes/automations.rs` (13 endpoints: 9 reads + 4 writes): `GET`/`HEAD`
    `/api/v4/automations/{actions,skill-source,definitions,definitions/{id},definitions/{id}/runs,runs/{id},projects,projects/{id},conversations/{conv_id}/attempts/{attempt_id}/presentations}`,
    plus `POST /api/v4/automations/definitions/{id}/pause`,
    `DELETE /api/v4/automations/definitions/{id}`, `PUT /api/v4/automations/projects`,
    and `POST /api/v4/automations/runs/{id}/cancel`.
  - `routes/orchestrations.rs` (9 endpoints: 7 reads + 2 writes): `GET`/`HEAD`
    `/api/v4/orchestrations`, `/orchestrations/authoring-contract`,
    `/orchestrations/builtin/{name}`, `GET`/`HEAD`/`DELETE` `/api/v4/orchestrations/{id}`,
    `GET`/`HEAD` `/api/v4/orchestrations/tasks`, `GET`/`HEAD`/`DELETE`
    `/api/v4/orchestrations/tasks/{run_id}`, and `GET`/`HEAD`
    `/api/v4/orchestrations/tasks/{run_id}/events`.
  - `routes/router.rs` (11 endpoints: 7 reads + 4 writes): `GET`/`HEAD` `/api/v4/router`,
    `/router/{worker-model,instructions,watchdog,portfolio,owner-delegation,owner-delegation/history}`,
    `POST /api/v4/router/instructions/{cancel,pause,resume}`, and
    `POST /api/v4/router/worker-model` (null clears + `workerThinkingDepth` via CAS;
    non-null model names fall through for route admission).
  - `routes/artifacts.rs` (5 endpoints: 3 reads + 2 writes): `GET`/`HEAD`
    `/api/v4/artifacts{,/{id},/{id}/versions}`, `POST /api/v4/artifacts/{id}/pin`, and
    `DELETE /api/v4/artifacts/{id}`.
  - `routes/paper.rs` (20 endpoints: 9 reads + 11 writes): `GET`/`HEAD`/`POST`
    `/api/v4/paper-folders`, `PUT`/`DELETE` `/api/v4/paper-folders/{id}`,
    `POST /api/v4/paper-folders/reorder`, `GET`/`HEAD` `/api/v4/paper/library{,/summaries}`,
    `GET`/`HEAD`/`PUT`/`DELETE` `/api/v4/paper/library/{id}`, `GET`/`HEAD`/`POST`
    `/api/v4/paper/notes`, `PATCH`/`DELETE` `/api/v4/paper/notes/{id}`,
    `GET`/`HEAD` `/api/v4/paper/review/venues`, `/paper/podcast/script`,
    `/paper/podcast/audio/{hash}/{mode}/{lang}/{voice}` (conditional/Range raw audio),
    `POST /api/v4/paper/{translate/cache,report/cache,library/prune-broken}`.
  - `routes/myday.rs` (9 endpoints: 2 reads + 7 writes): `GET`/`HEAD` `/api/v4/myday/requests`,
    `GET`/`HEAD`/`POST` `/api/v4/myday/goals`, `PATCH /api/v4/myday/goals/{id}`,
    `POST /goals/{id}/items`, `PATCH`/`DELETE` `/goals/{id}/items/{item_id}`,
    `POST /goals/{id}/suggestions`, and `DELETE /goals/{id}/link`.
  - `routes/optimizer.rs` (3 endpoints: 2 reads + 1 write): `GET`/`HEAD`
    `/api/v4/optimizer/proposals{,/{id}}`, and `POST /api/v4/optimizer/proposals/{id}/reject`.
  - `routes/daily_report.rs` (2 endpoints: 2 reads): `GET`/`HEAD`
    `/api/v4/daily-report/conv-count/{date}` and `/api/v4/daily-report/{date}`.
  - `routes/webhooks.rs` (2 endpoints: 1 read + 1 write): `GET`/`HEAD` `/api/v4/webhooks`
    and `DELETE /api/v4/webhooks/{sub_id}` (`POST /webhooks` stays proxied).
  - `routes/browser.rs` (2 endpoints: 1 read + 1 write): `GET`/`HEAD`/`PUT`
    `/api/v4/browser/access` (`grant` / new `write_grants` fall through).
  - `routes/oauth.rs` (2 endpoints: 1 read + 1 write): `GET`/`HEAD`/`POST`
    `/api/v4/oauth/egress-agent` (falls through on recent desktop poll presence).
  - `routes/slides.rs` (2 endpoints: 2 reads): `GET`/`HEAD`
    `/api/v4/slides/{task_id}/file` and `/api/v4/slides/{task_id}/pages/{n}.png`
    (conditional/Range raw file serving).
  - `routes/motion.rs` (5 endpoints: 5 reads): `GET`/`HEAD`
    `/api/v4/motion/{shot-recipes,audio-contract,videos/{id}/file,videos/{id}/scenes,videos/{id}/scenes/{sid}/file}`.
  - `routes/media.rs` (4 endpoints: 3 reads + 1 write): `GET`/`HEAD`/`DELETE`
    `/api/v4/media/attachments/{id}`, `GET`/`HEAD` `/api/v4/media/attachments/{id}/source`,
    and `GET`/`HEAD` `/api/v4/videos/{id}`.
  - `routes/mobile.rs` (5 endpoints: 4 reads + 1 write): `GET`/`HEAD`
    `/api/v4/mobile/{android/apk,android,connect,client-report}` and
    `POST /api/v4/mobile/client-report`.
  - `routes/config_surface.rs` (5 endpoints: 4 reads + 1 write): `GET`/`HEAD`
    `/api/v4/private-hosts`, `POST /api/v4/database/preferences`, `GET`/`HEAD`
    `/api/v4/update/lifecycle-approvals{,/{id}}`, and `GET`/`HEAD` `/api/v4/audio/capabilities`.
  - `routes/research.rs` (11 endpoints: 11 reads): `GET`/`HEAD`
    `/api/v4/research/{lookup,list,workspace,records,records/{id},actions/unfinished,actions/{id}/terminal,actions/{id}/observations,actions/{id}/effects,actions/{id}/model-calls,actions/{id}/observations/{ordinal}/original}`
    (active/recoverable records fall through for `_research_runtime`).
  - `routes/logs.rs` (5 endpoints: 2 reads + 3 writes): `GET`/`HEAD`
    `/api/v4/logs/{aggregates,digest}`, `POST /api/v4/messages/extract-file-changes{,/batch}`,
    and `POST /api/v4/text/detect-language`.
  - `routes/skills.rs` (8 endpoints: 4 reads + 4 writes): `GET`/`HEAD`
    `/api/v4/skills`, `/skills/catalog`, `/skills/{id}/files`, `/skills/{id}/env`,
    `DELETE /api/v4/skills/{id}/env/{env_name}`, `POST /api/v4/skills/{id}/toggle`,
    `POST /api/v4/skills/{id}/scope`, and `DELETE /api/v4/skills/{id}`.
  - Cumulative native surface: **265 native API v4 endpoints** (**163 reads + 102 writes**)
    across **34 domain modules** (`meta`, `conversations`, `users`, `credentials`, `folders`,
    `memory`, `scheduler`, `model_routing`, `tasks`, `projects`, `swarm`, `knowledge`,
    `billing`, `devices`, `channels`, `automations`, `orchestrations`, `router`,
    `artifacts`, `paper`, `myday`, `optimizer`, `daily_report`, `webhooks`, `browser`,
    `oauth`, `slides`, `motion`, `media`, `mobile`, `config_surface`, `research`,
    `logs`, `skills`). Claimed mutations that return `None` for dynamic fallthrough
    transparently forward the buffered body to `FrontHost::proxy_parts`.
    `v4_conditional_read_response` escapes non-ASCII JSON code points (`\uXXXX` /
    surrogate pairs) before hashing weak ETags to match Quart's
    `DefaultJSONProvider(ensure_ascii=True)` byte-for-byte.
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
