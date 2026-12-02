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
  - `routes/meta.rs` (3 endpoints: 3 reads): `GET`/`HEAD` `/api/v4/meta` (contract
    constants from `contracts/api_v4.yaml` + `tofu_storage_client::contract()`),
    `GET`/`HEAD` `/api/v4/auth/mode` (`credential.exists` + `auth_mode.rs` +
    conditional weak `ETag`), and public `GET`/`HEAD` `/api/v4/openapi.json`.
  - `routes/conversations.rs` (40 endpoints: 18 reads + 22 writes): `GET`/`HEAD`
    `/api/v4/conversations` (owner-scoped catalog page, strong `ETag`, `X-Total-Count`,
    `Cache-Control: private, max-age=5`, best-effort `worker_job.active.list` busy
    projection, optional `prefetch`), `GET`/`HEAD` `/api/v4/conversations/search`,
    `GET`/`HEAD` `/api/v4/conversations/{id}` (single conversation read with
    complete-read windowed fallback + conditional weak `ETag`), `GET`/`HEAD`
    `/api/v4/conversations/{id}/preview`, `/export` (`format=markdown` native;
    `format=text` falls through), `/sync` (idle/settled snapshot native;
    active/refs/autoTranslate falls through), `/messages/by-id/{msg_id}/activity`,
    `/compactions`, `/compactions/{archive_id}` (`download=true` falls through),
    `/turns/rounds`, `/turns/history` (`segmentPayload=full` natively;
    `segmentPayload=refs` proxied), `/turns/{turnId}`, `/turns/{tid}/tool-results/{round}`,
    `/turns/{tid}/images/{idx}` (strong ETag + immutable PNG/JPEG/GIF/WEBP serving),
    `/turns/{tid}/tool-effects/{op_id}`, `GET`/`HEAD` `/api/v4/chat/queue/{conv_id}`,
    `/chat/autopilot/report`, and `/chat/flow-trace/{taskId}` (persisted/idle native),
    plus native CRUD mutations `PATCH /api/v4/conversations/{id}/title`,
    `PATCH /api/v4/conversations/{id}/settings`, `POST /api/v4/conversations/{config,settings}/resolve`,
    `PATCH /api/v4/conversations/{id}/settings/resolve`,
    `PATCH /api/v4/chat/tool-state/{conv_id}`, `POST /api/v4/conversations/branches/classify`,
    `DELETE /api/v4/conversations/{id}` (falls through when an active durable worker
    job exists; otherwise executes `conversation.delete`, best-effort cancels desktop
    device waits, and emits `ConversationWakeBroker` + `PushHub` `conv_changed` wakes),
    `POST /api/v4/conversations/{id}/restore`, `POST /api/v4/conversations/{id}/clone`,
    `DELETE /api/v4/chat/queue/{conv_id}/{queue_id}`, `DELETE /api/v4/chat/queue/{conv_id}`,
    `POST /api/v4/chat/autopilot/{arm,disarm}` (idle fast-path native; active falls through),
    `DELETE /api/v4/conversations/{id}/compact/scheduled/{request_id}`, and raw
    `conversation-sync/v3` mutations `POST /api/v4/conversations/{id}/turns/delete`,
    `PATCH /api/v4/conversations/{id}/turns/{tid}`,
    `POST /api/v4/conversations/{id}/turns/settled`,
    `POST /api/v4/conversations/{id}/turns/{tid}/perception`,
    `POST /api/v4/conversations/{id}/turns/{tid}/lanes`,
    `DELETE /api/v4/conversations/{id}/turns/{tid}/lanes/{lid}`, and
    `DELETE /api/v4/conversations/{id}/queue/{qid}` (queue deletes fall through when a
    queued row carries a live `attemptId` or an active worker job exists).
  - `routes/users.rs` (9 endpoints: 4 reads + 5 writes): `GET`/`HEAD` `/api/v4/users/me`
    (principal & tenant user introspection via `tenant.user.get`), `POST /api/v4/users/logout`
    (clears session cookie), `GET`/`HEAD` `/api/v4/users` (admin tenant listing via
    `tenant.user.list`), `GET`/`HEAD` `/api/v4/users/{id}`, `PATCH /api/v4/users/{id}`,
    `POST /api/v4/users/{id}/keys`, and owner-scoped UI language mirror
    `GET`/`HEAD` / `POST` / `PUT` `/api/v4/users/me/ui-language`. Signup/login
    (`POST /api/v4/users/{signup,login}`) and `POST /api/v4/users` stay proxied.
  - `routes/credentials.rs` (7 endpoints: 4 reads + 3 writes): `GET`/`HEAD` `/api/v4/keys/whoami`,
    `GET`/`HEAD` & `POST` `/api/v4/keys`, `GET`/`HEAD` / `PATCH` / `DELETE`
    `/api/v4/keys/{key_id}`, and `GET`/`HEAD` `/api/v4/credentials` (metadata listing
    over local vault). Local Fernet vault mutations (`POST`/`PUT`/`DELETE /api/v4/credentials*`)
    stay proxied.
  - `routes/folders.rs` (5 endpoints: 1 read + 4 writes): `GET`/`HEAD` `/api/v4/folders`,
    `POST /api/v4/folders`, `PUT /api/v4/folders/{folder_id}`,
    `DELETE /api/v4/folders/{folder_id}`, and `POST /api/v4/folders/reorder`.
  - `routes/memory.rs` (12 endpoints: 5 reads + 7 writes): `GET`/`HEAD`/`POST`
    `/api/v4/memory`, `GET`/`HEAD`/`PUT`/`DELETE` `/api/v4/memory/{memory_id}`,
    `POST /api/v4/memory/{memory_id}/toggle`, `POST /api/v4/memory/merge`,
    `GET`/`HEAD`/`POST` `/api/v4/memory/actions/clear` (403 in multi-user mode),
    `GET`/`HEAD`/`POST` `/api/v4/conversations/{conv_id}/working-facts`, and
    `GET`/`HEAD` `/api/v4/conversations/{conv_id}/working-facts/consumers`.
  - `routes/user_context.rs` (11 endpoints: 4 reads + 7 writes): `GET`/`HEAD`/`PUT`/`POST`
    `/api/v4/context`, `PUT`/`DELETE` `/api/v4/context/{item_id}`,
    `POST /api/v4/context/changes/{change_id}/undo`, `GET`/`HEAD`/`PUT` `/api/v4/profile`,
    `POST /api/v4/profile/pending/{pending_id}`, `GET`/`HEAD` `/api/v4/owner-memory`, and
    `GET`/`HEAD` `/api/v4/owner-memory/{item_id}` (`?conversation_id=` falls through).
  - `routes/scheduler.rs` (9 endpoints: 6 reads + 3 writes): `GET`/`HEAD` `/api/v4/scheduler/tasks`,
    `GET`/`HEAD` & `DELETE` `/api/v4/scheduler/tasks/{id}`, `GET`/`HEAD`
    `/api/v4/scheduler/tasks/{id}/poll-log`, `GET`/`HEAD` `/api/v4/scheduler/proactive/status`,
    `POST /api/v4/scheduler/tasks/{id}/{pause,resume}`, `GET`/`HEAD` `/api/v4/timer/list`,
    and `GET`/`HEAD` `/api/v4/timer/{id}/status`.
  - `routes/model_routing.rs` (4 endpoints: 4 reads): `GET`/`HEAD` `/api/v4/model-routing`,
    `GET`/`HEAD` `/api/v4/providers`, `GET`/`HEAD` `/api/v4/providers/{id}`, and
    `GET`/`HEAD` `/api/v4/conversations/{conv_id}/diagnostic`.
  - `routes/tasks.rs` (8 endpoints: 8 reads): `GET`/`HEAD` `/api/v4/tasks/by-conv/{conv_id}`,
    `/tasks/conv-wire/{conv_id}` (idle/settled fast-path), `/tasks/{task_id}`,
    `/tasks/{task_id}/events`, `/tasks/{task_id}/trace`, `/tasks/{task_id}/requests`,
    `/tasks/{task_id}/requests/{round_num}`, and `/tasks/{task_id}/raw-archives/{archive_id}/{part}`.
  - `routes/projects.rs` (37 endpoints: 22 reads + 15 writes): `GET`/`HEAD`/`POST`/`DELETE`
    `/api/v4/project/recent`, `POST /api/v4/project/recent/relink`,
    `POST /api/v4/project/git-root-hint`, `POST /api/v4/project/{browse,mkdir}`,
    `GET`/`HEAD` `/api/v4/project/{board,feed,charter}`,
    `POST /api/v4/project/charter/decision/promote`, `GET`/`HEAD`
    `/api/v4/project/brain/{status,summary,watch,checkers}`,
    `POST /api/v4/project/brain/watch/{add,update,delete}`,
    `POST /api/v4/project/brain/checkers/register`, `GET`/`HEAD`
    `/api/v4/project/coordination{,/conversations,/reports,/messages,/budget,/progress,/progress/history,/deliverables,/assignments,/scope-changes,/responsibilities,/responsibilities/read,/shared-files,/batches}`,
    and `POST /api/v4/project/coordination/{bind,create,reports/read,report-links}`.
  - `routes/swarm.rs` (3 endpoints: 3 reads): `GET`/`HEAD` `/api/v4/swarm/config`,
    `/swarm/status/{task_id}`, and `/agents/swarm/status/{task_id}`.
  - `routes/knowledge.rs` (7 endpoints: 4 reads + 3 writes): `GET`/`HEAD` `/api/v4/knowledge`,
    `/knowledge/activity`, `/knowledge/documents/{id}/content`, `/knowledge/assets/{id}`,
    `POST /api/v4/knowledge/{settings,search}`, and `DELETE /api/v4/knowledge/documents/{id}`.
  - `routes/billing.rs` (9 endpoints: 4 reads + 5 writes): `GET`/`HEAD`
    `/api/v4/billing/{wallet,ledger,redeem-codes,payments}`,
    `POST /api/v4/billing/{redeem,deposit,debit,redeem-codes}`, and
    `PUT /api/v4/billing/pricing`.
  - `routes/devices.rs` (13 endpoints: 8 reads + 5 writes): `GET`/`HEAD`
    `/api/v4/devices/{defaults,permissions}`, `/desktop/{device-waits,nodes,devices,client-diag,build}`,
    `GET`/`HEAD` `/api/v4/desktop/download/{filename}`, `POST /api/v4/desktop/device-waits/{wait_id}/cancel`,
    `POST /api/v4/desktop/{pair-code,token,client-diag}`, and `DELETE /api/v4/desktop/token/{key_id}`.
  - `routes/channels.rs` (18 endpoints: 12 reads + 6 writes): `GET`/`HEAD`
    `/api/v4/channels/{github,wecom,qq,wechat}`, `GET`/`HEAD`/`PUT`
    `/api/v4/channels/{dx,github,wecom,qq,wechat}/threads*`, `GET`/`HEAD`
    `/api/v4/channels/{outbox,outbox/{id}/attachments/{idx},audit}`, and
    `POST /api/v4/channels/outbox/{item_id}/discard`.
  - `routes/automations.rs` (15 endpoints: 9 reads + 6 writes): `GET`/`HEAD`
    `/api/v4/automations/{actions,skill-source,definitions,definitions/{id},definitions/{id}/runs,runs/{id},projects,projects/{id},conversations/{conv_id}/attempts/{attempt_id}/presentations}`,
    plus `POST /api/v4/automations/definitions/{id}/{pause,runs}`,
    `DELETE /api/v4/automations/definitions/{id}`, `PUT /api/v4/automations/projects`,
    and `POST /api/v4/automations/runs/{id}/{cancel,approve}`.
  - `routes/orchestrations.rs` (10 endpoints: 7 reads + 3 writes): `GET`/`HEAD`
    `/api/v4/orchestrations{,/authoring-contract,/builtin/{name},/{id},/tasks,/tasks/{run_id},/tasks/{run_id}/events}`,
    `DELETE /api/v4/orchestrations/{id}`, `DELETE /api/v4/orchestrations/tasks/{run_id}`,
    and `POST /api/v4/orchestrations/layout`.
  - `routes/router.rs` (16 endpoints: 8 reads + 8 writes): `GET`/`HEAD` `/api/v4/router`,
    `/router/{worker-model,instructions,watchdog,portfolio,projects,owner-delegation,owner-delegation/history}`,
    and `POST /api/v4/router/{instructions/{cancel,pause,resume},worker-model,session-model,watchdog/review,portfolio/review,questions/confirm-default}`.
  - `routes/artifacts.rs` (8 endpoints: 4 reads + 4 writes): `GET`/`HEAD`
    `/api/v4/artifacts{,/{id},/{id}/versions,/{id}/review}`,
    `POST /api/v4/artifacts/{id}/{pin,review}`, `POST /api/v4/artifacts/scan`, and
    `DELETE /api/v4/artifacts/{id}`.
  - `routes/paper.rs` (31 endpoints: 11 reads + 20 writes): `GET`/`HEAD`/`POST`
    `/api/v4/paper-folders`, `PUT`/`DELETE` `/api/v4/paper-folders/{id}`,
    `POST /api/v4/paper-folders/reorder`, `GET`/`HEAD` `/api/v4/paper/library{,/summaries}`,
    `GET`/`HEAD`/`PUT`/`DELETE` `/api/v4/paper/library/{id}`, `GET`/`HEAD`/`POST`
    `/api/v4/paper/notes`, `PATCH`/`DELETE` `/api/v4/paper/notes/{id}`,
    `GET`/`HEAD` `/api/v4/paper/{review/venues,podcast/status,podcast/script,podcast/audio/{hash}/{mode}/{lang}/{voice},report/export,builds/{doc}/{build}/artifacts/{name}}`,
    and `POST /api/v4/paper/{translate/cache,report/cache,library/prune-broken,documents/overleaf/remove,documents/research/open,documents/{id}/reading,documents/source,documents/select,documents/open,documents/discover,builds/{doc}/{build}/viewers}`.
  - `routes/myday.rs` (10 endpoints: 2 reads + 8 writes): `GET`/`HEAD` `/api/v4/myday/requests`,
    `GET`/`HEAD`/`POST` `/api/v4/myday/goals`, `PATCH /api/v4/myday/goals/{id}`,
    `POST /goals/{id}/items`, `PATCH`/`DELETE` `/goals/{id}/items/{item_id}`,
    `POST /goals/{id}/suggestions`, and `POST`/`DELETE` `/goals/{id}/link`.
  - `routes/optimizer.rs` (5 endpoints: 2 reads + 3 writes): `GET`/`HEAD`
    `/api/v4/optimizer/proposals{,/{id}}`, and `POST /api/v4/optimizer/proposals/{id}/{approve,reject,revert}`.
  - `routes/daily_report.rs` (10 endpoints: 3 reads + 7 writes): `GET`/`HEAD`
    `/api/v4/daily-report/{conv-count/{date},status/{date},{date}}`,
    `PATCH /api/v4/daily-report/{task-status,todo-toggle,inherited-todo-toggle}`,
    `POST`/`DELETE` `/api/v4/daily-report/task`, and `POST`/`DELETE`
    `/api/v4/daily-report/inherited-todo`.
  - `routes/webhooks.rs` (2 endpoints: 1 read + 1 write): `GET`/`HEAD` `/api/v4/webhooks`
    and `DELETE /api/v4/webhooks/{sub_id}`.
  - `routes/browser.rs` (4 endpoints: 3 reads + 1 write): `GET`/`HEAD`/`PUT`
    `/api/v4/browser/access`, `GET`/`HEAD` `/api/v4/browser/{clients,credit-hub-quota}`.
  - `routes/oauth.rs` (2 endpoints: 1 read + 1 write): `GET`/`HEAD`/`POST`
    `/api/v4/oauth/egress-agent`.
  - `routes/oauth_accounts.rs` (3 endpoints: 3 reads): `GET`/`HEAD`
    `/api/v4/oauth/{subscriptions,accounts,usage}` (admin scope).
  - `routes/slides.rs` (2 endpoints: 2 reads): `GET`/`HEAD`
    `/api/v4/slides/{task_id}/file` and `/api/v4/slides/{task_id}/pages/{n}.png`.
  - `routes/motion.rs` (5 endpoints: 5 reads): `GET`/`HEAD`
    `/api/v4/motion/{shot-recipes,audio-contract,videos/{id}/file,videos/{id}/scenes,videos/{id}/scenes/{sid}/file}`.
  - `routes/media.rs` (4 endpoints: 3 reads + 1 write): `GET`/`HEAD`/`DELETE`
    `/api/v4/media/attachments/{id}`, `GET`/`HEAD` `/api/v4/media/attachments/{id}/source`,
    and `GET`/`HEAD` `/api/v4/videos/{id}`.
  - `routes/mobile.rs` (7 endpoints: 6 reads + 1 write): `GET`/`HEAD`
    `/api/v4/mobile/{android/apk,android,android/link,connect,connect/link,client-report}`
    (pure-Rust ISO/IEC 18004 QR PNG encoder) and `POST /api/v4/mobile/client-report`.
  - `routes/config_surface.rs` (6 endpoints: 4 reads + 2 writes): `GET`/`HEAD`
    `/api/v4/private-hosts`, `POST /api/v4/database/preferences`, `GET`/`HEAD`
    `/api/v4/update/lifecycle-approvals{,/{id}}`,
    `POST /api/v4/update/lifecycle-approvals/{id}/decide`, and
    `GET`/`HEAD` `/api/v4/audio/capabilities`.
  - `routes/research.rs` (12 endpoints: 12 reads): `GET`/`HEAD`
    `/api/v4/research/{lookup,list,workspace,records,records/{id},actions/unfinished,actions/{id}/terminal,actions/{id}/observations,actions/{id}/effects,actions/{id}/model-calls,actions/{id}/observations/{ordinal}/original,manuscript/source.zip}`.
  - `routes/logs.rs` (7 endpoints: 3 reads + 4 writes): `GET`/`HEAD`
    `/api/v4/logs/{aggregates,digest,diagnostics}`, `POST /api/v4/logs/clean`,
    `POST /api/v4/messages/extract-file-changes{,/batch}`, and
    `POST /api/v4/text/detect-language`.
  - `routes/skills.rs` (8 endpoints: 4 reads + 4 writes): `GET`/`HEAD`
    `/api/v4/skills{,/catalog,/{id}/files,/{id}/env}`, `DELETE /api/v4/skills/{id}/env/{env_name}`,
    `POST /api/v4/skills/{id}/{toggle,scope}`, and `DELETE /api/v4/skills/{id}`.
  - `routes/capabilities.rs` (2 endpoints: 2 reads): `GET`/`HEAD`
    `/api/v4/system-prompt/{default,blocks}`.
  - `routes/uploads.rs` (1 endpoint: 1 read): `GET`/`HEAD` `/api/v4/images/models`.
  - `routes/translate.rs` (1 endpoint: 1 read): `GET`/`HEAD` `/api/v4/translate/previews/{conv_id}`.
  - `routes/adapter.rs` (1 endpoint: 1 read): `GET`/`HEAD` `/api/v4/adapter/status`.
  - `routes/providers.rs` (1 endpoint: 1 read): `GET`/`HEAD`
    `/api/v4/providers/{provider_id}/probe-cells/status`.
  - `routes/site_packs.rs` (2 endpoints: 1 read + 1 write): `GET`/`HEAD` `/api/v4/site-packs`
    and `DELETE /api/v4/site-packs/{pack_id}`.
  - `routes/auth_sources.rs` (5 endpoints: 2 reads + 3 writes): `GET`/`HEAD`/`POST`
    `/api/v4/auth-sources`, `DELETE /api/v4/auth-sources/{domain}`,
    `POST /api/v4/auth-sources/{domain}/toggle`, and `GET`/`HEAD`
    `/api/v4/auth-sources/{domain}/live-session`.
  - `routes/mcp.rs` (6 endpoints: 3 reads + 3 writes): `GET`/`HEAD`
    `/api/v4/mcp/{servers,tools,catalog}`, `POST /api/v4/mcp/servers`,
    `PUT /api/v4/mcp/servers/{name}/tools`, and `DELETE /api/v4/mcp/servers/{name}`.
  - `routes/client_support.rs` (2 endpoints: 2 writes): `POST /api/v4/client/crash-report`
    and `POST /api/v4/client/browser-reports`.
  - `routes/turn_review.rs` (2 endpoints: 1 read + 1 write): `GET`/`HEAD`/`POST`
    `/api/v4/conversations/{conversation_id}/turns/{turn_id}/review`.
  - `routes/proof.rs` (2 endpoints: 1 read + 1 write): `GET`/`HEAD`
    `/api/v4/tasks/{task_id}/proof` and `POST /api/v4/proof/verify`.
  - `routes/agents.rs` (1 endpoint: 1 write): `POST /api/v4/agents/memory/search`.
  - Cumulative native surface: **388 native API v4 endpoints** (**217 reads + 171 writes**)
    across **48 domain modules** (`adapter`, `agents`, `artifacts`, `auth_sources`,
    `automations`, `billing`, `browser`, `capabilities`, `channels`, `client_support`,
    `config_surface`, `conversations`, `credentials`, `daily_report`, `devices`,
    `folders`, `knowledge`, `logs`, `mcp`, `media`, `memory`, `meta`, `mobile`,
    `model_routing`, `motion`, `myday`, `oauth`, `oauth_accounts`, `optimizer`,
    `orchestrations`, `paper`, `projects`, `proof`, `providers`, `research`, `router`,
    `scheduler`, `site_packs`, `skills`, `slides`, `swarm`, `tasks`, `translate`,
    `turn_review`, `uploads`, `user_context`, `users`, `webhooks`). Claimed mutations
    that return `None` for dynamic fallthrough transparently forward the buffered body
    to `FrontHost::proxy_parts`. `v4_conditional_read_response` escapes non-ASCII JSON
    code points (`\uXXXX` / surrogate pairs) before hashing weak ETags to match Quart's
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
`tests/native_routes.rs`, `tests/native_routes_wave2.rs`,
`tests/native_routes_wave3.rs`, `tests/native_routes_wave4.rs`,
`tests/native_routes_wave5.rs`, `tests/proxy.rs`) pin
wire parity alongside the live `tests/blackbox` differential gate.
