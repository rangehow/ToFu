# Native HTTP/SSE/WS front door

## Scope

`packages/tofu-front-rs/host/` owns the Rust front-door host:
listener bind, local `/healthz`, checkout static assets (`GET`/`HEAD`,
contract `Cache-Control`, public root static routes, non-blocking `tokio::fs`,
conditional `ETag`/`Last-Modified` (`304 Not Modified`), single byte-range
`Accept-Ranges`/`Range`/`If-Range` (`206 Partial Content` / `416 Range Not
Satisfiable` with `no-store`) via `static_http.rs`, and fail-closed `no-store`
errors), native storage-backed conversation SSE ownership
(`/api/v4/conversation-events` and `/api/v4/conversations/{id}/events` via
`conversation_sse.rs`), fail-closed local routing for unclaimed paths, the
optional native
`/api/push` path, signed client-peer and principal proxy claims, credential
transport selection (`credential.rs`), resolved auth state / scope vocabulary
(`auth.rs`), and RFC 7807 `application/problem+json` v4 gate errors.

`packages/tofu-front-rs/push/` owns the standalone push socket library.

## Current route state (2026-12-05)

The retired Python host is gone. Every documented `/api/v4` endpoint in
`contracts/api_endpoint_index_v1.json` is answered by this crate:
`tests/native_routes_wave7.rs::audit_endpoint_coverage_inventory` reports
`native==total_v4`, currently `739/739` (`306` reads, `433` writes), `claimed_none=0`, `unmigrated=0`. Operations that need a
live execution owner now return a typed `409`/`503` conflict (for example
`execution_operation_unsupported`, `motion_runtime_unavailable`,
`orchestration_runtime_unavailable`, `channel_runtime_unavailable`) instead of
falling through to a missing upstream. Any older per-route wording below that
says a path "falls through" or is "proxied to Python" is historical; the code
and the audit test are authoritative.

## Boundaries

- `FrontHost` owns `/api/v4/conversation-events`,
  `/api/v4/conversations/{id}/events`, and the native Rust HTTP domain router
  (`routes/mod.rs`, mounted AFTER `AuthGate` and BEFORE `proxy()`) whenever
  `TOFU_STORAGE_CONNECTION_FILE` attaches a `StorageV2Client` (sharing one
  storage client pool across `StorageAuth`, `ConversationSse`, and
  `NativeRoutes`); without a storage connection those routes stay transparently
  proxied to the upstream application.
- `RequestGate` is the composition-level capability seam (`FrontHost::
  with_request_gate`). It runs after authentication and before conversation
  SSE/native routes, and a `RequestRefusal` is rendered with the existing v4
  RFC 7807 / plain JSON / static error conventions. No gate is installed by
  default. The Rust-only `packages/tofu-server` composition installs one to
  fail closed with a typed `execution_host_unavailable` for resident task
  execution, instead of letting those paths fall through to `404` or `proxy()`.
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
    `/compactions`, `/compactions/{archive_id}` (owner-scoped pre/post JSON downloads),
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
    `DELETE /api/v4/conversations/{id}/compact/scheduled/{request_id}`,
    `POST /api/v4/conversations/{id}/compact` (protected scheduled working-view compaction &
    empty/missing fast-path native; non-empty ordinary LLM summary falls through),
    `POST /api/v4/chat/{stdin-response,human-response,abort/{task_id},interrupt-command/{task_id},background-command/{task_id},autopilot/kick}`,
    and raw `conversation-sync/v3` routes `GET`/`HEAD` & `POST`
    `/api/v4/conversations/{id}/turns/{tid}/usage-recovery`,
    `POST /api/v4/conversations/{id}/turns/delete`,
    `PATCH /api/v4/conversations/{id}/turns/{tid}`,
    `POST /api/v4/conversations/{id}/turns/settled`,
    `POST /api/v4/conversations/{id}/turns/{tid}/perception`,
    `POST /api/v4/conversations/{id}/turns/{tid}/lanes`,
    `DELETE /api/v4/conversations/{id}/turns/{tid}/lanes/{lid}`, and
    `DELETE /api/v4/conversations/{id}/queue/{qid}` (queue deletes fall through when a
    queued row carries a live `attemptId` or an active worker job exists; 49 endpoints total:
    19 reads + 30 writes).
  - `routes/users.rs` (12 endpoints: 4 reads + 8 writes — 100% of `/api/v4/users*`):
    `GET`/`HEAD` `/api/v4/users/me`, `POST /api/v4/users/{signup,login,logout}` (PBKDF2-HMAC-SHA256
    password hashing & `Set-Cookie` session cookie minting/clearing), `GET`/`HEAD` & `POST`
    `/api/v4/users`, `GET`/`HEAD` & `PATCH` `/api/v4/users/{id}`, `POST /api/v4/users/{id}/keys`,
    and owner-scoped UI language mirror `GET`/`HEAD` / `POST` / `PUT` `/api/v4/users/me/ui-language`.
  - `routes/credentials.rs` (10 endpoints: 4 reads + 6 writes): `GET`/`HEAD` `/api/v4/keys/whoami`,
    `GET`/`HEAD` & `POST` `/api/v4/keys`, `GET`/`HEAD` / `PATCH` / `DELETE`
    `/api/v4/keys/{key_id}`, `GET`/`HEAD` & `POST` `/api/v4/credentials`,
    `DELETE /api/v4/credentials/{name}`, and `POST /api/v4/credentials/{name}/reveal`
    (pure-Rust FIPS-197 AES-128-CBC + HMAC-SHA256 Fernet vault via `routes/fernet.rs`).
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
  - `routes/scheduler.rs` (14 endpoints: 7 reads + 7 writes — 100% of `/api/v4/{scheduler,timer}*`):
    `GET`/`HEAD` `/api/v4/scheduler/tasks`, `GET`/`HEAD` & `DELETE` `/api/v4/scheduler/tasks/{id}`,
    `GET`/`HEAD` `/api/v4/scheduler/tasks/{id}/{poll-log,history}`,
    `GET`/`HEAD` `/api/v4/scheduler/proactive/status`,
    `POST /api/v4/scheduler/tasks/{id}/{pause,resume,trigger}`, `GET`/`HEAD` `/api/v4/timer/list`,
    `GET`/`HEAD` `/api/v4/timer/{id}/status`, and `POST /api/v4/timer/{id}/{cancel,check,trigger}`.
  - `routes/model_routing.rs` (4 endpoints: 4 reads): `GET`/`HEAD` `/api/v4/model-routing`,
    `GET`/`HEAD` `/api/v4/providers`, `GET`/`HEAD` `/api/v4/providers/{id}`, and
    `GET`/`HEAD` `/api/v4/conversations/{conv_id}/diagnostic`.
  - `routes/tasks.rs` (13 endpoints: 10 reads + 3 writes): `GET`/`HEAD` `/api/v4/tasks`,
    `/tasks/by-conv/{conv_id}`, `/tasks/conv-wire/{conv_id}`, `/tasks/{task_id}`,
    `/tasks/{task_id}/{events,stream,trace,requests,requests/{round_num},raw-archives/{archive_id}/{part}}`,
    `POST /api/v4/tasks/{task_id}/{abort,tool_result}`, and `DELETE /api/v4/tasks/{task_id}`.
  - `routes/projects.rs` (47 endpoints: 23 reads + 24 writes): `GET`/`HEAD`/`POST`/`DELETE`
    `/api/v4/project/recent`, `POST /api/v4/project/recent/relink`,
    `POST /api/v4/project/git-root-hint`, `POST /api/v4/project/{browse,mkdir}`,
    `GET`/`HEAD` `/api/v4/project/{board,feed,charter}`,
    `POST /api/v4/project/charter/decision/promote`, `GET`/`HEAD`
    `/api/v4/project/brain/{status,summary,watch,checkers}`,
    `POST /api/v4/project/brain/watch/{add,update,delete}`,
    `POST /api/v4/project/brain/checkers/register`, `GET`/`HEAD`
    `/api/v4/project/coordination{,/conversations,/reports,/messages,/budget,/progress,/progress/history,/deliverables,/assignments,/scope-changes,/responsibilities,/responsibilities/read,/shared-files,/batches}`,
    and `POST /api/v4/project/coordination/{bind,create,reports/read,report-links,responsibilities/{pause,cancel,reconcile},shared-files/{read,refresh,register}}`.
    The plural project-dispatch DAG surface also lives here: `GET`/`HEAD`
    `/api/v4/projects/topology-board?project_path=…` plus
    `POST /api/v4/projects/decisions/{decision_id}/resolve`,
    `POST /api/v4/projects/memos/{memo_id}/rework` and
    `POST /api/v4/projects/directives/{directive_id}/revoke`. Every mutation is
    one bounded head-CAS transaction in `src/project_dispatch_service.rs`
    (`MAX_HEAD_CAS_RETRIES = 8`, deterministic 3 ms × attempt backoff); the
    shared 15 s Tick (`spawn_sweeper`, started by `main.rs`) retires stale
    redline cards and re-queues stalled DAG workers. The committed transition's
    effects run only after the CAS wins, through the composed
    `DispatchEffectPort` (`NativeRoutes::with_dispatch_effects`): abort old
    workers, spawn new ones by `spawn_idempotency_key`, then one coordinator
    wake; without a port the response reports `dispatch_effect_port_unavailable`.
    Owner document: `docs/PROJECT_DISPATCH_DAG.md`.
  - `routes/swarm.rs` (5 endpoints: 3 reads + 2 writes): `GET`/`HEAD` `/api/v4/swarm/config`,
    `/swarm/status/{task_id}`, `/agents/swarm/status/{task_id}`,
    `POST /api/v4/swarm/abort/{task_id}`, and `POST /api/v4/swarm/runs/{swarm_id}/agents/{agent_id}/stop`.
  - `routes/knowledge.rs` (7 endpoints: 4 reads + 3 writes): `GET`/`HEAD` `/api/v4/knowledge`,
    `/knowledge/activity`, `/knowledge/documents/{id}/content`, `/knowledge/assets/{id}`,
    `POST /api/v4/knowledge/{settings,search}`, and `DELETE /api/v4/knowledge/documents/{id}`.
  - `routes/billing.rs` (9 endpoints: 4 reads + 5 writes): `GET`/`HEAD`
    `/api/v4/billing/{wallet,ledger,redeem-codes,payments}`,
    `POST /api/v4/billing/{redeem,deposit,debit,redeem-codes}`, and
    `PUT /api/v4/billing/pricing`.
  - `routes/devices.rs` (21 endpoints: 10 reads + 11 writes): `GET`/`HEAD`
    `/api/v4/devices/{defaults,permissions}`, `/desktop/{status,streams/{cmd_id},device-waits,nodes,devices,client-diag,build,download/{filename}}`,
    `PATCH`/`DELETE` `/api/v4/desktop/nodes/{id}`, `POST /api/v4/desktop/nodes/{id}/{confirm,reject}`,
    `PUT /api/v4/devices/{defaults,{id}/ceiling}`, `POST /api/v4/desktop/device-waits/{wait_id}/cancel`,
    `POST /api/v4/desktop/{pair-code,token,client-diag}`, and `DELETE /api/v4/desktop/token/{key_id}`.
  - `routes/channels.rs` (23 endpoints: 12 reads + 11 writes): `GET`/`HEAD`/`PUT`
    `/api/v4/channels/{github,wecom,qq,wechat}`, `GET`/`HEAD`/`PUT`
    `/api/v4/channels/{dx,github,wecom,qq,wechat}/threads*`, `GET`/`HEAD`
    `/api/v4/channels/{outbox,outbox/{id}/attachments/{idx},audit}`, and
    `POST /api/v4/channels/outbox/{item_id}/{approve,discard}`.
  - `routes/automations.rs` (16 endpoints: 9 reads + 7 writes): `GET`/`HEAD`
    `/api/v4/automations/{actions,skill-source,definitions,definitions/{id},definitions/{id}/runs,runs/{id},projects,projects/{id},conversations/{conv_id}/attempts/{attempt_id}/presentations}`,
    `PUT /api/v4/automations/skill-source`, `POST /api/v4/automations/definitions/{id}/{pause,runs}`,
    `DELETE /api/v4/automations/definitions/{id}`, `PUT /api/v4/automations/projects`,
    and `POST /api/v4/automations/runs/{id}/{cancel,approve}`.
  - `routes/orchestrations.rs` (16 endpoints: 8 reads + 8 writes): `GET`/`HEAD`
    `/api/v4/orchestrations{,/authoring-contract,/builtin/{name},/{id},/tasks,/tasks/{run_id},/tasks/{run_id}/events,/run/poll/{task_id}}`,
    `DELETE /api/v4/orchestrations/{id}`, `DELETE /api/v4/orchestrations/tasks/{run_id}`,
    `POST /api/v4/orchestrations/{layout,tasks/{run_id}/{abort,resume},run/{abort/{task_id},human-approve,human-input}}`.
  - `routes/router.rs` (18 endpoints: 8 reads + 10 writes): `GET`/`HEAD` `/api/v4/router`,
    `/router/{worker-model,instructions,watchdog,portfolio,projects,owner-delegation,owner-delegation/history}`,
    and `POST /api/v4/router/{watchdog,owner-delegation,instructions/{cancel,pause,resume},worker-model,session-model,watchdog/review,portfolio/review,questions/confirm-default}`.
  - `routes/artifacts.rs` (8 endpoints: 4 reads + 4 writes): `GET`/`HEAD`
    `/api/v4/artifacts{,/{id},/{id}/versions,/{id}/review}`,
    `POST /api/v4/artifacts/{id}/{pin,review}`, `POST /api/v4/artifacts/scan`, and
    `DELETE /api/v4/artifacts/{id}`.
  - `routes/paper.rs` (51 endpoints: 19 reads + 32 writes): `GET`/`HEAD`/`POST`
    `/api/v4/paper-folders`, `PUT`/`DELETE` `/api/v4/paper-folders/{id}`,
    `POST /api/v4/paper-folders/reorder`, `GET`/`HEAD` `/api/v4/paper/library{,/summaries}`,
    `GET`/`HEAD`/`PUT`/`DELETE` `/api/v4/paper/library/{id}`, `GET`/`HEAD`/`POST`
    `/api/v4/paper/notes`, `PATCH`/`DELETE` `/api/v4/paper/notes/{id}`,
    `GET`/`HEAD` `/api/v4/paper/{review/venues,podcast/{status,script,poll,audio/{hash}/{mode}/{lang}/{voice}},video/lookup,translate/{pdf/status,poll},report/{poll,export},qa/poll,recommend/poll,deepen/poll/{task_id},builds/{doc}/{build}/artifacts/{name}}`,
    and `POST /api/v4/paper/{translate/{cache,lookup,abort/{task_id}},report/{cache,lookup,abort/{task_id}},podcast/{lookup,abort/{task_id}},qa/abort/{task_id},deepen/abort/{task_id},recommend/abort,library/prune-broken,documents/overleaf/remove,documents/research/open,documents/{id}/reading,documents/source,documents/select,documents/open,documents/discover,builds/{doc}/{build}/{viewers,location,location/inverse,layout}}`
    (pure-Rust RFC 1951/1952 gunzip SyncTeX & layout via `routes/deflate.rs`).
  - `routes/myday.rs` (10 endpoints: 2 reads + 8 writes): `GET`/`HEAD` `/api/v4/myday/requests`,
    `GET`/`HEAD`/`POST` `/api/v4/myday/goals`, `PATCH /api/v4/myday/goals/{id}`,
    `POST /goals/{id}/items`, `PATCH`/`DELETE` `/goals/{id}/items/{item_id}`,
    `POST /goals/{id}/suggestions`, and `POST`/`DELETE` `/goals/{id}/link`.
  - `routes/optimizer.rs` (5 endpoints: 2 reads + 3 writes): `GET`/`HEAD`
    `/api/v4/optimizer/proposals{,/{id}}`, and `POST /api/v4/optimizer/proposals/{id}/{approve,reject,revert}`.
  - `routes/daily_report.rs` (14 endpoints: 4 reads + 10 writes): `GET`/`HEAD`
    `/api/v4/daily-report/{conv-count/{date},status/{date},calendar/{year}/{month},{date}}`,
    `POST /api/v4/daily-report{,/backfill/{date},/generate}`,
    `PATCH /api/v4/daily-report/{task-status,todo-toggle,inherited-todo-toggle}`,
    `POST`/`DELETE` `/api/v4/daily-report/task`, and `POST`/`DELETE`
    `/api/v4/daily-report/inherited-todo`.
  - `routes/webhooks.rs` (2 endpoints: 1 read + 1 write): `GET`/`HEAD` `/api/v4/webhooks`
    and `DELETE /api/v4/webhooks/{sub_id}`.
  - `routes/browser.rs` (7 endpoints: 6 reads + 1 write): `GET`/`HEAD`/`PUT`
    `/api/v4/browser/access`, `GET`/`HEAD` `/api/v4/browser/{clients,credit-hub-quota,adapters,status,test}`.
  - `routes/oauth.rs` (3 endpoints: 2 reads + 1 write): `GET`/`HEAD`/`POST`
    `/api/v4/oauth/egress-agent`, and `GET`/`HEAD` `/api/v4/oauth/antigravity`.
  - `routes/oauth_accounts.rs` (5 endpoints: 5 reads): `GET`/`HEAD`
    `/api/v4/oauth/{subscriptions,accounts,accounts/flows/{flow_id},usage,usage/quotas}` (admin scope).
  - `routes/slides.rs` (2 endpoints: 2 reads): `GET`/`HEAD`
    `/api/v4/slides/{task_id}/file` and `/api/v4/slides/{task_id}/pages/{n}.png`.
  - `routes/motion.rs` (11 endpoints: 6 reads + 5 writes): `GET`/`HEAD`
    `/api/v4/motion/{shot-recipes,audio-contract,videos/poll/{task_id},videos/{id}/file,videos/{id}/scenes,videos/{id}/scenes/{sid}/file}`,
    and `POST /api/v4/motion/videos/{abort/{task_id},{id}/scenes/{sid}/{regen,edit,revert},{id}/subtitle-style}`.
  - `routes/media.rs` (4 endpoints: 3 reads + 1 write): `GET`/`HEAD`/`DELETE`
    `/api/v4/media/attachments/{id}`, `GET`/`HEAD` `/api/v4/media/attachments/{id}/source`,
    and `GET`/`HEAD` `/api/v4/videos/{id}`.
  - `routes/mobile.rs` (7 endpoints: 6 reads + 1 write): `GET`/`HEAD`
    `/api/v4/mobile/{android/apk,android,android/link,connect,connect/link,client-report}`
    (pure-Rust ISO/IEC 18004 QR PNG encoder) and `POST /api/v4/mobile/client-report`.
  - `routes/config_surface.rs` (9 endpoints: 6 reads + 3 writes): `GET`/`HEAD`
    `/api/v4/private-hosts`, `POST /api/v4/database/preferences`, `GET`/`HEAD`
    `/api/v4/database/migration`, `POST /api/v4/database/migration/cancel`,
    `GET`/`HEAD` `/api/v4/feishu/status`, `GET`/`HEAD`
    `/api/v4/update/lifecycle-approvals{,/{id}}`,
    `POST /api/v4/update/lifecycle-approvals/{id}/decide`, and
    `GET`/`HEAD` `/api/v4/audio/capabilities`.
  - `routes/research.rs` (13 endpoints: 13 reads): `GET`/`HEAD`
    `/api/v4/research/{capabilities,lookup,list,workspace,records,records/{id},actions/unfinished,actions/{id}/terminal,actions/{id}/observations,actions/{id}/effects,actions/{id}/model-calls,actions/{id}/observations/{ordinal}/original,manuscript/source.zip}`.
  - `routes/logs.rs` (8 endpoints: 3 reads + 5 writes): `GET`/`HEAD`
    `/api/v4/logs/{aggregates,digest,diagnostics}`, `POST /api/v4/logs/{clean,client}`,
    `POST /api/v4/messages/extract-file-changes{,/batch}`, and
    `POST /api/v4/text/detect-language`.
  - `routes/skills.rs` (9 endpoints: 4 reads + 5 writes): `GET`/`HEAD`
    `/api/v4/skills{,/catalog,/{id}/files,/{id}/env}`, `PUT /api/v4/skills/{id}/env`,
    `DELETE /api/v4/skills/{id}/env/{env_name}`,
    `POST /api/v4/skills/{id}/{toggle,scope}`, and `DELETE /api/v4/skills/{id}`.
  - `routes/capabilities.rs` (2 endpoints: 2 reads): `GET`/`HEAD`
    `/api/v4/system-prompt/{default,blocks}`.
  - `routes/uploads.rs` (4 endpoints: 3 reads + 1 write): `GET`/`HEAD` `/api/v4/images/models`,
    `GET`/`HEAD` `/api/v4/pdf/vlm-tasks`, and `GET`/`HEAD`/`DELETE` `/api/v4/pdf/vlm-parse/{task_id}`.
  - `routes/translate.rs` (1 endpoint: 1 read): `GET`/`HEAD` `/api/v4/translate/previews/{conv_id}`.
  - `routes/adapter.rs` (7 endpoints: 2 reads + 5 writes — 100% of `/api/v4/adapter*`):
    `GET`/`HEAD` `/api/v4/adapter/{status,oauth/status}`,
    `POST /api/v4/adapter/{ensure,stop,oauth/start,oauth/callback}`, and `DELETE /api/v4/adapter/accounts`.
  - `routes/providers.rs` (4 endpoints: 2 reads + 2 writes): `GET`/`HEAD`
    `/api/v4/providers/{provider_id}/probe-cells/status`,
    `GET`/`HEAD` `/api/v4/providers/catpaw/local-import`,
    `POST /api/v4/model-routing/credentials/{credential_id}/secret/reveal`, and
    `PUT /api/v4/model-routing/credentials/{credential_id}/secret`.
  - `routes/site_packs.rs` (3 endpoints: 1 read + 2 writes): `GET`/`HEAD`/`POST` `/api/v4/site-packs`
    and `DELETE /api/v4/site-packs/{pack_id}`.
  - `routes/auth_sources.rs` (5 endpoints: 2 reads + 3 writes): `GET`/`HEAD`/`POST`
    `/api/v4/auth-sources`, `DELETE /api/v4/auth-sources/{domain}`,
    `POST /api/v4/auth-sources/{domain}/toggle`, and `GET`/`HEAD`
    `/api/v4/auth-sources/{domain}/live-session`.
  - `routes/mcp.rs` (9 endpoints: 5 reads + 4 writes): `GET`/`HEAD`
    `/api/v4/mcp/{servers,tools,catalog,catalog/install/status,updates}`, `POST /api/v4/mcp/servers`,
    `POST /api/v4/mcp/catalog/uninstall`, `PUT /api/v4/mcp/servers/{name}/tools`,
    and `DELETE /api/v4/mcp/servers/{name}`.
  - `routes/client_support.rs` (2 endpoints: 2 writes): `POST /api/v4/client/crash-report`
    and `POST /api/v4/client/browser-reports`.
  - `routes/turn_review.rs` (2 endpoints: 1 read + 1 write): `GET`/`HEAD`/`POST`
    `/api/v4/conversations/{conversation_id}/turns/{turn_id}/review`.
  - `routes/proof.rs` (2 endpoints: 1 read + 1 write): `GET`/`HEAD`
    `/api/v4/tasks/{task_id}/proof` and `POST /api/v4/proof/verify`.
  - `routes/agents.rs` (4 endpoints: 2 reads + 2 writes): `POST /api/v4/agents/memory/search`,
    `GET`/`HEAD` `/api/v4/agents/paper/{report,translate}/poll`, and
    `POST /api/v4/agents/swarm/abort/{task_id}`.
  - `routes/usage.rs` (2 endpoints: 2 reads): `GET`/`HEAD` `/api/v4/usage` and `/api/v4/usage/summary`.
  - `routes/activity.rs` (1 endpoint: 1 read): `GET`/`HEAD` `/api/v4/activity/background`.
  - `routes/local_serve.rs` (3 endpoints: 3 reads): `GET`/`HEAD`
    `/api/v4/local-serve/{deployments,hardware,recommendations}`.
  - `routes/model_intelligence.rs` (3 endpoints: 2 reads + 1 write): `GET`/`HEAD`
    `/api/v4/model-intelligence/{aa,openrouter-pricing}` and `PUT /api/v4/model-intelligence/aa/key`.
  - `routes/dispatch.rs` (4 endpoints: 4 reads): `GET`/`HEAD`
    `/api/v4/dispatch/{endpoint-metrics,key-stats,model-health,quota}`.
  - Cumulative native surface: **517 native API v4 endpoints** (**263 reads + 254 writes**;
    Wave 6 delta **+129**: **+46 reads, +83 writes**) across **53 domain modules** (`activity`,
    `adapter`, `agents`, `artifacts`, `auth_sources`, `automations`, `billing`, `browser`,
    `capabilities`, `channels`, `client_support`, `config_surface`, `conversations`,
    `credentials`, `daily_report`, `devices`, `dispatch`, `folders`, `knowledge`,
    `local_serve`, `logs`, `mcp`, `media`, `memory`, `meta`, `mobile`,
    `model_intelligence`, `model_routing`, `motion`, `myday`, `oauth`, `oauth_accounts`,
    `optimizer`, `orchestrations`, `paper`, `projects`, `proof`, `providers`, `research`,
    `router`, `scheduler`, `site_packs`, `skills`, `slides`, `swarm`, `tasks`, `translate`,
    `turn_review`, `uploads`, `usage`, `user_context`, `users`, `webhooks`; plus non-indexed
    `licensing.rs`, 2 SSE endpoints in `conversation_sse.rs`, and pure-Rust `fernet.rs` &
    `deflate.rs` helpers). Claimed mutations
    that return `None` for dynamic fallthrough transparently forward the buffered body
    to `FrontHost::proxy_parts`. `v4_conditional_read_response` escapes non-ASCII JSON
    code points (`\uXXXX` / surrogate pairs) before hashing weak ETags to match Quart's
    `DefaultJSONProvider(ensure_ascii=True)` byte-for-byte.
- `static_http.rs` implements deterministic strong Adler-32 `ETag`
  (`"<mtime>-<size>-<adler32>"`, the retained static ETag format), RFC 9110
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
  `TOFU_FRONT_PROXY_SECRET` is set. Any front door that accepts these claims
  verifies both behind its own trusted-proxy switch, adopts valid principal
  claims without repeating `credential.validate`, and fails closed on any
  invalid/expired/tampered/malformed claim.
- Keep the host streaming: do not buffer SSE, uploads or proxied responses.

## Verification

```sh
cd packages/tofu-front-rs/host
cargo test --offline --locked
cargo clippy --offline --locked --all-targets -- -D warnings
cargo fmt --check
```

The auth-state tests cover the native route gate and owner-scoped storage
identity. Static, SSE, native route, and proxy integration
suites (`tests/static_serving.rs`, `tests/conversation_sse.rs`,
`tests/native_routes.rs`, `tests/native_routes_wave2.rs`,
`tests/native_routes_wave3.rs`, `tests/native_routes_wave4.rs`,
`tests/native_routes_wave5.rs`, `tests/native_routes_wave6.rs`, `tests/proxy.rs`) pin
wire parity alongside the live `tests/blackbox` differential gate.
