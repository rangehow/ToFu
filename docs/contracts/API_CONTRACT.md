# API Contract — The Frontend ↔ Backend Interface Constitution

> **This is the single source of truth for how the frontend and backend talk.**
> Consumer-facing endpoint documentation lives in [`HEADLESS_API.md`](HEADLESS_API.md)
> (auth, scopes, per-endpoint reference). THIS document defines the *engineering
> contract*: the response envelope, the error taxonomy, the carve-outs, the
> guard tests that enforce the contract, and the checklist for adding an
> endpoint. When the two disagree about an endpoint's *shape*, this file wins.

## 0. API v4 release boundary

The read-only licensing status, check, device list, export ledger, certificate,
workflows, and export-gate operations under `/api/v4/licensing` require the
`capabilities` scope; activation and device mutations (`POST`/`DELETE` on
`activate` and `devices`) and the issuer operations under
`/api/v4/licensing/admin` require the `admin` scope before entering the Rust
licensing handlers. The OpenAPI operation records in `contracts/api_v1.yaml`
supply this policy to the front host. Hosts with pinned verification keys deny
issuer operations even for admins. The export gate derives the feature from the
kind and rejects a conflicting feature.

Issuer responses use `Cache-Control: private, no-store`. An issuer requires
either personal `open` mode (loopback/owner-scoped local admin, non-tenant) or
`private` auth mode with an authenticated human administrator and a valid owner.
Multi-user hosts, synthetic open identities on a private host, and process
agents are denied before ledger access (403 `license_private_issuer_required`).
A verification-only host returns 403 `license_issuer_disabled`. The overview
includes `as_of` (Unix seconds), `preflight` (mode, signing identity,
expected verification, merchant and SKU configuration) and `afdian_configured`
(local checks only, with no credentials). A signing identity mismatch or
untrusted public key blocks minting (409 `issuer_key_mismatch`).

The `verification` value on licensing status and activation responses is
`unrestricted`, `invalid`, or a source prefix (`embedded/` or `runtime/`)
and a lowercase SHA-256 hex digest over the distinct decoded 32-byte
public keys in bytewise sorted order. The merchant compares this value with
`preflight.expected_verification` locally. A match identifies the configured
set, without providing remote attestation or changing any access decision.

`POST /api/v4/licensing/admin/mint` requires a positive finite
term for paid orders. An optional `renew_license_id` selects the latest paid,
unrevoked license of the same tenant, tier and seat count. A new order
extends from the later of its predecessor's expiry and server time. The new
record links to its predecessor via `renewed_from`. Duplicate order references
return 409 even after a refund. Afdian orders accept only the order number
and optional predecessor. The server sets 365 days with zero grace.

`POST /api/v4/licensing/admin/fulfillment` accepts a `license_id` and an
action of `delivered` or `refunded`. These are operator confirmations with
idempotent server timestamps `delivered_at` and `refunded_at`. A settled
full refund permanently revokes that license. Handle later renewals first.
No operation sends the token or moves money. The response includes the
updated issuer ledger. At expiry the local license enters any applicable
grace interval, then falls back to Community at its end. Both cutoffs are
exclusive.

`GET /api/v4/licensing/workflows` is the merchant's private, no-store catalog
(requiring `capabilities` at the route gate, matching `GET /api/v4/licensing/status`).
It accepts no client-supplied identity, payment proof, key or time. The
handler verifies the authenticated owner, tenant and account against an
operator binding, paid order, active issuer signature and revocations.
A renewal can inherit the previous binding within the same tenant after
ledger sync. An explicit binding takes precedence. Revocation and refunds
stop inheritance. Online access ends at expiry even during offline grace.
Open mode and process agents are denied. Unauthenticated requests return 401,
ineligible accounts 403, disabled installations 404 and an unreadable
configured catalog or revocation list 503. The only response data is a
revision and workflow titles and prompts.

The native historical trading replay reads are
`GET /api/v4/trading/replays/{run_id}` and
`GET /api/v4/trading/replays/{run_id}/days/{date}`.
The generated route policy requires `tasks`. The handler checks the
`agents:trading` capability and the authenticated owner before querying the
selected storage authority. It returns the retained status or the accepted
day receipt through the standard v4 envelope.

GET `/api/v4/trading/replays/{run_id}/performance` reads the accepted days
of one completed or cancelled owner-scoped replay. It returns a date-ordered
equity and cash curve, cumulative fees and trade counts, return from the first
accepted equity when positive, and maximum observed drawdown. A running run
returns `409 trading_replay_report_pending`. An empty cancelled run has an
empty curve, null equity and drawdown, and zero cumulative totals. Storage
projects each owned run day to its equity and settlement totals. The route
checks the terminal frontier and expected receipt count before reporting.

The risk projection uses the retained backtest’s 252-observation convention
and a 2.5% annual CNY reference for Sharpe and Sortino. It reports annualized
return and volatility, Sharpe, Sortino, Calmar, the factor of positive to
negative returns, and the share of closed positions that sold above their
entry price. Absent or
unrepresentable equity metrics stay null. An observed series with no losses
has a null profit factor.



GET `/api/v4/trading/replays/{run_id}/benchmark` compares the accepted
equity curve with one retained index (default CSI 300). The comparison uses
only common observation dates and normalizes the index to replay equity on
the first common date. The latest retained close wins for each index date.
Fewer than two common dates leave returns and alpha null. The route applies
the same terminal receipt and owner checks as the performance report.

DELETE `/api/v4/trading/holdings/all` starts a clear with a confirmed
selection of holding IDs and versions. A bodyless retry with the same
`Idempotency-Key` resumes the stored selection. Each accepted sale and
holding removal commit together. Changed or missing holdings are reported
individually and the final receipt remains readable through the same command.

GET `/api/v4/trading/replay-jobs` lists the authenticated owner’s active
jobs from compact storage metadata in descending creation order. A suspended
job appears as queued. The individual job route owns cancellation state. Inspecting a
cancelled job also reports whether its retained replay can be opened. The
cancellation reply remains available independently of that report lookup.
When submitting a replay, an explicit null market source means the same
thing as omitting that field. The other source must supply an array.

GET `/api/v4/trading/search` and `/api/v4/trading/sim/search` read the same
public listed-security and open-end fund catalogues through the authenticated
owner's network settings. The Rust server uses the generated API types for
these responses. Each result carries its market and code. Matching listed and fund codes keep
their separate market identities. A partial response lists unavailable
catalogues, and complete catalogue failure returns 503. Blank queries
return an empty response. Search does not write to the book or archive.

GET `/api/v4/trading/market/history` reads published provider history for
a six-digit code, an explicit market and inclusive dates. The same code can
name different instruments on an exchange and in the open-end fund catalogue.
The response identifies the provider and the price basis. Shanghai and
Shenzhen use historical unadjusted daily open and close. Open-end
funds return published NAV and a null opening price. Verified observations
are date ordered. The route reports an incomplete or malformed source page
as 502 and a provider connection failure as 503.

The historical simulator exposes GET reads for `/api/v4/trading/sim/sessions`,
`/api/v4/trading/sim/session/{session_id}` and
`/api/v4/trading/sim/journal/{session_id}`. These reads use the same
owner, tenant, `tasks` and `agents:trading` checks.
The list and journal default to 20 and 100 rows respectively and use the
trading storage page size as the request limit. Filtering the journal by
`type` returns matching entries in ascending simulated date and numeric ID
order. Unfiltered entries are newest first. A missing session returns 404.
The storage authorities omit reports and decision text from index pages.
The route verifies and reads the chosen rows by canonical key.

GET `/api/v4/trading/sim/coverage` reports retained prices, indices,
macro observations and dated intelligence. Supply comma-separated symbols
and inclusive start and end dates. The response gives count and date
bounds for each requested symbol. Missing dates stay null. Counts for
the shared archive are derived from date and group fields. Intelligence
content and provenance URLs stay out of the coverage response.

GET `/api/v4/trading/sim/strategies` lists saved definitions and summarizes
recorded returns for the same owner. Unknown observations stay null and
do not enter the measured sample count. A strategy retains its five most
recent observations in descending timestamp and row ID order.

`TurnProjection.usageComplete` is optional. Explicit `false` means reported
usage is a paid lower bound and an earlier request remains unreceipted; absence
does not certify completeness. Continue, checkpoint resume and guidance restore
this fact from the accepted projection before model admission. An unreceipted
restored request refuses a new model dispatch even without a token cap; request
configuration cannot overwrite this authority or turn unknown consumption into
zero. Existing uncapped live-task behavior remains unchanged.

The browser transport normalizes v4 success JSON by the addressed URL, not a
global flag. Both `parse: 'json'` and `parse: 'response'` consumers see
the domain payload. Response mode preserves the native status, headers, body
stream and byte readers; only `.json()` (including clones) unwraps one
`{data, meta}` layer lazily, before task-affinity projection. Error/problem
bodies, v1/v3 responses, external non-v4 JSON and OpenAPI remain unchanged.
For parsed JSON/text/blob responses, request timeouts and caller cancellation
remain active until the entire body is consumed, including HTTP error bodies.
Settlement always releases the timer and forwarding listener. Explicit safe GET coalescing keys include
body parsing, credentials, headers, task affinity, timeout and declared RPC
method/params. Different deadlines or RPC queries cannot share one flight;
retired browser governor hints do not split equivalent reads. `parse: none`
cancels an unused successful body without waiting on its peer. Raw Response mode
transfers body ownership at headers; its caller must own body-read cancellation
and deadlines (as the conversation catalog loader does).
This boundary never eagerly reads an SSE or download stream. Verify with
the owning crate's test suite and the catalog browser journey.

The browser transport and public TypeScript SDK project a recognized
successful v4 `{data, meta}` envelope back to the historical caller shape.
For object `data`, the projection supplies `ok: true` when absent and preserves
an explicit `ok` value. It unwraps exactly once; nested domain `data`/`meta`
fields remain intact. This is client compatibility behavior, not a wire field.
Non-success HTTP bodies are preserved for typed error handling.

`contracts/api_v4.yaml` defines the v4 release bootstrap and wire envelopes.
The front host derives the bootstrap JSON and `/api/v4/meta` version fields
from that file. The TypeScript and Kotlin clients consume the release DTOs.
The full HTTP operation table and its generator use `contracts/api_v1.yaml`.

The declared generic product boundary envelopes every successful JSON value,
including arrays, null, and logical failures. Only a top-level `ok: true`
transport sentinel is removed; `ok: false` and nested domain fields survive.
SSE, binary downloads, empty bodies and native protocols retain their wire.

The always-on v4 surface carries `GET /api/v4/meta` and
`GET /api/v4/openapi.json`.

`GET /api/v4/bootstrap` aggregates authenticated cold-boot reads into one
conditional-GET response. Callers on routes that defer the model-routing
catalog (such as `#/world`) may pass the optional comma-separated query
parameter `exclude=modelRouting`; the host skips invoking the model-routing
route handler, returns `modelRouting: null`, keeps `ready.storageReady` green
when identity is present, and rejects unknown section names with HTTP `400`.
An absent or empty `exclude` parameter preserves the full payload.

### Native project-dispatch DAG operations

`contracts/api_v4.yaml` declares the four owner operations of the
project-dispatch DAG: `GET /api/v4/projects/topology-board`,
`POST /api/v4/projects/decisions/{decision_id}/resolve`,
`POST /api/v4/projects/memos/{memo_id}/rework` and
`POST /api/v4/projects/directives/{directive_id}/revoke`. They are served
natively by `packages/tofu-front-rs/host/src/routes/projects.rs` over
`src/project_dispatch_service.rs`; every mutation is one bounded
`project.dispatch.commit` head CAS (no second store). The served
`/api/v4/openapi.json` is the same document and the host test
`packages/tofu-front-rs/host/tests/project_dispatch_dag.rs::served_openapi_document_declares_the_project_dispatch_endpoints`
fails if either side drifts. Behaviour and storage layout:
[`../PROJECT_DISPATCH_DAG.md`](../PROJECT_DISPATCH_DAG.md). With the contract at `x-tofu-release-stage: cutover`
(`activeByDefault: true`), the entire product surface is served under `/api/v4`,
each JSON result wrapped in the v4 envelope (see `docs/contracts/API_V4_MIGRATION.md`). `meta`
uses the v4 success envelope (`data.{apiMajor,schemaVersion,serverBuild,minDesktopBuild,minAndroidBuild}`
plus `meta.{requestId,serverTimeMs}`; exact shape owned by the OpenAPI schema).
Generic v4 errors use `application/problem+json`. OpenAPI remains a raw
document. Explicit `NativeContractBlueprint` domain protocols keep their own
success/error bodies; Conversation Sync declares its generated contract ID
and preserves commit/conflict/retry receipts. The matched blueprint determines
this boundary; a similarly prefixed ordinary route has no exemption. The
retired-major gate still returns an RFC 7807 upgrade problem before dispatch.

The canonical contract declares `x-tofu-release-stage: cutover` and the release
assembly defaults the app-local `ACTIVE_API_MAJOR` latch to integer `4`
(`API_V4_ENABLED` on); a per-process `TOFU_API_MAJOR=1` opt-out keeps the legacy
v1 test app serving during the regression window. Requests under `/api/v1` and
`/api/v3` return HTTP 426 with `upgradeUrl: "/api/v4/meta"` before body parsing,
authentication, or storage work.

Client compatibility is decided against the `minDesktopBuild` or
`minAndroidBuild` returned by that server response, never only against the
minimum compiled into the client. The generated helpers reject malformed dotted
desktop builds, a wrong API major, and a live minimum above the running client.

## 1. The five-layer map

Every frontend → backend call passes through five layers. Each layer has ONE
canonical implementation; drift from it is caught by a guard test (§5).

| # | Layer | Canonical implementation | Guard |
|---|-------|--------------------------|-------|
| 1 | Frontend endpoint seam | Typed domain clients in `frontend/src/api/` and the retained browser API facade | `npm run check:api-contract` |
| 2 | Transport and correlation | `frontend/src/api/transport.ts` and the Rust front host request ID boundary | Browser transport and Rust HTTP integration tests |
| 3 | Authorization and request parsing | `storage_auth.rs` and the native route parsers in `packages/tofu-front-rs/host` | Native authorization and route suites |
| 4 | Response envelopes and streams | Native route response helpers and `conversation_sse.rs` | Rust HTTP, SSE and wire fixtures |
| 5 | Composition | `packages/tofu-server` mounts authentication, routing, storage and resident execution | `make test-server` |

The route/verb guard inventories retained and typed JS/TypeScript with
`scripts/frontend_api_inventory.mjs`: aliases, bound HTTP forwarders, path
helpers, concatenations and generated catalogues. It matches the declared
methods and paths in the generated endpoint index. Invalid syntax,
missing/retired paths and wrong methods fail. New and uncommitted clients are
included; deleted and composed sources are excluded. Caller/server-owned whole
URLs are `deferred`; pure transport `forwarders` are reported separately.
Neither is static coverage: their owners need behavioral checks. Inspect the
read-only JSON with `node scripts/frontend_api_inventory.mjs`.

`GET /api/openapi.json` and `GET /api/openapi.yaml` serialize the same
published OpenAPI document from the contract embedded in the Rust front
host. The first request initializes both cached formats. The public
document carries the schemas, security and operation metadata used by
clients. A construction failure returns HTTP 500 with a JSON error.

`contracts/api_v1.yaml` (OpenAPI 3.1) is the generated full OpenAPI document.
Never edit it directly. Its two hand-authored sources are
`contracts/api_v1_paths/` (paths, parameters, request/response documents and
descriptions) and
`packages/tofu-api-contracts/src/openapi_components.rs` (schemas, responses,
parameters and security schemes). Route registration metadata (method,
framework rule, transport, owner module, handler,
scope/public/required-scope) lives in
`packages/tofu-api-contracts/src/route_registry.rs`. Its `/v1` is the
contract-document version. Change the route table, paths document and component
registry together. `make contracts` renders `api_v1.yaml`, derives
`contracts/api_endpoint_index_v1.json` and the Rust wire and authorization types
in `packages/tofu-api-contracts/src/generated_api_v1.rs`. `make contracts-check`
checks those generated artifacts. The front-host endpoint audit exercises
native registration against the index.

The domain tables in `packages/tofu-api-contracts/src/route_registry/` use
constant constructors to keep repeated metadata consistent. Every entry
chooses `Public` access or explicit non-empty `Require(&[...])` scopes. The
displayed scope may differ from the enforced list. Unpublished paths and undocumented
operations remain independent. The native rule is also the default OpenAPI
path for published operations. Capture paths are explicit because parameter
names can differ between the handler and its clients. Compilation produces
the same flat registry without interpreting route definitions at startup.

Frontend callers use the shared API transport. Rust handlers use the native
route helpers for request validation and v4 envelopes.

### Conversation sidebar search

`POST /api/v4/conversations/{id}/generate-title` reads the caller's stored
transcript and saves its result through the same metadata transaction as a
manual rename. The native route uses the existing local title fallback, which
selects the first user text or returns `Untitled` for messages without user
text. A conversation with no messages returns HTTP 400. The public request
retains the optional `lang` field for model-based generation.

[`contracts/conversation_search_v2.json`](../../contracts/conversation_search_v2.json) owns `GET /api/v4/conversations/search?q=...&cursor=...`: bounded `items`, `nextCursor`, `coverage` (`ready`, `indexing`, `partial`) and non-sensitive `coverageReasons`. Hits contain match field/role/snippet, the matching live main-lane Turn (`matchTurnId`/`matchTurnOrdinal`, null for title/id hits and retained archive text) and standalone metadata, never transcripts. The Rust route uses the configured TofuDB or SQLite search projection. Owner filtering precedes matching and metadata loading, and foreign or deleted hits are withheld.
Queries are bounded to 512 characters/32 terms and ordinary pages to 50 hits. Opaque cursors bind query/owner; empty pages with cursors are not exhausted searches. Storage failures remain errors, not empty successes. Timing logs contain length/count/elapsed time, never search text.
`GET /api/v4/conversations/<conv_id>/diagnostic` is owner-scoped; [conversation diagnostics](CONVERSATION_DIAGNOSTICS.md) owns bounded reads, source fences, typed absence, upgrade errors and guards.

### Artifact library and details

`GET /api/v4/artifacts` lists the authenticated owner's artifacts. It accepts
`conv` to select a conversation and applies the library `limit` after checking
ownership. `GET /api/v4/artifacts/<id>` returns metadata for an artifact in an
active conversation that belongs to the authenticated owner.

SQLite stores the authenticated owner on new artifacts created by the
conversation scanner. Older rows can be read when their source is an exact
stored Turn of the same conversation and owner. Rows without that ownership
evidence stay unavailable.

### Database path settings


Panel entry reads a lightweight runtime snapshot: it must not hash or execute an engine binary, fingerprint source, recursively inspect authority contents, or perform fsync/WAL capability probes. Full launch verification remains mandatory at startup/switch admission, not settings entry. Filesystem summaries use read-only mount/free-space evidence; size is a cached background estimate. Full candidate capability discovery is requested only by an explicit placement/scan action, independently of status rendering. Automatic reconstructible index placement may use one memoized read-only mount/capacity and bounded metadata comparison; it never performs fsync or corpus scans during status rendering. A ready current backend is available; unknown next-launch readiness is not reported as “not installed”. `engine.engines.*.available` and `hasData` may be `null` when unverified; `availabilityState` reports `running`, `supported` or `unknown`, `launchVerification` is `not-checked`, and `filesystem.evidence` is `read-only`. `GET database/paths` returns `inProgress: true` with any cached candidates when another explicit scan owns the single-flight admission; it does not queue another scan.
Database placement controls use per-section drafts and explicit Apply/Cancel. A toggle or candidate selection alone sends no write. Apply saves immediately within that section; closing discards unsaved drafts, while the enclosing settings Save/Cancel controls do not undo already applied database settings. Pending restart and fenced native exit constraints remain visible; full path diagnostics are disclosed on demand with copy controls. Entry/status refresh is single-flight within the active mount; teardown fences prior reads, probes, writes and confirmations. Failed refresh invalidates active claims instead of silently leaving old controls editable.

`packages/tofu-front-rs/host/src/routes/` owns placement ([storage contract](../STORAGE.md#settings-database-panel)); route definitions below use `/api/v1`, while the effective prefix follows the mounted major version.
`GET /api/v1/database/status` reports optional `fastpath` for both SQLite and TofuDB, independently of required TofuDB `searchProjection` (`null` otherwise). Fast Path fields `enabled`, `mode`, `directory` describe the next-launch configuration, not runtime activation. `kind` identifies `native`, `sqlite`, or `unavailable`; `active` is a runtime witness (`null` when unknown), `activeDirectory` is the actual local authority/front, `restartRequired` compares configuration with the launch witness, and `locked`/`lockReason` prevent unsafe native disable/relocation. `authorityPath` and `shadowPath` identify the current serving authority and recovery shadow. Never infer activation from a saved checkbox or directory.
`engine.nativeFastpath` remains the actual daemon launch witness (or `null`); an active native front is reported as `engine.authorityPath`, while `dataRoot` remains the durable deployment root. Projection fields: `required`, `directory` (active launch witness, empty if unavailable), `configuredDirectory` (custom base, empty for default), `defaultDirectory`, `pendingDirectory` (next launch), `restartRequired`. Custom bases are namespaced by canonical authority path. The panel renders loading/error states before enabling any configuration action; Fast Path and search use independent controls and pickers.
`POST /api/v1/database/paths` accepts exactly one object: `{"fastPath":{"enabled":true,"directory":"/absolute/base"}}` for the selected SQLite or TofuDB backend, or TofuDB `{"searchProjection":{"directory":"/absolute/base"}}`. Native activation requires an explicitly selected existing writable persistent local disk base; memory/ephemeral/network paths and incompatible embedded/Normal-durability deployments are rejected. The native engine still owns launch-time capacity, measured fsync admission, lineage and restore validation. Saving only persists next-launch configuration (`TOFU_DB_FASTPATH_DIR` for native, `TOFU_STORAGE_FASTPATH*` for SQLite); it never copies or moves live authority data. Once native Fast Path is active or fenced by a retained `FASTPATH` marker, disabling or changing its base returns `409 fastpath_locked`: use stopped-server `fastpath-export` and explicitly select the verified exported authority instead. Empty projection directory selects automatic measured local index placement (`TOFU_INDEX_FASTPATH=auto`, at least a 3x metadata win); `off` or no eligible volume retains `data/projections/tofudb-search`. Nonempty custom directories retain priority. Only reconstructible indexes move; the selected database authority and search enablement remain unchanged. See [automatic index placement](../INDEX_FASTPATH.md).
Saves return `ok`, `restartRequired` and updated state. No restart, migration or deletion is implicit. Restart requires explicit positive confirmation; a missing dialog bridge is not consent.
Non-object, mixed, malformed, relative, unwritable, authority-overlapping or backend-incompatible projection requests fail without changing the active runtime. Panel preferences cannot silently supersede `TOFUDB_SEARCH_PROJECTION_DIR`. Validation uses disposable write probes, never authority-file contents.


## 2. Handler payloads projected by the HTTP boundary

### 2.1 Success

```json
{ "ok": true, "...payload fields merged at top level...": "..." }
```

Emitted by `api_ok(data, **extras)` (200), `api_created(...)` (201),
`api_no_content()` (204). Payload keys are merged **top-level** (not nested
under `data`), because ~200 existing frontend call sites read named fields.

### 2.2 Error

```json
{ "ok": false, "error": "human readable" , "request_id": "ab12cd-34" }
```

or, for typed errors, an envelope object:

```json
{ "ok": false,
  "error": {
    "kind": "ratelimit", "severity": "warning", "retryable": true,
    "message": "…", "hint": "Retry after the provider window resets.",
    "detail": "HTTP 429", "model": "gpt-example", "context": "dispatch",
    "source": "provider", "raw": "redacted upstream response"
  },
  "request_id": "ab12cd-34" }
```

Emitted by `api_error(err, status=…)` and its named wrappers:
`api_bad_request` (400), `api_unauthorized` (401), `api_forbidden` (403),
`api_not_found` (404), `api_method_not_allowed` (405), `api_conflict` (409),
`api_payload_too_large` (413), `api_internal_error` (500, auto-logs traceback),
`api_service_unavailable` (503, sets `Retry-After`).

**Result passthrough:** when a lib-layer function already returned `{ok, error, ...}` and the route only chooses the HTTP status, use `api_payload(result, status)` — it preserves the result's top-level shape (`api_error` would WRONGLY nest it under a single `error` key), keeps a present `ok`, defaults `ok = status < 400` when absent, and attaches `request_id` on 4xx/5xx. This is the idiom behind the Project Brain routes' `if not result.get('ok'): return api_payload(result, 409|400)`.

`error` is a **string** for legacy-compatible sites (the frontend reads
`data.error` as a string at >80 places) and a complete **envelope dict** when
the route passes one or when the boundary converts an exception via
lib/error_envelope.from_exception. The frontend transport normalizes legacy
strings and older partial `{kind, message}` objects into the complete shape at
its boundary before exposing `ApiError.envelope`; partial objects are not a
valid persistence or new-route contract. Missing `detail` stays empty; the
browser never substitutes a JSON serialization for occurrence text. New code
SHOULD prefer envelopes for
errors the user must *act* on (quota, conflict, approval-needed) and MAY keep
strings for simple validation messages.

HTTP 500 is a strict disclosure boundary. `api_internal_error` records the
actual exception type, message, chain, traceback, route context, and correlated
`request_id` in backend diagnostics. The public response carries the stable
`internal` / `internal_error` identity, request ID, and the exception **class
name** when an exception exists. The class name is a code identifier; exception
text is never copied into the public response because it may contain
credentials, SQL, provider bodies, or filesystem paths. A known 500 failure
may provide an explicitly reviewed `public_500_detail` through `api_error`;
API v4 never infers public detail from arbitrary error envelopes. A caller that
has already logged the same exception may set `log_traceback=False` to avoid a
duplicate record, but it does not weaken response redaction.

### Recovery with unconfirmed model usage

Unconfirmed model usage retains `execution_token_usage_unknown` and `retryable: false`
through native settlement, persistence and the localized error card; missing usage
is never zero or settled by presentation. Every conversation turn (chat, Goal Mode,
Flow) runs its account with the `continue` policy, so a refusal recorded by that
account (`source: execution-budget`) offers the ordinary resumes like any failure.
Refusals from the native model account or delegated swarm recovery keep the
original finite-budget execution closed ([decision](CONVERSATION_SYNC_V3.md#unconfirmed-usage-forward-recovery)).
**Problem:** asking a nontechnical user to audit provider records
leaves no usable recovery. **Decision:** when no ordinary resume is offered, the
card offers a read-only safety check
and explicit confirmation of one new finite budget via the [conversation recovery
command](CONVERSATION_SYNC_V3.md#unconfirmed-usage-forward-recovery). It preserves
the original Turn, output and known usage; it does not replay its model request or
resume its checkpoint, Goal or Flow. Unconfirmed tool/background/delegated effects
remain blocked. **Alternatives rejected:** repeatedly Continue/Regenerate does
not supply missing evidence; guessing old usage or silently renewing its budget
weakens accounting. Old generic errors are not reclassified from raw text.

### Local prompt-admission diagnostics

Problem: local tool-schema refusal looked like provider overflow after compaction.
Decision: `PromptTooLongError(origin='local', reason=...)` retains the existing
kind and non-retryable policy, with `providerReached: false` and optional
content-free token counts. The constructor in `packages/tofu-core-rs/` owns reason
validation; packages/tofu-core-utils/src/error.rs owns the additive wire fields.
Counts are nonnegative JS-safe integers, never booleans or arbitrary text.
Persistence preserves the evidence; the caller's model/context remain intact.
Local detail/raw contain fixed reason/count metadata, never exception bodies.
Custom bilingual title/hint omit generic translation keys. Schema-floor advice
says no model request was sent, suggests budget/tool checks, and neither claims
compaction occurred nor recommends deleting history. Missing summary routes
get route-specific guidance. Legacy provider errors retain their behavior.
Alternatives rejected: message-text origin inference is unverified; a new error
kind or frontend classifier duplicates the existing server override boundary.

### 2.3 Status-code mapping

| Situation | Status | Helper |
|---|---|---|
| Read / success | 200 | `api_ok` |
| Created | 201 | `api_created` |
| Deleted / no body | 204 | `api_no_content` |
| Client fault: missing/typed field, or an operation invalid for the resource's current state | 400 | `api_bad_request` — or raise `lib.error_envelope.BadRequest` (the class `request_parser` raises), auto-converted |
| Authn missing | 401 | `api_unauthorized` |
| Authz refused | 403 | `api_forbidden` |
| Missing resource | 404 | `api_not_found` |
| Version/rev conflict, already-exists, already-running | 409 | `api_conflict` |
| Body too large | 413 | `api_payload_too_large` |
| Uncaught server fault, including any builtin `ValueError` / `TypeError` | 500 | `api_internal_error` (or let it propagate — the §5 boundary converts) |
| Transient overload (pool saturated, shed load) | 503 + `Retry-After` | `api_service_unavailable` |

**Do not invent new statuses** for situations the table covers; a 200 with
`{ok:false}` is a contract violation (one deliberate legacy exception:
`api_v1/translate` mt-test reports logical failure with 200 —
frozen in the drift baseline, do not copy it). The exception covers only a
missing key and the provider's typed `MtProviderError`; malformed fields
are 400 and any other fault a redacted 500
(the owning crate's test suite).

**A builtin exception is never a client fault.** Problem: Python raises
`TypeError`/`ValueError` for programming errors too, so a boundary that
answers them with 400 and their raw text reports server bugs (for example an
unexpected-keyword `TypeError` from a mixed-version process on every Stop) as
caller mistakes, discloses internal text, and leaves no server log. Decision: only
`BadRequest`, raised where the code knows the rejected value came from the
caller, and typed domain outcomes (conflict, not found, storage taxonomy)
choose a 4xx. Any other exception is a logged, redacted 500 under the
disclosure boundary above. `BadRequest` subclasses `ValueError`, so
in-process callers that catch `ValueError` keep their behavior. Alternatives
rejected: carving known server faults out of a builtin mapping is unbounded;
a conversation-only exception type would duplicate the `BadRequest` that
every boundary already maps. Guards:
the owning crate's test suite (the
conversation-sync routes) and
the owning crate's test suite (Turn owner
review, legacy human guidance and conversation search). Handlers elsewhere in
`packages/tofu-front-rs/host/src/routes/` that still answer a builtin with 400 are migration debt, not
precedent.

**The storage taxonomy's own 400 is a typed rejection.** Problem:
`storage_failure_response` answered `database_invalid_payload` (the only
storage code that maps to 400: a request the authority refused, such as a
malformed diagnostic or search cursor or an undeclared human-guidance choice;
classification in [STORAGE.md](../STORAGE.md#failure-contract)) with an
`internal` envelope and an ERROR log with traceback, so a caller's mistake read
as a server failure. Decision: it answers like every other client fault, with
the storage message as the string `error` (v4: `bad_request` problem) plus the
`storageCode`/`retryAfterMs`/`operationId` receipt, and logs one
`conversation.storage_rejected` WARNING without a traceback. Every other code
keeps its answer; `database_protocol_error` stays a 500 whatever input
provoked it, because the route cannot tell a caller's bad request from a
broken frame or stale engine. Alternatives rejected: re-mapping protocol
errors to 400 per route launders server faults; parsing the storage message
for caller blame is brittle. Guard: the owning crate's test suite checks the
status and log class of every storage code.

### 2.4 Correlation

The typed transport mints `X-Request-ID: <page>-<seq>` on every request; the server
prefers the inbound id, stamps it on every log line, echoes it on the
response header, and `api_error` also embeds it as `request_id` in the body,
joining frontend console, `logs/app.log`, and `logs/error.log` in one grep.

The browser keeps failure channels distinct. `ApiError.code` is always a
machine identifier (or numeric RPC code): transport failures use `timeout`,
`aborted`, `network`, or `parse`; v4 HTTP failures use the RFC 7807 `code`;
v1/v3 failures use an explicit response code, envelope `kind`, or a stable
status-derived fallback. A valid `application/problem+json` body is retained as
`ApiError.problem` and is never coerced into the task-level
`ApiError.envelope`.

### 2.5 Identity projection

The machine authority is
[`contracts/identity_v1.yaml`](../../contracts/identity_v1.yaml); the development
map is [IDENTITY.md](../IDENTITY.md).

An authenticated request exposes two deliberately different identifiers:

- `account_user_id`: opaque account subject for login, administration, and
  billing;
- `owner_user_id`: positive integer used by every owned domain resource.

`GET /api/v4/users/me` returns the account at `user.id` and the repository
owner at `ownerId` (also `user.owner_id`). `GET /api/v4/keys/whoami` returns
`account_user_id` and `owner_id`. A route may translate those wire names once;
services and repositories receive the numeric owner through
`PrincipalContext`.

Credential plaintext is returned only by create/login/pairing responses and
never by list/get. Device bridge routes require a literal `agents:bridge`
credential; a package-mint failure is 503, not an unpaired download.

### 2.6 Conversation-sync v3

The complete authority/data-flow and change procedure is
[`CONVERSATION_SYNC_V3.md`](CONVERSATION_SYNC_V3.md). The only authoring
source for these endpoints and DTOs is
`contracts/conversation_sync_v3.yaml`; run
`make contracts` after changing it.

The native UI reads one authoritative snapshot from
`GET /api/v4/conversations/{conversationId}/sync` and then follows
`GET /api/v4/conversations/{conversationId}/events`. The stream is ordered for
the whole conversation, and its `id` / `Last-Event-ID` cursor is opaque; clients
must never parse it as an attempt sequence. A projection-bearing
`attempt.event` carries `payload.event.payload.projectionPatch`; a settled
edit or branch mutation carries the same primitive in
`turn.patch.payload.turnPatches[*].projectionPatch`. Neither may retain a full
existing turn projection. A new attempt on an existing turn also carries its
typed `turnState` transition beside the patch, so adopting the new attempt
does not require an oversized `TurnRecord`. Every revision-advancing attempt
event must carry a patch; status-only transitions carry an empty patch rather
than relying on an implicit revision jump. Visible root takeover likewise
advances once with an exact old-to-new patch, and synthetic child attempt
history does not duplicate its full projection:

The internal `turn.event.record` command uses this primitive too: the Sidecar
accepts only an exact locked base and one-revision advance, applies it to the
canonical stable projection, and reuses the validated patch for the public
event unless terminal trace merging changes its target. The application sets
the private `projection_segments_stable: true` evidence only after the target
has crossed the shared stable-segment normalizer. Missing evidence is safe for
older producers: the Sidecar marks that revision for one normalization before
the next structural patch. Non-boolean evidence fails the command, and this
private field never enters replay. `event_payload` never carries another full
projection.

This public contract is independent of the live physical projection layout.
The Sidecar may reconstruct a live revision from one owner-fenced checkpoint
and at most 64 / 1 MiB of the exact durable `projectionPatch` payloads already
stored for replay. A bound crossing writes a new checkpoint; terminal,
recovery, edit, branch, compaction, trash, and clone boundaries expose a fully
materialized projection and remove any live head dependency. The checkpoint
table, a private `{}` placeholder in the hot Turn row, and head counters never
enter snapshot, delta, replay, or HTTP DTOs. A missing checkpoint, patch gap,
duplicate revision, bad base, or over-budget head fails closed as storage
integrity rather than returning a partial Turn.

The public `attempt.event` ConversationChange is likewise independent of its
physical replay layout; no reference key enters JSON, SSE, cursors, or generated
DTOs.

```json
{
  "version": 1,
  "baseRevision": 41,
  "targetRevision": 42,
  "operations": [
    {"op": "append_text", "path": ["content"], "value": "new suffix"},
    {"op": "append", "path": ["toolRounds"], "value": [{"name": "rg"}]}
  ]
}
```

The generated snapshot request also fixes `artifactHint=has-any`. This opts
into an optional `hasArtifacts` boolean computed by one owner-scoped, bounded
existence query in the snapshot transaction; it never embeds artifact rows.
`false` suppresses the otherwise redundant artifact-list request. `true` and
an omitted field preserve that request, so a new browser remains compatible
with an older server/sidecar. Clients that omit the selector retain the old
response shape, and differently selected shapes never share a snapshot flight.

The generated
`POST /api/v4/conversations/{conversationId}/turns/{turnId}/perception`
command records one owner-scoped, content-free browser timing receipt for the
attempt. `RecordPerceptionRequest` is closed and bounded: it admits only phase
or terminal paint and transport degrade/recover clocks/labels, never transcript
content or arbitrary diagnostics. `observationId` is the stable retry identity;
the application hashes owner + attempt + observation into the command identity,
while the attempt document itself enforces semantic idempotency after a lost ACK.
The command updates only bounded `storage_generation_attempts.timing_trace_json`
under the terminal-settlement lock: it does not rewrite the Turn, advance a
conversation revision, emit a sync change, or allocate a per-observation command
receipt.
The browser owns a bounded retry queue because this diagnostic command is not
part of the generated foreground command retry policy. See
`TURN_TRACE_CONTRACT.md`.

Request Inspector discovers retained evidence through `GET /api/v4/tasks/by-conv/{conversationId}`. New turn-native rows come from the owner-filtered, metadata-only `turn.timing_trace.list` operation before any limit; its cursor query never selects trace JSON or message content and returns at most 100 attempts plus `hasMore`. Each native row reports the count of distinct retained model-round entries for its exact Attempt. Durable `task_results` remains the fallback for legacy/non-attempt tasks. Task detail is then read through `GET /api/v4/tasks/{taskId}/trace`, where a matching attempt is sufficient even after hot task-registry and event-retention expiry. Private task-result field-codec envelopes never cross this API: full legacy reads hydrate the original value, while compact replay may decode only the metadata/error or explicitly requested terminal fields it returns. `GET /api/v4/tasks/{taskId}/requests` folds ONE run's request rounds; a delegating run (Goal mode workers run as swarm agents) merges each `{taskId}#agent:{agentId}` child's rounds into the parent list. Merged rows carry `sourceTaskId`, and child request-list plus per-round payload/state/raw-archive reads MUST address that child task id — the parent's own event log holds no snapshots for rounds it delegated. Every inspector child route first verifies the authenticated owner against the durable parent and then verifies the exact child against persisted structural snapshot metadata; a string-shaped or foreign child ID is 404. Child merging is bounded to 32 streams per fold; if more valid children exist the response explicitly reports `coverage:partial` with `coverageReason:child-limit` rather than presenting the truncated list as complete. A run whose flow markers exist but whose round list is empty reports `coverage:full` (nothing ambiguous to disclose); `flow-untagged` requires actual untagged rows. The per-round endpoint matches the exact `(taskId, roundNum, turn, kind)` address. It restores one proxy-added percent-encoding layer only for minted `<phase>:<32-hex-token>` turns and `parent#agent:child` inspector streams; it never drops the turn filter to guess a different attempt. A confirmed absent or expired snapshot returns 404; an event-store read failure returns retryable 503. The browser must keep those outcomes distinct.

For a native conversation Attempt, the owner's request-round endpoints read the
resident round-entry and usage receipts. Both the list and individual round
return `metadataOnly: true` on each round, with its entry timestamp and, after a
usage receipt commits, its model and numerical token counts. The list covers the
exact Attempt's retained receipts in round order. It is empty before the first
round starts. Explicit turn selections require matching evidence.

`GET /api/v4/conversations/{id}/debug-messages` provides a read-only
approximation from the owner's saved transcript and an optional explicit
`systemPrompt` query parameter. It returns `messages`, `count`, `approx: true`
and an empty `contextManifest`. The projection uses the shared wire
normalization, masks inline media and credential fields in tool arguments,
and omits provider replay data. Request Inspector owns captured per-round
wires and manifests.

The per-round payload may include `rawArchives` metadata for provider-bound
request/response evidence. Bodies remain lazy: consumers read one bounded
window through
`GET /api/v4/tasks/{taskId}/raw-archives/{archiveId}/{request|response}` with
`offset` and `limit` (maximum 1 MiB). Authorization checks both the task and the
archive owner; foreign or deleted evidence is 404. Quota/secret/transport
truncation is explicit in metadata, never presented as a complete raw body.

The same generated contract owns
`GET /api/v4/conversations/{conversationId}/turns/{turnId}/images/{imageIndex}`.
It is a binary carve-out used only by `segmentPayload=refs` for frozen legacy
inline images. `projectionRevision` is an immutable content fence;
`ownerScope` partitions private browser caches but is not a credential. The
auth boundary supplies the current owner to one application service and an
owner-scoped repository query. Responses are PNG/JPEG/GIF/WebP bytes with
ETag/private-immutable/`nosniff`; malformed input is 400, missing or foreign
evidence 404, and a changed projection 409. JSON/SSE paths retain the standard
envelopes; durable projections and the independent-client full response do not
change.

The supported operations are `set`, `remove`, `append`, `truncate`, and
`append_text`; paths are arrays of object keys / array indexes. A consumer MUST
apply a patch only when its current `projectionRevision` equals
`baseRevision` and the envelope revision equals `targetRevision`. Any mismatch,
unknown operation, or invalid path fails closed into an authoritative turns
snapshot. The full turn row remains storage authority.

Sequence gaps, expired cursors, invalid frames, and projection-revision
mismatches converge through one new authoritative snapshot. Push and
cross-tab notifications are invalidation hints only; they never write a
projection directly. There is no attempt-scoped stream or earlier-version
turn API: Conversation Sync v3 is the sole command, snapshot, and event
surface.

The generated event URL supplies `streamClientId` and `streamGeneration` as an
atomic optional pair; delayed or unleased streams terminate with HTTP 204, and
legacy URLs without the pair remain compatible.

Only the generated `createTurn` and `createAttempt` methods retry
automatically, with the same `commandId`; other commands are never retried.

A `regenerate` `createAttempt` on a Turn that is not the latest of its lane
answers `409` with `error.kind` `later_turns_unacknowledged` (or
`later_turns_changed` for a stale acknowledgement) and `laterTurns`
(`LaterTurnsClosure`: count, Turn IDs and, per Turn, lane, actor, time and
first line). Nothing is written. The owner's own request may repeat the
command with `discardLaterTurnIds` naming exactly those IDs to delete them; no
other caller can. Resume operations complete such a Turn in place and never
need it. Rationale and the browser review live in `CONVERSATION_SYNC_V3.md`
("Regenerate discards later history only on the owner's exact
acknowledgement").

### 2.7 Conversation header lifecycle

The sidebar catalog `GET /api/v4/conversations` returns header metadata rows
(`{ok, items}` with `X-Total-Count`, conditional via ETag). A row carries
`busy: true` exactly when the owner's task registry still holds live work for
that conversation (`list_running_tasks(user_id=…)` — carrier- and
wedge-filtered, fail-closed to absent). The ETag covers the returned rows,
including busy state, pagination metadata and optional prefetch. A busy↔idle
transition, a change in the total count on another page, or updated prefetch
data refreshes the cached response.

`contracts/conversation_lifecycle_v1.yaml` is the machine-readable authority
for delete, restore, clone, purge, and trash retention. Delete, restore and
clone use the configured storage authority's owner-scoped transactions. A
restore request outside the caller's active or recoverable records returns
404.

| Action | Endpoint | Success |
|---|---|---|
| Move to recoverable trash | `DELETE /api/v4/conversations/{id}` | `{ok, recoverable, deletedAt}` |
| Restore | `POST /api/v4/conversations/{id}/restore` | `{ok, restored, rev, turnCount}` |
| Clone | `POST /api/v4/conversations/{id}/clone` with `{conversationId,title}` | `{ok, conversationId, rev, turnCount, archiveCount}` |

All three are owner-scoped receipt-backed commands. Delete is locally
optimistic but the Undo action appears only after the server commit. A failed
delete restores the local projection. Restore and clone are server-atomic and
then hydrate through Conversation Sync v3. The client must never fetch a full
transcript to prepare delete, PUT a browser snapshot to restore, or serialize a
browser message array to clone. A source with a pending/running turn returns
409 for clone.
 A successful clone stamps `settings.clonedFrom` with the
source conversation id; the sidebar settings projection exposes that key and
the conversation list renders a copy badge from it.
| Clone | `POST /api/v4/conversations/{id}/clone` with `{conversationId,title}` | `{ok, conversationId, rev, turnCount, archiveCount}` |
| Complete transcript export | `GET /api/v4/conversations/{id}/export?format=markdown` | `text/markdown` attachment `{id}.md`; `{ok, text}` JSON for the default `format=text` |

All three lifecycle commands are owner-scoped receipt-backed commands. Delete is
locally optimistic but the Undo action appears only after the server commit. A
failed delete restores the local projection. Restore and clone are
server-atomic and then hydrate through Conversation Sync v3. The client must
never fetch a full transcript to prepare delete, PUT a browser snapshot to
restore, or serialize a browser message array to clone. A source with a
pending/running turn returns 409 for clone.
 A successful clone stamps `settings.clonedFrom` with the
source conversation id; the sidebar settings projection exposes that key and
the conversation list renders a copy badge from it.

Clone has no aggregate transcript-size ceiling. **Problem:** the clone held
every source Turn projection in memory behind the 8 MiB single-document bound,
so any long agent conversation failed permanently — every retry exhausted
`database_resource_exhausted` and surfaced as a 503. **Decision:** the source
Turn identities are mapped in one pass, then each Turn is materialized,
rewritten and stored one at a time under the per-document
`MAX_TURN_SNAPSHOT_BYTES` bound and the existing transaction envelope bound;
large projections stage as shared blobs. Peak memory and the committed
envelope are therefore independent of transcript length, and a Turn remains
bounded exactly as it is on the ordinary append path. **Alternatives
considered:** raising the aggregate limit spends memory proportional to the
conversation inside one atomic transaction; a chunked multi-transaction clone
loses the single-snapshot guarantee the contract states. The cost is decoding
the source twice (identity pass, then content pass).

The full conversation read (`GET /api/v4/conversations/{id}` without `window`,
and the preview, message-activity and debug-message projections built on it)
has no aggregate transcript-size ceiling either. A transcript above one
storage response is read back in message windows that must all report one
conversation revision; a write between windows returns 409
`database_conflict`, and the client retries the read.

Export is the human-facing record, not a model read: `format=markdown` pages
the authority and renders **every** message, refusing the file when the pages
cannot be stitched from one conversation revision or do not cover
`msg_count`. The default `format=text` keeps the bounded HEAD+TAIL prose
reference used by `@`-mention injection. The native handler uses a common
revision for the first three and last sixty messages, labels omitted messages,
and uses the conversation reference renderer for text blocks and optional tool
details. A change between the two reads returns 409 with reason
`conversation_changed_during_export`.

Compaction archive inspection is owner-scoped; metadata stays cheap and the drawer opens the selected post-compaction result:

| Action | Endpoint | Success |
|---|---|---|
| List archive metadata | `GET /api/v4/conversations/{id}/compactions` | `{ok, compactions, count}` without transcript bodies |
| Read summary projection | `GET /api/v4/conversations/{id}/compactions/{archiveId}?includeMessages=false` | `{ok, archive}` |
| Read raw transcript snapshot | `GET /api/v4/conversations/{id}/compactions/{archiveId}` | `{ok, archive, messages}` |
| Read post-compaction messages | `GET /api/v4/conversations/{id}/compactions/{archiveId}?view=post` | `{ok, archive, view:"post", postMessages, postSnapshot}` |
| Download pre-compaction snapshot | `GET /api/v4/conversations/{id}/compactions/{archiveId}?download=true` | unwrapped JSON attachment `{archive,messages}` |
| Download post-compaction result | `GET /api/v4/conversations/{id}/compactions/{archiveId}?view=post&download=true` | unwrapped JSON attachment `{archive,view:"post",postMessages,postSnapshot}`; no pre-compaction body |
| Run idle manual compaction (ordinary conversation) | `POST /api/v4/conversations/{id}/compact` | `{ok, archiveId, tokensBefore, tokensAfter, tokenCountKind:"estimated", msgsBefore, msgsAfter, reductionPct, summaryPreview, receipt}` |
| Schedule a working-view compaction (protected conversation, or any conversation whose task is running) | `POST /api/v4/conversations/{id}/compact` | `{ok, scheduled:true, alreadyScheduled, requestId, requestedAt, protection, appliesAt}`; `protection` is `coordinator`, `project` or null (busy ordinary conversation); `appliesAt` is `next_model_call` (a running reply was woken) or `next_reply` |
| Cancel a scheduled working-view compaction | `DELETE /api/v4/conversations/{id}/compact/scheduled/{requestId}` | `{ok, cancelled, applying}`; `cancelled` is false when that request is no longer pending |

Synthetic compaction ids (the unified `ledger-synthetic:` prefix, legacy `ledger-sync:`/`ledger-overflow:`, and failure bridges `summary-failed:`/`summary-declined:`/`summary-aborted:`/`summary-cancelled:`/`summary-rejected:`/`failed:`) are event correlation keys only: they are never returned by the archive listing and do not resolve through the archive endpoints above; normalization and UI filter them out of snapshot actions. Their `snapshotKind` is `none` and unmeasured zero counts use `tokenCountKind: synthetic_zero` (not `estimated`).

The native download uses the same owner-scoped archive read as inspection. The
pre-compaction download includes saved messages even with
`includeMessages=false`. The post-compaction download reads the saved
post-compaction view and adds a `-post` filename suffix. Both views return an
unwrapped UTF-8 JSON attachment. `HEAD` returns its filename and byte length.

Manual compaction never rewrites a protected conversation: Coordinator contexts
and other conversations in a project with a coordinator binding history keep
their canonical source/report Turns, Attempts, binding and budget references.
For them the same request returns 200 with `scheduled: true` and records one
durable owner-scoped marker, also while a task runs; no summary is purchased
and no archive or Turn changes in the request. The route checks the owner's
project binding history even after unbinding. A failed check stops admission
before it creates a marker, archive or summary. The conversation's next model
call compacts its working view, and ordinary checkpoint publication adopts it,
which retires the marker. Repeating the request while it is pending returns the
same `requestId` with `alreadyScheduled: true`. Ordinary conversations keep the
idle-only rewrite; while their task runs the same request schedules the
working-view marker (`protection: null`) instead of returning 409, and a
withdrawn request is never applied by a later model call. The storage authority
checks the project binding again inside the canonical compaction transaction.
When that command carries a `manual_archive` result, it finalizes the root
archive identified by the summary marker in the same transaction. The pending
archive must belong to the same conversation and record the expected source
revision. Completion requires a verified summary receipt and its post view.
A rejected or stale rewrite leaves the pending archive available for recovery.
No idle fresh-context endpoint or
implicit rebind is provided; see
[CONTEXT_COMPACTION.md](../CONTEXT_COMPACTION.md#coordinator-context-lifecycle).

Archive metadata uses `schemaVersion=tofu.compaction-archive/v3`, millisecond
`createdAt` and `tokenCountKind=estimated`; `payloadSize` measures stored-document bytes.
Default/pre reads return unchanged input, except that a snapshot larger than the archive
messages budget returns one leading `role:"system"` boundary notice (counts in
`_compactionArchiveBoundary`) followed by its exact newest messages that fit
([CONTEXT_COMPACTION.md](../CONTEXT_COMPACTION.md), "Archive messages budget");
`view=post` returns the saved compactor result,
not subsequent runtime recomposition, admission or provider adaptation.
`postSnapshot` declares `stage:"compaction_result"`, `status:"captured"|"unavailable"`,
`includesRuntimeRecomposition:false` and `includesProviderAdaptation:false`.
Captured proves an array exists, not dispatch/acceptance or absence of surviving runtime blocks.
Missing arrays stay `null`, captured empty arrays stay `[]`; viewer/exports preserve that distinction
and selected view, never substituting pre data or reconstructing old snapshots from current state.
`model`/`taskModel` names the task model, not the summary model. `trigger` distinguishes
`working_set`, `window`, `force`, `reactive`, `manual`; older automatic runs may say `force`.
`tokensAfter` estimates the complete compaction-stage messages, not the summary or later request.
The archive `summary` field contains the narrative. The complete accepted handoff,
including the source-derived continuity packet when present, lives in `postMessages`;
receipt `summary.chars` counts that complete handoff, not only the narrative.

The selected archive's summary/full projection carries a bounded `receipt` governed by [`contracts/compaction_receipt_v1.schema.json`](../../contracts/compaction_receipt_v1.schema.json).
It records status, strategy/implementation, continuation, retention (at most eight recent paths), summary duration/usage/route, economics/evidence, context-budget evidence and deterministic recovery.
`summary.complete` differs from `accepted` (adopted); incomplete output is never usable text. Summary route is not `archive.model`/`taskModel`; absent legacy fields remain unknown.
`summary.route.providerId` names the selected execution pin, not necessarily the billing provider; actual attempt identities live in `summary.cost.calls`.
Selection-time `route.costBasis` is a bounded opaque diagnostic string, not the `summary.cost.costBasis` billing enum or proof of known spend.
`summary.cost.known` and `economics.pricingKnown` govern cost/payback certainty; USD values are metered API-equivalent estimates including failed/rejected attempts, not subscription charges or proven savings.
With known pricing, explicit `paybackRounds:null` means no finite estimate; an absent value remains unknown.
`contextBudget` separates recorded rendered prompt, route capacity, safety ceiling/reserve and economic target (not a limit).
It describes the recorded main-route decision snapshot, not the summary route or proof of the final provider request.
The receipt is capped at 32 KiB and never duplicates summary/transcript bodies. Lists expose only `hasReceipt`, `resultStatus`, `resultStrategy` and a 240-character summary preview, not full receipts.
Receipt scans are bounded by 32 KiB per row and the 200-row default. Pre-v40 archives have an empty receipt and `legacy` status.

`conversation.purge` and `conversation.trash.prune` have no ordinary HTTP
surface. Purge is maintenance/test cleanup; retention prune permanently removes
trash older than 30 days in bounded oldest-first pages.

### 2.8 Experiment capabilities and decisions

The durable experiment definition is authored in
`contracts/experiments_v1.schema.json`; the architecture and extension rules
live in [`modules/experiments.md`](../modules/experiments.md).

`GET /api/v4/experiments/capabilities` returns the standard success envelope
plus `contractVersion: "tofu.experiment-plugin-catalog/v1"` and a `plugins`
array. Entries contain callback-free strategy schemas, metric units/directions,
analyzer IDs, versions, and implementation digests. The endpoint never returns
Python entry points or executable callbacks.

`GET /api/v4/cost-experiments/report?days=1..90` returns `contractVersion: "tofu.experiment-report/v1"`, `experimentId`, `specDigest`, operational `lifecycle`, fixed-cohort counts (`maximumAssignmentUnits`, `observedAssignmentUnits`, `analyzedAssignmentUnits`), `arms`, descriptive `comparison`, collection `funnel`, and a versioned `decision`. The storage authority filters by explicit `user_id`, exact experiment ID, and completion window before applying its row limit. `truncated` or `invalidRows > 0` invalidates the decision; a partial report may remain descriptively useful but is never promotion evidence. Legacy task-result recovery resumes backend-neutral record cursors in pages of at most 256 source rows (eight BLOBs per SQL fetch) and has a 10,000-row source ceiling; reaching that ceiling sets `truncated` instead of restarting an unbounded scan or silently promoting from partial evidence. For a versioned run with `started_at_ms`, storage and in-process filtering begin at that server-owned start even when `days` requests a shorter display window; `analysisStartVerified=false` or `analysisSealVerified=false` blocks inference for legacy runs whose complete lifecycle window cannot be proven. Assignment-only checkpoints are retained in the cohort denominator; `decision.blockers` includes `pending_exposures` while an earlier exposed task has no terminal metric observation.

The decision fields have deliberately distinct meanings:

- `sampleReady`, `pricingReady`, `qualityReady`, `latencyReady`: individual
  collection gates;
- `analysisClosed` / `fixedHorizonReached`: the ID is irreversibly sealed and
  its precommitted first assignment-unit cohort is complete;
- `ready` / `decision.decisionEligible`: all required valid evidence exists;
- `comparison.pointEstimateOptimizedCheaper`: descriptive sign of the frozen
  analysis cohort only;
- `comparison.allObservedCostPerConversationDeltaPct`: diagnostic over all
  observed outcomes, never a decision input;
- `promotionEligible`: every statistical and guardrail gate passed;
- `comparison.optimizedIsCheaper`: compatibility alias for
  `promotionEligible`, never the raw point estimate;
- `decision.blockers`: stable machine-readable reasons for a denied decision.

Clients must default deny on missing/unknown decision fields. In particular,
they must not infer promotion from a negative percentage delta.

### 2.9 Model-routing v2

The machine-readable authority is
[`contracts/model_routing_v2.schema.json`](../../contracts/model_routing_v2.schema.json);
the runtime owner is `packages/tofu-model-routing/`. One revisioned
`tofu.model-routing/v2` aggregate belongs to each explicit owner/tenant
boundary. It contains Creators, official Models, Providers, the owner's
ProviderAccess resources, Connections, redacted Credential metadata,
Offerings, and Deployments. Route is a bounded runtime computation, never a
persisted configuration entity.

Per-endpoint request/response payloads for this route family are declared in
[`contracts/api_v1_model_routing.yaml`](../../contracts/api_v1_model_routing.yaml)
and generated into packages/tofu-core-utils/src (server-side
runtime validation authority) plus
`frontend/src/api/api-v1-model-routing.generated.ts` (type-level mirror).
Entity fields reference the aggregate schema above — never restate them.
Write routes validate request bodies fail-closed against the generated
schemas before any repository mutation, and
packages/tofu-server/tests keeps the route surface and live
success envelopes in lockstep with the contract. Regenerate with
`make contracts`; drift is rejected by
`make contracts-check`.

| Endpoint | Contract |
|---|---|
| `GET /api/v4/model-routing` | Returns `{ok, revision, model_routing}`; the document is safe for inspection and contains no credential plaintext. |
| `PUT /api/v4/model-routing` | Accepts `{expected_revision, model_routing}` to replace the aggregate, or `{expected_revision, codex_registration_enabled}` to explicitly enable automatic registration for the active Codex account or disable it for this owner's accounts. The two operations cannot be combined. Enabling records an authenticated catalog baseline without granting existing models. Disabling stops future automatic acquisition without removing grants already issued. A stale revision is `409 model_routing_revision_conflict`. |
| `GET/POST /api/v4/providers` | Lists or creates ProviderAccess bundles inside the same aggregate. |
| `GET /api/v4/providers/templates` | Lists secret-free onboarding recipes as `{ok, items}`. Recipes are setup hints, not routing authority. |
| `POST /api/v4/providers/templates/compile` | Accepts `{template_key, selected_model_ids?}` and returns a secret-free v2 ProviderAccess bundle for client-side review/staging; it does not persist. |
| `POST /api/v4/providers/probe` | Authenticated discovery that returns transport facts plus a secret-free v2 ProviderAccess draft. It does not persist or echo credential plaintext. For a matching `subscription` template endpoint it also records a secret-free last-good local template drop-in, so the next static cold start uses the discovered roster. `listed_model_count` above `model_count` means the draft holds the ranked part of an oversized listing. |
| `POST /api/v4/providers/{provider_id}/listed-models/import` | Lists the provider's `/models` with its saved credential and add-only imports every listed model not yet present, returning `{provider_id, listed_model_count, added_model_count, revision}`. An unknown provider is 404; `provider_listing_unavailable` and `provider_listing_empty` are 400. |
| `GET/PATCH/DELETE /api/v4/providers/{provider_id}` | Reads, CAS-replaces, or deletes one Provider and its owner access resources. |
| `PUT /api/v4/model-routing/credentials/{credential_id}/secret` | Replaces one encrypted credential secret outside the aggregate and advances its revision. |
| `POST /api/v4/model-routing/migration/plan` | Produces a redacted, non-writing import plan and entity counts. |
| `POST /api/v4/model-routing/migration/commit` | Re-plans, validates, stores encrypted secrets, and commits once; failure keeps the old authority inactive and stores a recovery receipt. |

`GET /api/v4/oauth/status?provider=codex` is the single explicit owner-initiated subscription status read from opening Settings. It settles every connected OAuth subscription's authenticated catalog before projecting status; ordinary all-provider status reads and repolls do not perform upstream discovery. Each successful provider listing replaces that owner's last-good static login roster. Codex's fresh account-bound response still establishes a complete baseline when no `codex_seen_history` exists and grants newly discovered, registered, visible wires to the exact bearer account through the shared registration CAS; other OAuth subscriptions receive ordinary new-model grants through the same admission boundary. Retained opt-outs, revocations, disabled Offerings, prior observations and plan keys are never written into snapshots; the explicit `codex_registration_enabled` command remains the owner opt-in/opt-out control for later automatic grants.

Full-document and provider-bundle edits may omit account-bound Codex grants to preserve them, or submit a subset to revoke automatic access to specific wires for that credential across accounts. They cannot create or widen account-bound grants.

A full-document or Provider bundle write rejects `providers[].models`,
`aliases`, `request_ids`, configured `routes`, plaintext credentials,
dangling references, duplicate entity identities, and a provider-scoped wire
ID that maps to more than one Deployment. A ProviderAccess aggregate and its
Connections, Credentials, Offerings, and Deployments change under one revision
CAS. Secret writes are independently encrypted and owner-scoped; responses
return only opaque references and bounded key hints.

Native chat and agent requests select one of two structured forms:

```json
{"model":{"creator_id":"openai","model_id":"gpt-x"},
 "routing":{"preferred_provider_id":"provider-a"}}
```

```json
{"model":{"provider_id":"provider-a","offering_id":"pending-offering"}}
```

The first form selects an official Model and may prefer a Provider. Preference
does not hard-lock a Connection or Deployment. The second form is only for a
provider-scoped pending identity; it cannot fail over to another Provider and
cannot carry a conflicting Provider preference. Routing may also specify
required capabilities, context, protocol/cache affinity, and an explicit price
budget. Those values are hard eligibility gates.

OpenAI/Anthropic compatibility requests retain their standard string `model`.
Tofu extensions are `tofu.creator_id` and
`tofu.preferred_provider_id`; the top-level
`tofu_creator_id`/`tofu_preferred_provider_id` spellings are equivalent.
When a string is not unique, the API returns
`model_selector_ambiguous` plus structured candidates. Provider-scoped wire
ID lookup occurs only when a Provider preference is present. A string
`model@provider` is always rejected as
`legacy_model_selector_removed`.

Candidate compilation first filters ProviderAccess/Connection/Credential/
Offering enablement, Credential authorization/quota, Offering identity/stale/
capability/context/price state, Connection protocol and scoped health.
Deployment probe evidence is diagnostic; request names have no enablement state.
It orders eligible candidates by operator priority, health, cache affinity,
connection/deployment priority, latency, and Offering price, preferring a
healthy preferred Provider; once every route for the selected official Model
fails it may choose the highest-quality compatible Model under the same policy.

Health failures apply only at their factual scope: a missing wire route affects
the Deployment, network failure the Connection, 401/402 the Credential, and 403
the Credential×Deployment authorization. Configured `enabled` state is never
rewritten from transient health. A directory miss marks the Offering stale without deleting it.

Every new turn stores a bounded, redacted `RouteSnapshot`: requested Model,
Provider preference, actual ProviderAccess/Offering/Deployment/Connection,
credential metadata, wire ID, and transition reasons. Cross-provider and
cross-model transitions appear in the turn activity timeline without changing
the conversation's saved preference. Reads synthesize a legacy snapshot for
old turns and never rewrite them.

Image generation, transcription/audio-chat, text-to-speech, OpenAI-compatible
embeddings, video storyboard generation, and knowledge-asset vision enrichment
use the same owner boundary through
`packages/tofu-model-routing/`. Authenticated capability/model lists include
only enabled, authorized routes and never credential material; probes do not override visible controls.
Adjacent capability projections from one request read one owner authority
revision and share one request-scoped normalized candidate compiler; they do
not retain cross-request authorization caches or repeatedly normalize the
aggregate per Offering.
Each execution mints a request-only slot group, pins dispatch to that group,
and disposes it in `finally`; dedicated speech, transcription, and embeddings
endpoints require an OpenAI-compatible cloud or managed-local Connection.
Long TTS jobs share one bounded route group across their worker fan-out.
`/api/v4/images/models` and
`/api/v4/audio/capabilities` are therefore owner projections, not views of a
process-global dispatcher. Image route rows also carry the confirmed Model's
`creator_id` and, when documented, its effective `media_profile` (registered,
else maintained official facts; see
[`MODEL_REGISTRATION.md`](../MODEL_REGISTRATION.md#model-kinds-and-media-facts)).

The stdlib repair launcher stages first-run provider facts as a bounded,
secret-free `tofu.bootstrap-provider-stage/v1` document. After the Sidecar is
ready, startup initializes an empty personal-owner v2 authority when necessary,
imports the provider credential through the repository secret channel, and
consumes the stage. An already-active authority follows the same idempotent
reconciliation path; no new bootstrap write targets `server_config.providers`.

The public `GET /api/v4/capabilities` response advertises
`model_routing.endpoint=/api/v4/model-routing` and
`contract_version=tofu.model-routing/v2`; it does not publish an owner model
catalog or infer owner-only voice availability. Authenticated clients use
`/api/v4/audio/capabilities` for that projection. `POST /api/v4/server-config`
rejects `providers`, `models`, and
`model_catalog` with `legacy_model_routing_state_removed`. The former
`/api/v4/model-catalog` surface is not registered.

The same response carries `environment`, this kernel's environment-capability
snapshot (owner `packages/tofu-core-rs/src/tools_catalog/`; schema
`ENVIRONMENT_SECTION_SCHEMA`, the handler's declared response):
`{revision, local_kernel, capabilities}`, where `capabilities` has one
`{available, reason}` entry for each of `shell`, `git`, `python`, `uv`,
`node`, `browser`, `devices` and `lan_discovery`. `reason` is null when
available, otherwise `not_installed`, `local_kernel`, `loopback_bind` or
`disabled`. The section holds booleans and reason codes only, never host
paths. The snapshot is probed once per boot (right after readiness, or by an
earlier first turn), again after a model shell command finishes, and on the
authenticated re-scan `POST /api/v4/capabilities/environment/refresh`, which
returns `{environment}`. `revision` increases only when a probe observes a
different result, and equal revisions mean equal tool exposure: tools whose
declared capability is unavailable are not exposed to the model, and a changed
result applies from the next turn's tool assembly. A local kernel reports
`devices` and `lan_discovery` unavailable with reason `local_kernel`.

Artificial Analysis is an external, read-only Model enrichment, not a catalog authority. Authenticated owners read `GET /api/v4/model-intelligence/aa`, explicitly refresh with `POST /api/v4/model-intelligence/aa/refresh`, and save or clear their encrypted owner-scoped key with `PUT /api/v4/model-intelligence/aa/key` (`{api_key}`, maximum 256 characters). Responses expose only status, redacted key source/hint, attribution, fetch time, the AA Intelligence Index version every score belongs to (`index_version`, major.minor as AA reports it, null while unknown), and published scores keyed by exact `creator_id::model_id` (a Model AA lists without a current-version score has no entry); they never include the plaintext key or any ProviderAccess, Offering, Deployment, alias, or Route. Each score entry records its exact matched AA row's name/slug, headline metrics, reasoning `effort` when AA names one, AA's published per-token `pricing` (`input`/`output`/`cache_read`/`cache_write`, USD per 1M tokens) and Intelligence Index `cost_per_task`/`total_cost` when published, and `variants` — every other scored reasoning-depth row of the same base AA identity (Low/Medium/High/Xhigh/Max/Persistent/Non-reasoning/Reasoning) with its own effort, metrics, identity and cost. Exact matching never substitutes a variant-prefix row for a canonical Model. Ordinary reads never wait on the external network: a bounded 24-hour public dataset cache is served while one background refresh refills stale data. OpenRouter pricing is a second external Model enrichment with an explicit write policy. `GET /api/v4/model-intelligence/openrouter-pricing` returns a read-only report that buckets each canonical Model as priced, fillable, official-covered, openrouter-free, unmatched, or drift (a priced Model whose USD list price disagrees with the OpenRouter row by more than 25% blended — a cross-check signal, never an auto-rewrite). `POST /api/v4/model-intelligence/openrouter-pricing/refresh` force-fetches the public keyless catalog and CAS-writes `list_pricing` only onto unpriced Models whose Creator has no official-direct coverage in the maintained pricing tables; officially priced Models are never rewritten, and all-zero OpenRouter rows never become a $0 list price (unknown stays unknown instead of impersonating an official free tier). The dataset shares the same bounded 24-hour cache/background-refresh budget as the AA enrichment.

### 2.10 Compact MCP tool summary

`mcp_tool_summary` is the shared, additive projection used by the per-turn
context rail:

```json
{"servers":[{"name":"github","count":26}],"total":26}
```

`servers` is deterministically sorted, contains only live or transparently
parked servers with at least one enabled tool, and `count` / `total` describe
tools currently visible to the model. The projection is computed from the
bridge's cached catalog under its lock; it never performs `tools/list` and
contains no descriptions, input schemas, credentials, or filesystem paths.
Failure degrades to `{servers:[],total:0}` and may not fail the response whose
primary operation already succeeded.

The field is returned by `GET /api/v4/server-config` (piggybacking on the
required first-screen model/config request), `GET /api/v4/mcp/catalog` (the
Settings refresh), and `PUT /api/v4/mcp/servers/<name>/tools` (after the tool
filter is hot-applied). `GET /api/v4/mcp/tools?server=<name>` remains the
demand-only detailed schema surface for an expanded Settings card; ordinary
page startup does not call it.

### Private conversation settings

Problem: round-tripping a client settings snapshot must not roll back a durable
MCP declaration reset/freeze or install malformed declaration state.

Decision: `packages/tofu-conversation-sync/` owns the private-key policy.
`_mcpWireDeclarations` remains in the configured conversation settings store but
is not public settings. Generic settings PATCH, legacy tool-state PATCH, and
turn create/append/queue defaults ignore this key regardless of its value;
settings/config resolvers emit only their existing allowlisted fields. Normal
public fields still merge. Filter the incoming patch before the storage merge,
not by reading and restoring a private value: parallel reset/freeze writers
must keep the storage authority's atomic merge / snapshot CAS guarantees.
Conversation detail, catalog and sync snapshot projections omit the slot for
SQL Sidecar and native (daemon or embedded) application backends. Trusted
`conversation.get` reads retain it for `MCPDeclarationStore`, whose internal
`conversation.settings.update` replace + `expected_settings` CAS is unchanged.

Alternatives rejected: route-only filtering leaves create/queue and legacy
write paths open; filtering trusted storage reads breaks CAS; moving the slot
to another database creates a second conversation lifecycle authority.

### 2.11 Deployment feature-flag snapshot

`GET /api/v4/server-config` carries a nested `feature_flags` object so the
required first-screen config read is also the browser's normal flag read. The
core keys are `pptx_translate_enabled`, `cache_extended_ttl`, `debug_mode`,
and `artifacts_enabled`; registered plugin
keys are additive booleans. `GET /api/v4/features` remains the compatibility
and failure-isolation endpoint and returns the same live projection at the
top level beside `ok`.

Both routes read the one `lib.features_store.feature_flags_snapshot`
authority. Its public projection is limited to 256 entries; names must match
`^[a-z][a-z0-9_]{0,79}$`, envelope-reserved names and base-key collisions are
omitted, and values are normalized to booleans. The snapshot contains no
credentials or user state: these flags are deployment-wide switches, not a
single-user shortcut in a repository boundary.

An optional projection failure yields `{}` in `server-config` and may not fail
that response's primary operation. A browser then calls the dedicated endpoint
once; this also keeps a newer browser compatible with an older server. A valid
piggyback snapshot means ordinary startup issues no `/api/v4/features` request.

### 2.12 Owner-scoped chat attachments

The canonical attachment wire object is `TurnMediaAttachment` in
[`contracts/conversation_sync_v3.yaml`](../../contracts/conversation_sync_v3.yaml).
It is bounded metadata, never the original binary or extracted evidence.

| Endpoint | Contract |
|---|---|
| `POST /api/v4/media/attachments` | Multipart field `file`; documents are capped at 50 MiB, parsed into the owner-scoped Knowledge authority, and returned as `{ok, attachment}`. |
| `POST /api/v4/videos/upload` | Multipart field `file`; reserves launch-profile analysis capacity (503 when full), validates the bounded upload, commits the original, and returns the canonical `attachment` plus legacy top-level status aliases. |
| `GET /api/v4/media/attachments/<id>` | Returns canonical owner-resolved metadata as `{ok, attachment}` or 404. |
| `GET /api/v4/media/attachments/<id>/source` | Streams the original with private/no-store, nosniff, conditional/Range behavior; `download=1` selects attachment disposition. |
| `DELETE /api/v4/media/attachments/<id>` | Explicitly removes a draft or attachment-only document. Removing the attachment from a shared document preserves the library copy. `draft=1` cancels only an unretained composer draft. Returns 409 if a concurrent scope change makes the requested removal invalid or a composer draft has already been retained. |
| `GET /api/v4/videos/<id>` | Compatibility status projection backed by durable attachment metadata after the transient worker registry expires or the process restarts. |

The native composer document parser indexes plain text, CSV/TSV, RTF and Word
DOCX main-story text, including text inside tables. DOCX reads its main XML
member within the 8 MiB Office XML limit and streams the original package on
source download.

The authenticated owner is explicit at every repository call. IDs and all
client-supplied attachment metadata are untrusted: turn creation resolves each
ID again, drops missing/foreign IDs, deduplicates them, and caps the list at 20.
New turns persist these references only in `projection.attachments`. A project
lead's message tools attach files the same way: `packages/tofu-turn-lifecycle/`
admits only files the sender can read and stores them as these retained
attachments, so a Worker's input Turn carries ordinary `projection.attachments`
([PROJECT_COORDINATION.md](../PROJECT_COORDINATION.md), "Attachments on lead
messages"). The conversation surface shows a `document` attachment whose
`mimeType` is `image/*` as an image thumbnail, opened from its `sourceUrl`.
A ready attachment with no extracted text and no image (an archive, audio,
any binary) projects to the model with its stored original's path. Historical
`pdfTexts` and `videos` remain readable for imported/old conversations but are
not emitted by the unified upload path.

Video analysis readiness is not a send precondition. A `processing` reference
is valid and model projection reports that state; ready evidence is resolved
only when a model request is composed. Original bytes and derived evidence are
never serialized into conversation JSON or ordinary API logs.

### 2.13 Started chat model-request lifetime

Once provider dispatch starts, execution ownership is independent of the HTTP
observer. Closing a browser, SSE response, or push socket does not abort a
task-backed model request. During upstream stream consumption, database,
presence, push-bus, webhook-listener, and cross-process abort-probe work cannot
run synchronously on that ingress path; bounded task memory remains the live
SSE source. The first post-provider event re-enters authoritative convergence;
if storage is still unavailable its authoritative push remains withheld.
Speculative read-only tool prefetch is also non-authoritative: a failed pool
submission falls back to ordinary post-stream execution and cannot escape
through the provider callback.

`POST /api/v4/chat/stream-direct` follows the same execution rule. Because it
is intentionally a relay with no task/replay handle, a disconnected caller
cannot retrieve the detached result: the server consumes and validates it,
drops relay-only chunks, and holds its admission lease until upstream settles
or its finite deadline expires. The route uses the same authenticated
structured ModelRef resolution, request-scoped provider group, billing
reserve/settle, usage accounting, cgroup headroom guard, and finite production
429 allowance as the task-backed surface. Its default deadline is 600 seconds
and the request override is capped at 900 seconds. OpenAI SSE has no retraction
frame: a provider retry is transparent only before the observer sees output;
after visible output, an attempt restart ends with a typed error instead of
combining discarded and authoritative attempts. Bounded relay overflow is also
terminal and never drops text before publishing `finish_reason=stop`. Callers
requiring reconnect/replay use `POST /api/v4/chat/completions`.

Task-backed chat, compatibility chat, and direct chat bind their request route,
billing reservation, and exact admission lease to one operational
`ExecutionSession`. Terminal resource settlement happens once and precedes a
success terminal frame. Durable billing recovery and admission TTL recovery may
produce a `deferred` receipt; a non-recoverable resource failure is a typed
error, never `finish_reason=stop`. Deadline reconciliation requests owner
cancellation and never releases resources underneath a live provider call.

Explicit owner Stop/supersede, provider or network failure, transport
deadlines, shutdown, crash, and power loss can still terminate work; a crash can
lose memory-only increments from the current provider call before convergence.
A task without a conversation writes its task row once per round, at the round
end, so a crash between a round's provider return and its round end also drops
that round's narration from its cold row; `code_exec`'s fenced boundary still
writes before code runs
([sampled checkpoints](../modules/task_engine.md#persistence-discipline)).

### 2.14 Project-path selection and recent history

`PUT /api/v4/project/paths` is the single browser command for selecting one or
more local project roots:

```json
{
  "paths": ["/workspace/primary", "/workspace/extra"],
  "readOnlyPaths": ["/workspace/extra"],
  "recentPaths": ["/workspace/primary", "/workspace/extra"]
}
```

`recentPaths` is optional. When present it contains at most 32 non-empty path
strings of at most 4,096 characters and must be a subset of `paths`. The route
validates the complete recent intent before mutating project state, reconciles
the project roots, then touches the canonicalized paths through one explicit-
owner Sidecar batch. Conversation restore sends only its primary root as recent
intent; an explicit multi-root apply sends the primary-first bounded prefix
(all selected roots when there are at most 32). The browser preserves every
authoritative project root when it applies this projection cap. Invalid project
selection can therefore never poison recent history, while normal restore falls
from two HTTP commands to one and an ordinary N-root apply from 1+N to one.

Recent history is a reconstructible navigation aid, not project authority. A
Sidecar failure after successful project reconciliation is logged and does not
roll back or fail the valid selection; omitting `recentPaths` retains the
side-effect-free reconciliation behavior used by background/status callers.

### 2.15 Conversation resolver fusion and settings commit

`PATCH /api/v4/conversations/{id}/settings` merges the caller's public
settings through an owner-scoped transaction on the selected authority. The
write preserves the conversation's activity timestamp. Both SQLite and
TofuDB use the same native request.

lib/conv_config/ remains the only merge-policy authority. A send that needs
both runtime config and the settings snapshot persisted with its accepted Turn
uses one additive form of the existing resolver:

```json
{
  "conv_settings": {"model": "active composer snapshot"},
  "settings_conv_settings": {"model": "stored conversation snapshot"},
  "overrides": {"model": "live toolbar override"},
  "server_defaults": {"serverModel": "configured default"},
  "is_active": true,
  "include_settings": true
}
```

`POST /api/v4/conversations/config/resolve` returns its ordinary canonical
config plus a canonical `settings` object when `include_settings` is true.
`settings_conv_settings` is optional and defaults to `conv_settings`; the
browser supplies it because an active send may project a workbench path that
must not replace the conversation's stored path. Both projections share the
same override snapshot. An older server ignores the additive request members
and omits `settings`; the browser then uses the retained
`POST /api/v4/conversations/settings/resolve` compatibility read.

For a server-owned conversation,
`PATCH /api/v4/conversations/{id}/settings/resolve` accepts only
`{conv_settings, overrides}`, resolves the canonical patch at backend
authority, and commits it through the same owner-scoped
`conversation.settings.update` command, conflict mapping, notification, and
idempotency boundary as `PATCH .../settings`. A new browser probes this fused
route once per page: a 404 falls back to the legacy resolve-then-PATCH pair and
disables further probes until reload; any other failed response is returned
without a second mutation attempt. `_localOnly` drafts remain cache-only.

Every settings resolution treats the model choice (`model`, `modelRef`,
`preferredProviderId`) as one unit: a conversation that already names a model
keeps its own, and only one without a choice adopts the overrides'. A
`{creator_id, model_id}` reference binds routing, so the stored `model`/`preset`
follow its `model_id`; offering references and legacy picks keep their name.
Merging the fields independently let a save made with another conversation's
composer state pair this conversation's model name with that conversation's
reference. Persisted settings writes keep the choice coherent: a partial patch
that changes `model` without `modelRef` clears a stale reference (and
`preferredProviderId`, like the composer's model switch), while ordinary Turn
admission heals a split stored/composer choice to its routed reference instead
of rejecting the message. Contract: `ResolveConvSettingsTest` in
the owning crate's test suite.

**Ordinary text submission.** `POST /api/v4/conversations/{id}/turns`
admits an authenticated human text message on an idle lane with a stable
`commandId`. The selected storage authority creates the human Turn, assistant
Turn, Attempt, and resident worker job in one transaction. Replays return the
original Attempt. Admission checks the observed conversation revision or
absence, the lane, and the conversation Stop timestamp before committing new
work. The server records the send timestamp at HTTP ingress, before reading
the request body or resolving authentication. The worker job carries the
admitted owner and tenant. Project and Worker
bindings, external runtimes, media inputs, and active-lane injection have
separate admission rules.
Both storage authorities return an aborted receipt when Stop wins before
Turn birth, without publishing a replay event or enqueuing a worker.

The generated browser's default `GET /api/v4/conversations/{id}/sync` reads
the same authority while a resident job is queued or running. The reference
view defers eligible settled tool results behind owner- and revision-bound
URLs, preserves live projection data for replay, and omits the provider-only
fields also omitted by the browser event stream.
The corresponding `/turns/history` cursor page applies the same selectors
before returning the older Turns.

An ordinary submission may carry the composer's bounded `folderId` and the
conversation's `autoTranslate` preference. Both are presentation metadata:
the folder is persisted through resolved conversation settings, and
`autoTranslate` never selects a different execution owner merely because the
message contains CJK text. Browser-supplied `tools`, `_explicitToolSchemas`
and `providerRoute` are ignored rather than forwarded: the resident owner
rebuilds the Turn config from the server-owned whitelist, so a stale local
tool preference cannot block an ordinary message. Project, worker, flow and
plan bindings retain their separate admission rules.

An ordinary attended conversation may also carry the owner's project roots
(`projectPath`, `projectPaths`, `readOnlyPaths`). Admission verifies every root
is an existing absolute directory, carries the canonical paths in the
execution identity, and never creates or rewrites the project directory. Such
a chat remains an ordinary conversation: it does not become the project
Coordinator and does not inherit the Coordinator's dispatch scope. Worker,
flow, plan, autopilot and other declared-owner conversations keep their
dedicated admission.

Ordinary text submissions accept `replyQuotes` as an array of strings.
The submitted Turn keeps the message text and quoted excerpts separately.
The resident worker renders the excerpts as quote blocks in the model prompt,
including when replaying earlier Turns. Regeneration reads the saved excerpts,
and its revision-bound `inputUpdate.replyQuotes` can replace or clear them.

The composer can attach an owned conversation by ID in `convRefs`, including
submissions that contain only references. This requires conversation scope.
Admission records the stored title and ID on the input Turn. The resident worker
reads each referenced transcript through the same owner-scoped head and tail
projection as text export. A changed projection during the read aborts the model
invocation. A missing reference on the submitted Turn requires a new submission
or an edit. Older inaccessible references appear as unavailable text in later
model context. Regeneration can replace or clear references through the same
revision-bound input edit.

The browser can regenerate an ordinary reply at the end of its lane
through `POST /api/v4/conversations/{id}/turns/{turnId}/attempts`. The
existing Turn keeps its identity. The storage authority checks both the
observed conversation revision and the supplied projection revision, applies
the Stop fence, and atomically binds the new Attempt to a durable worker job.
The worker rebuilds the prompt from the original input Turn. An ordinary
`inputUpdate` may edit that same submitted Turn when its supplied
`expectedInputProjectionRevision` still matches. If `inputUpdate.images` is
present, its ordered list of owned image references replaces the image list.
An empty list removes all images. Omission keeps the retained images. The
storage authority resolves the attachment IDs and commits the edit and worker
job together. Inputs shared by another lane remain protected. For a settled
suffix in the same lane, the browser shows the authority's 409 LaterTurnsRefusal
before asking the owner to discard the listed Turns. The confirmed command sends
the exact `discardLaterTurnIds` and echoes `laterTurnsReviewRevision` as
`config.discardLaterTurnsReviewRevision`. A changed revision, a live later Turn,
or any saved branch view prevents deletion. Repeated command IDs return the
original Attempt.

An interrupted ordinary text reply can submit the advertised `continue`
anchor to the same endpoint when its source Attempt has a completed, owned
resident checkpoint. The authority checks the source Attempt, conversation,
Turn and archive together before atomically accepting the successor and its
worker job. Continue keeps the submitted question and later Turns. The
resident verifies the archived messages, settled tool results, and original
paid usage against the source task log before dispatch. An open model round,
missing usage receipt, uncertain effect or invalid checkpoint produces a
terminal refusal before a new model call. Resumed usage includes the
confirmed source usage. This route covers ordinary interrupted generation
without an unfinished prose tail. If its successor also dies, storage retains
the interruption for review. Specialized workflow operations retain their
separate execution boundary.

The same route accepts the advertised `checkpoint_resume` anchor for an
ordinary interrupted Turn with a paid prose draft after a verified completed
tool checkpoint. The authority moves the draft into the Turn's
`rolledBack` history in the transaction that admits the successor. The
checkpoint must cover the retained completed tool receipts. Before making a
model call, the resident verifies the saved draft against the source log,
proves the archived tool boundary, and restores all confirmed source use.
Later Turns and their saved branches stay available. The resumed request
starts from the verified checkpoint messages. The rollback history remains
visible after the successor settles.

With `operation: "answer_guidance"` and `guidanceId`, the Turn Attempt route
answers the currently waiting `ask_human` question in its original Attempt.
The resident matches the authenticated tenant and owner with the exact
conversation, Turn, Attempt and question it registered. An owner-only SQLite
session uses the saved binding for a Coordinator or the server-managed
workspace for an ordinary conversation. Storage checks the
submitted projection revision and commits the answer before the tool wakes.
An identical command replays the durable acceptance. If the resident has
committed and its acknowledgement is lost, the API can also return a replay
receipt on the first HTTP response after verifying the stored command and
answer. A stale revision, a
changed answer or a mismatched question cannot wake the tool. The scoped
form requires a running question.

After a resident restart, an owner may answer an offered first-round
free-text question by omitting `guidanceId` and supplying `humanResponse`.
The retired Attempt must have a scoped checkpoint, exact pending question
and confirmed usage for its only model round. The answer updates that
original tool call and queues the successor in one storage transaction.
For an ordinary owner-only SQLite conversation, that transaction verifies
that the successor retains the source Attempt's managed workspace.
The resident rechecks the evidence before replaying the original call and
owner answer into the model context. It carries the source usage forward
and preserves later Turns. Requests without that recovery evidence conflict.

### 2.16 Content-addressed Paper report start

`POST /api/v4/paper/report/start` accepts either an ingest-minted
`paper_hash` or compatibility `paper_text`. A valid hash is preferred: the
server checks exact-owner live work and canonical cache before reading source;
only a true task miss projects at most 120,000 characters from that owner's
`paper_library` row. Client text remains the fallback when there is no valid
hash or no stored source. The server trusts no hash as authority: runtime,
artifact, and library lookups all retain the authenticated owner predicate.

If a hash has no usable stored source, the route returns HTTP 400 with
`error_code: "paper_source_required"` before creating or aborting any task. A
browser holding parsed text may retry that explicit failure once with at most
120,000 characters. It must not retry a timeout, network failure, 5xx, or stale
generation, because those outcomes are ambiguous and a second request could
duplicate paid work. Force regeneration resolves all fallible source gates
before it aborts the prior task.

### 2.17 Bounded Paper Q&A context

`POST /api/v4/paper/qa/start` accepts a question of at most 8,000 characters
and either an ingest-minted `paper_hash` or compatibility `paper_text` of at
most 1,000,000 characters (HTTP 400 and 413, respectively, on overflow). A
valid hash is preferred: the server resolves source through the authenticated
owner's library and a bounded owner+hash TTL/LRU; a cache hit still performs a
body- and length-free owner-existence validation. The content hash is the
source revision. Hashes are canonical hexadecimal identities or are derived
from offered text; malformed client hashes never become runtime or artifact
keys.

If a hash has no usable stored source, the route returns HTTP 400 with
`error_code: "paper_source_required"` before creating a task. A browser holding
parsed text may retry that explicit failure once with at most 1,000,000
characters. It must not retry timeouts, network failures, 5xx responses, or a
start whose active paper changed. A valid hash-only start does not recover or
serialize browser paper text; a compatibility start adopts the returned
canonical hash for subsequent questions.

Before dispatch, generated-report sections and paper sections compete within
one 60,000-character relevance budget. Unused capacity from a short source is
reassigned to the other source. At most ten validated `user`/`assistant`
history messages survive, each at most 8,000 characters and together at most
24,000; newer messages win and an oversized message preserves both ends.
These bounds apply to every repeated agent/tool round. English tokens and CJK
bigrams drive selection, and executable tests require relevant tail sections
from both source types to survive the projection. Three consecutive rounds
with an identical tool-call fingerprint and no changed world/evidence trip the
shared no-progress breaker before the fourth duplicate execution. The Q&A task
then settles as `error`, never as a partial `done` answer.

Untrusted paper sanitation preserves LF/TAB/CR, removes the declared invisible
carrier set, maps every other current Unicode Cc/Cf code point to a space, and
defangs the same high-signal directive patterns before section selection. Its
complete 232-code-point translation executes in a C-level pass; required-word
gates may skip a directive regex only when they are a semantic superset of that
pattern. Sources containing Python regex's four special Unicode ASCII-case
equivalents (`İ`, `ı`, `ſ`, `K`) always take the full regex path.

Paper agent loops carry no default spend or dispatch envelope. Every stage is
bounded by the shared call+world no-progress breaker, the user's Stop, and the
selected model's context window. Tools are never withdrawn mid-run to force an
ending: a tool-less round invites the model to print a tool call as prose, which
has no structured `tool_calls` and therefore reads as a completed answer.
A caller that still declares a cumulative envelope (a research action freezes
one in its `logical_budget`) is refused with a typed
`PaperAgentBudgetExceeded` before the next paid dispatch, so an over-budget run
fails with an attributable error instead of a degraded artifact. Report meta,
Q&A/Deepen terminal events, Recommend interpretation/terminal events, and
Insight results expose the additive `agentUsageV1` object where applicable.
Its stable v1 fields include `calls`, `agent_dispatches`, token/cache counts,
`agent_token_budget`, `agent_dispatch_budget`, pricing coverage/cost,
`forced_final_reason`, and `budget_ignored`. Zero budgets mean unbounded; the
`forced_final_reason` and `budget_ignored` fields stay empty/false on new runs
and remain in the shape because durable checkpoints and stage snapshots carry
it. Survey/Ideate retain the same fields inside their durable `usage` stage
snapshots.

### 2.18 WorkUnit projection (production tasks)

`DELETE /api/v4/tasks/{task_id}` requires the authenticated owner's admin
scope. It drops a settled row from the resident task registry and returns
`{taskId, status: "deleted"}`. An active task receives a cancellation request
and the route returns `409 task_active`. An attempt still publishing its
terminal state returns `409 task_settling`. Unknown and foreign tasks return
`404`. The durable task result and event replay are retained.

For an owned native conversation Attempt, the default `GET /api/v4/tasks/{id}`
and `view=current` expose the committed partial Turn content while the Attempt
is pending or running. The response reports `readSource: "durable"` and the
same Attempt's retained event window. SQLite and TofuDB both verify the exact
task-to-Attempt identity before returning the current Turn projection. The
default `GET /api/v4/tasks/{id}/events` and `view=current` page through the
same committed event window while the Attempt is pending or running. Use
the response's `next_cursor` to continue reading as new events commit.
`GET /api/v4/tasks/{id}/stream` tails the same task while it runs. Reconnect
with `cursor` set to the next sequence after the last received SSE event ID.
For a completed or interrupted Attempt that still owns its Turn projection,
the task detail and paged events also support `view=durable` after the API
reopens. Its SSE stream replays retained events from the supplied cursor and
closes after the terminal event. A cursor already at the end receives a
terminal summary without an event ID. An owner Stop keeps the task status
`interrupted` and exposes only the partial output committed for that Attempt.
For a native conversation task, `POST /api/v4/tasks/{id}/abort` requests the
same owned durable cancellation as `POST /api/v4/attempts/{id}/abort`. A
repeat after settlement returns the existing cancellation acknowledgement.

Every non-`chat` task served by `GET /api/v4/tasks/{id}` carries an additive
`workUnit` block. The route also serves work units held by the resident
execution process (Chat tools start them there) through the private execution
control and answers 503, not 404, while that owner is unconfirmed;
`POST /api/v4/tasks/{id}/abort` reaches the same owner. The block is the SINGLE
cross-surface lifecycle vocabulary for long-running work (chat tool rounds,
background producers, and the task list all speak it). The block is projected server-side by the pure function
`lib.production.work_unit.project_work_unit`; the client renders it verbatim
and NEVER re-derives lifecycle state from raw `status` / event streams.

Lifecycle enum (closed — a new runtime status MUST extend
`_STATUS_MAP` in the same change; an unmapped status projects to `failed`
because a status outside the contract IS a failure mode, never silently
relabeled):

    queued | running | retrying | done | degraded | failed | aborted

Mapping from the runtime axis (`task.status`): `pending→queued`,
`running→running`, `done→done`, `error→failed`, `aborted→aborted`.
`degraded` is the product-quality axis outranking the delivery axis:
`status='done'` + `artifact_quality.degraded` → `degraded` (status stays
'done' by design — see `_public_task`). `retrying` is derived: a `running`
unit whose active stage sits on attempt ≥ 2.

Detail-view shape (list view `GET /api/v4/tasks` carries the same block
minus `stages`/`stageTotal`/`links`/`artifacts`/`pages`):

```json
{
  "workUnit": {
    "kind": "slides-deck",
    "title": "…",
    "status": "running",
    "failureKind": null,
    "stages": [{"name": "outline", "index": 1,
                "state": "done|active|skipped|failed|pending",
                "attempt": 1, "elapsedS": 4.24, "lastErrors": []}],
    "stageTotal": 9,
    "quality": {"degraded": true, "reason": "…"},
    "failure": {"message": "…", "detail": "…", "hint": "…"},
    "artifacts": [{"label": "pptx", "href": "/api/v4/slides/{id}/file",
                   "bytes": 2450000, "pages": 12}],
    "pages": {"total": 12, "rendered": [1, 2, 3], "rev": {"1": 2, "2": 1},
              "href": "/api/v4/slides/{id}/pages/{n}.png"},
    "pendingGate": {"guidanceId": "hg_{id}_outline", "title": "…",
                    "pages": [{"page": 1, "pageType": "cover",
                               "key_message": "…"}]},
    "links": {"events": "/api/v4/tasks/{id}/events",
              "abort": "/api/v4/tasks/{id}/abort"},
    "convId": "…"
  }
}
```

Rules:

* `stages` is rebuilt from the registered stage grammar (docs/contracts/EVENTS.md §1
  carve-out); only observed stages appear — `stageTotal` lets the client
  render the not-yet-started remainder. A leftover `active` stage settles
  `failed` on a failed unit and `skipped` on any other terminal unit, so a
  terminal card never shows a forever-spinning stage.
* `artifacts` appears only for kinds with a published download path (today:
  `slides-deck` and `motion-video`) and only on `done|degraded`. Video additionally
  requires the capability's published `result.final_path` receipt; successful
  scene-only subjobs do not imply a final film. The projection exposes only the
  owner-checked `/api/v4/motion/videos/{id}/file` URL, never a filesystem path.
  A kind absent from the map
  omits the slot — the server never invents a URL the capability did not
  publish.
* `pages` (optional) is the streaming per-page preview projection for kinds
  with a published page-preview path (today: `slides-deck`). It folds the
  capability's `page_rendered` events into `{total, rendered[], rev, href}`:
  `rendered` is the sorted set of 1-based pages with a finished preview PNG,
  `rev` counts renders per page so the client can cache-bust a QA re-render
  (`?v=<rev>`), and `href` is a URL template with `{n}` substituted
  client-side. A terminal `done|degraded` unit implies the full set (the
  render-stage gate blocks publication over missing previews, and a
  checkpoint-resumed deck emits no events for pages it already had). The
  block is omitted entirely when no page evidence exists.
* `pendingGate` (optional) is the outline/storyboard review of a `slides-deck` /
  `motion-video` job whose requester asked to review its plan (`review_outline` /
  `review_storyboard`; Chat defaults to no review): the capability parks before
  production and the card renders the plan with an answer box.
  It projects only while the unit is live and the gate unanswered
  (`outline_gate` / `storyboard_gate` without its later resolved event). Answers
  post to the SHARED `POST /api/v4/chat/human-response` endpoint
  (`{guidanceId, response}` — the same owner-bound registry as ask_human, reached
  in the resident execution process through the private execution control);
  a recognized approval means "generate as-is" and other feedback feeds ONE
  bounded outline-revision pass. The gate is never a lifecycle — the task
  snapshot stays the terminal truth.
* `failure` mirrors the task's error envelope (message/detail/hint) so the
  card can render the exact user-facing diagnosis.
* Tool rounds that ACCEPTED a background job carry the re-attach handle in
  their result meta as `workUnitRef: {taskId, kind}` (see
  `_PRODUCE_WORK_UNIT_KINDS` in `packages/tofu-tasks/`),
  and their badge speaks the same enum (`queued` fresh, `running` deduped) —
  legacy badges `started`/`joined` are retired.
### Swarm status recovery

`GET /api/v4/swarm/status/<task_id>` and its agents alias are owner-scoped
recovery reads. A resident session's agent rows include `tools`, `toolCalls`,
and `toolCallsOmitted` from the worker's existing tool log: only the newest
30 rows are inspected/copied, details are bounded to 2,000 characters and the
timeline to 32 KiB per agent. Occurrence IDs, running/terminal verdicts and
explicit omission metadata match durable swarm snapshots. This does not
persist another result copy. The background-activity list below intentionally
uses the summary-only status projection, without tool timelines.

The read answers from the process that holds the session: the API's own
memory first, then the resident execution host through the private execution
control (`swarm_status`). Only when no process holds the session does the
durable row answer, so a live run never reads as a non-terminal row's
`active: null, known: false`; that answer remains for a row no process owns
(a restart's pre-rehydrate window, a lost session) and for no record at all.
An unconfirmed execution host is 503, which the panel reconciler retries as a
failed probe, never as an unknown answer.

A probe may name one run: `?run=<swarm_run_id>&agent=<id>&agent=...`
(both routes; `agent` without `run`, a repeated `run` or an empty value is
400). Every status carries the `swarm_run_id` it answers for, and a run-scoped
probe is answered only for that run: the session or row of the conversation's
later wave never stands in for an earlier one. Once no process or session row
holds the run, the named agents are answered from their durable run results
(`source: "run_record"`, `terminated: true`), owner- and conversation-scoped;
an agent without a recorded terminal outcome is omitted, and none at all is
`known: false`. The panel reconciler and the background-agent dock probe this
way, so a launch whose spawning attempt was superseded before its final
snapshot reached the Turn still settles. **Problem:** such launches kept their
unsettled snapshot, the reconciler only ever saw the current session (or,
once reclaimed, nothing), and the dock showed their agents running for hours
(owner report 2026-11-13). **Decision:** reuse the run results
`get_agent_result` already reads, scoped by run and roster. **Alternatives
rejected:** keeping every ended run's session rows (unbounded growth, and the
conversation key still names only one session); settling unknown launches by
age (a guess, and a slow run would read finished).

Both Rust routes read the resident registry through the authenticated control
socket. A scoped live response includes the registered run and its roster.
A conversation Worker or a pending saved spawn assignment alone gives no
live Swarm evidence. With TofuDB or a SQLite sidecar advertising owner-scoped
Swarm dispatch, the Rust resident admits independent local text Swarm members
when the parent's model has an exact zero-price route. SQLite dispatch uses the
ordinary main-lane owner Attempt in the sidecar's default tenant scope.
The accepted session, pending roster and one Worker job per member commit under
the parent Attempt's live claim. Each child uses the shared Session and confirms
its exact Worker lease before its one model call. The child outcome, Worker and
owned `swarm.run_results.v1` archive settle together. The final member's
settlement also terminates the run. A new accepted
launch can replace the exact terminal run after verifying its Worker and
sealing its archive through the existing teardown. Exact `run` and `agent`
queries can still find the earlier result after replacement and restart.
A replacement Worker does not repeat an already-entered model call. Terminal
runs created before this archive write retain their current-session result.
The SQLite mixed-outcome fixture retained 910 bytes of result bodies and 262
bytes of archive keys across two members before database overhead.
A local-text roster can give every dependent the same single prerequisite.
Admission freezes all plans and queues the prerequisite. Its exact terminal
transaction archives the outcome and releases all dependents with a digest of
that archive. Each dependent rechecks the archive and the original caller
before model entry. A confirmed model failure or individual Stop becomes
prerequisite evidence. An unconfirmed outcome, stopped caller, or whole-run
cancellation observed during the prerequisite cancels all dependents before
invocation. An archive or queue conflict rolls back the entire settlement.
Dependencies with multiple prerequisites or multiple levels, paid routes and
child tool timelines remain pending. The SQLite fixtures stored 549 bytes for
one frozen dependent and 1,118 bytes for two, plus a 103-byte prerequisite
digest proof per dependent Worker. The result body stays in the prerequisite
archive.
SQLite status reads authenticate the stored owner before returning either the
session header or its exact page cut. Older run results keep the same
owner, conversation and agent checks.

Swarm mailbox receipt timestamps (`submittedAt`, `inputInjectedAt`,
`inputConfirmedAt`) are Unix epoch **milliseconds**, including numeric-string
representations; lifecycle times such as `created_at` remain seconds.

### Swarm agent stop

`POST /api/v4/swarm/runs/<swarm_id>/agents/<agent_id>/stop` (scope
`agents:swarm`) stops one running agent of the caller's live run and returns
`{stopped: true, swarmId, agentId}`. The Rust resident signals the member's own
cancellation token and its Worker settles `cancelled` through the fenced
terminal write. Siblings continue independently. A Stop accepted when a sibling
has already exposed the member's durable start is carried into the member's
local registration. The background-activity snapshot publishes the exact run
as `swarms[].swarm_id` and the reusable session key as `swarms[].swarm_key`.
The Stop route requires the exact run ID. Another owner's run, a stale run,
and a run outside the caller's tenant return 404 `swarm_agent_not_found`.
A member in the current run without a running invocation returns 409
`swarm_agent_not_running` with its status. The storage-backed HTTP tests in
`packages/tofu-server/tests/support/swarm_dispatch.rs` exercise cancellation
and the sibling's terminal result through SQLite and TofuDB.

### 2.19 Background-activity snapshot

`GET /api/v4/activity/background` answers one chrome question — "is anything
still executing now that the foreground turn has settled?" — for the
authenticated owner. Sub-agent swarms routinely outlive their spawning turn
(results arrive later as auto-dispatched inbox injects) and detached
`run_command background=true` executions retain their originating `conv_id`.
A delegated child's command keeps the conversation it ran in, although its
completion is never published there ([task engine](../modules/task_engine.md#background-command-delivery-owner)).
The snapshot remains owner-scoped; the conversation chip, tooltip and popover
show only entries whose `conv_id` matches the active conversation. Switching
conversations immediately reprojects the cached snapshot and closes the old
popover, without waiting for a poll. No active conversation, missing ownership,
and headless commands produce no conversation-local indicator. The sidebar
projects the same owner snapshot by nonempty `conv_id`, including inactive
conversations and search hits, independently of foreground Turn status. Only
running/retrying or pending agents and running commands keep its badge active;
a retained all-terminal swarm or pending result delivery does not. Successful
snapshots replace this derived index; failed reads preserve its last state.

Swarm sessions and background commands live in the process that runs their
conversation, which in the split deployment is the resident execution host,
not the API process that serves these routes. The snapshot is therefore the
union of the API's own view and the execution host's, read through the private
Rust `background_activity` command control operation
(`contracts/command_control_v1.json`). The API reads its in-process commands
and the resident snapshot, retaining one command per ID. The command handoff
captures the conversation identity from the owned Turn so activity stays
attached after the Turn settles. On Linux, the replacement resident also
shows commands whose durable launch record and live kernel identity match,
with their original conversation, PID and start time. Swarm status, abort and
agent stop reach
the session the same way, the local process first. When the execution host
does not confirm, each of these routes answers 503: an unconfirmed view is
never reported as empty, a live swarm never as unknown, and a control never as
absent. Spec:
the owning crate's test suite (a real second process).

```json
{
  "swarms": [{"swarm_key": "…", "conv_id": "…",
              "running": 1, "pending": 0, "completed": 0, "agent_count": 1,
              "agents": [{"id": "…", "role": "coder", "objective": "…",
                          "status": "running", "round": 3, "error": ""}],
              "created_at": 1757100000.0}],
  "backgroundCommands": [{"command_id": "bg_…", "conv_id": "…", "command": "…",
                          "status": "running", "started_at": 1757100000.0,
                          "elapsed_s": 10, "delivery_status": "not_applicable"}]
}
```

Rules:

* Owner-scoped on both halves; a session or command belonging to another
  user is invisible, never redacted.

* Each swarm also carries its exact `swarm_id` (original run task ID, not the
  reusable `swarm_key`) and the canonical bounded `messageReceipts`,
  `messageReceiptsAvailable`, `messageReceiptsVersions`, and
  `messageParticipants` projection. The communication dock uses this existing
  poll to reconcile push-only receipts; missing history is not an empty mailbox.
  Mailbox read failures preserve the activity row with availability false.
  Receipt reads run outside the session-registry and orchestrator locks.
  This reuses the snapshot owner rather than adding another history poll or
  treating a received push as proof that all earlier messages are present.
* `swarms` lists only LIVE (non-terminated) sessions from the process-local
  registry, keyed by the stable swarm key plus `conv_id` for deep-links —
  deliberately not by task id, since the spawning task has usually settled.
  Per-agent status is sampled outside the session-registry lock so a busy
  session never stalls the reader; a session whose snapshot raises is logged
  and skipped, not failed.
  Counters are derived from that exact per-agent snapshot, never separately
  sampled scheduler pool counters. `running` means admitted execution (including
  in-run provider retries); `pending` means not yet admitted; `completed` counts
  settled agents, not only successful ones. Pending rows include `waitReason`
  (`capacity` or `dependencies`) and unresolved `dependsOn` IDs where applicable.
  Pool submission alone neither starts `startedAt` nor emits a running phase.
  A scheduler retry releases that clock and returns to pending capacity; its
  fresh admission starts a new clock. A failed attempt is not agent settlement.
  Background headers omit zero-count categories; individual rows explain actual
  waits rather than presenting every not-yet-started agent as generically queued.
* `backgroundCommands` lists only `status == "running"` detached commands.
  `command` is the launched text bounded by
  `BackgroundCommandCompletion.command.maxLength` (`conversation_sync_v3.yaml`),
  so an expanded activity row shows the same text as its completion card.

  Absence is not completion. Cards join `results[].backgroundCommandId` to conversation-scoped canonical queue/receipt evidence; optional outcomes follow `conversation_sync_v3.yaml`. Unknown legacy exit status means completed, not success. Activity hints wake one coalesced reader with a trailing refresh, not chat hydration. Queue enqueue alone emits no sync event; delivery commits do.
* Both lists are empty in the steady state. A transient failure must keep the
  last known state on screen (`onError:'null'`), never flap the UI.
### 2.20 Immutable paper builds

Paper-build commands, owner-scoped artifacts, subscriber leases and build-bound
locations follow [the paper-build contract](../PAPER_BUILDS.md).

### 2.21 Published response files

Ordinary attended chat can use `publish_response_file` for a complete UTF-8
`.txt`, `.md` or `.markdown` file in its verified managed workspace. Rust binds
publication to the accepted tenant, owner, conversation and task. It reads a
regular file with one hard link through pinned descriptors, refuses changed files
and symlinks, and returns a receipt containing the frozen filename, MIME, byte
count and SHA-256. Types, receipt fields and bounds are
owned by [`response_file_v1.schema.json`](../../contracts/response_file_v1.schema.json).
Artifact metadata/lifecycle, raw/view/export and downloads recheck the live
conversation owner for every source, including legacy artifacts. Missing, foreign
or deleted conversations are unavailable. Private bytes are never browser-cached.
`GET /api/artifacts/{id}/view` uses the shared Rust artifact document builder
for owned inline Markdown, HTML and SVG. Markdown uses the escaped-source
fallback when no rendered body is available. Default previews are private,
sandboxed HTML with scripts blocked.
The Rust `GET /api/artifacts/{id}/download` handler serves the original bytes of
owned inline Markdown, HTML and SVG under a safe attachment filename with
`nosniff` and `private, no-store`. HTML/SVG downloads use inert text by default.
`interactive=1` selects the original executable media type and carries a warning.
Binary-envelope artifacts have no raw/view/source exposure. The Rust inline
`GET /api/artifacts/{id}/raw` route serves stored Markdown, HTML and SVG as
inert text after checking the current conversation owner.
For an owned PPTX attachment, `GET /api/v4/artifacts/{id}/pages` reads the
slide list and dimensions from its stored presentation XML. The manifest
reports the stored file digest and dimensions in points.
`GET /api/v4/artifacts/{id}/pages/{index}` uses a zero-based index and returns
the selected slide as a PNG data URL with normalized link rectangles. It
imports only the selected slide and renders it in the isolated Chromium
process. The document can use media embedded in the slide; scripts and access
to local files or network resources are blocked. An invalid index or foreign
artifact returns 404. If the slide cannot be rendered, the route returns
`503 preview_render_failed`.
`GET /api/artifacts/{id}/export?format=pdf` checks the same owner and accepts
only PDF. The Rust browser owner renders an A4 PDF with 14 mm margins in a
disposable Chromium print process. JavaScript and resource requests outside the
document are blocked. The attachment uses `private, no-store` and `nosniff`.
If the isolated renderer is unavailable, the route returns `503 pdf_render_failed`.
The Rust rich-action endpoint `GET /api/response-assets/artifacts/{id}` requires
`conversationId` to match the stored origin for an owned artifact. A metadata
request returns `{artifactId}`. Adding `download=1` rechecks the origin and serves
the stored bytes with the attachment policy.
The same download endpoints accept persisted Markdown, plain-text, HTML, SVG and
supported binary response files in the selected owner storage. They verify the
publication's owner, filename, media type, byte count and SHA-256. A published
HTML or SVG file downloads as `text/plain` with a `.txt` suffix by default.
An explicit `interactive=1` download preserves the original type and filename
and includes a warning. Both modes deliver the original bytes as an attachment.
For binary response files,
the Rust handler decodes the Markdown-backed base64 envelope and serves the
original bytes with the recorded media type and a safe attachment filename.
No dependency fetching, directory hosting, storage migration or second lifecycle
is introduced. Preview/code-consent presentation follows [the render contract](../RENDER_CONTRACT.md#native-rich-responses-and-published-assets).

### 2.22 Full-document paper PDF translation

`GET /api/v4/paper/translate/pdf/status` reports whether a translation
transport exists (`{configured, reason}`). `POST
/api/v4/paper/translate/pdf` accepts `{paper_id, paper_hash?, target_language}`
and submits the authenticated owner's stored PDF to
`lib.paper.builds.pdf_translation.translate_pdf`. Success is raw
`application/pdf` (not a JSON envelope) with page/translated/refused/gate
headers; 409 means no transport is configured, 422 means unusable source or a
failed translation-mode gate, and 404 means no owner-scoped stored PDF. The
browser entry never acts on an unconfigured transport. Contract and transport
binding: [PDF translation render](../PDF_TRANSLATION_RENDER.md#http-entry-point),
`packages/tofu-paper/src/build_runner/`.

## 3. Request parsing

* JSON body → `parse_body()` (sync handlers) / `await async_parse_body()`
  (async handlers). Never raw `request.get_json()` — the shim semantics and
  the empty-body→`{}` contract live in one place. Mutations whose empty body
  selects a real default action use `strict=True`: malformed JSON then becomes
  a canonical 400 and unexpected parser failures propagate instead of silently
  executing that default.
* Fields → `require_str` / `optional_int` / `require_list` / … — these raise
  `BadRequest(field=…)`, which `@safe_route` and the global boundary convert
  to a 400 carrying the field name. Hand-rolled `"x is required"` returns are
  a violation. Parse and field validation also stay outside broad operational
  `except Exception` blocks; otherwise the route turns an actionable 400 into
  a redacted 500. The sole registered exception is best-effort locked-out
  telemetry for an already-unauthorized browser poll, whose response must
  remain the authentication boundary's 401 even when its body is malformed.
* Application code that rejects a caller-supplied value (a missing command
  field, an operation the resource's state forbids) raises the same
  `BadRequest` from `lib.error_envelope`. It never relies on a builtin
  `ValueError` reaching a route; a route never answers one with 400.
* Query-string **path** args → `decode_proxy_path_arg('path')` (the VS Code
  proxy double-encodes; this seam undoes it, bounded).
* Query-string **JSON** args → `decode_proxy_json_value(raw)` (same proxy;
  JSON text never begins with `%`, so only a still-encoded value is decoded).

## Native mobile setup and publication

**Problem:** exporting the browser's bearer credential in an install QR leaks
account authority, and a source-version badge does not identify a published APK.
**Decision** — `packages/tofu-front-rs/host/src/routes/mobile.rs` owns
authenticated v4 setup, address validation and client availability on health.

- `/api/v4/mobile/connect` and `/connect/link` encode only a server URL and
  optional name. Saved/QR URLs reject userinfo and recognized credential,
  token, cookie and signed-URL fields, including nested percent encoding. Native
  links open review drafts, never save/login commands. Transient SSO navigation
  has a separate admission boundary and cannot be persisted as a profile.
- `/api/v4/mobile/android` builds its download QR through `/android/link`.
  Explicit `base` must be a credential-free same-host root without query or
  fragment. For an available local APK an admin GET may mint an expiring
  `mobile:apk` credential. Missing or unreadable files and invalid ZIP headers
  return `available: false` without a QR, URL or token. Signature and manifest
  verification remain publication responsibilities.
- Health performs no release lookup. It advertises the local APK page or a
  configured distribution URL. Only the in-tree release output can inherit
  the Gradle version. A custom URL or file needs an explicitly paired version.
  iOS is independent. Invalid URLs and URLs bearing credentials are withheld.
- Release signing rejects the public debug identity. A new private certificate
  requires explicit legacy-device migration. CI verification certifies a local
  APK, not an uploaded asset; publication and downloaded-byte verification are
  separate from source implementation.

**Alternatives rejected:** credential-bearing bootstrap links, floating latest
URLs labelled with source versions, and public-key compatibility over update
integrity. Tests: `test_mobile_connect_security`,
`test_frontend_mobile_connect`, `test_visual_mobile_connect`,
`test_mobile_release_metadata` and the Android signing/validator suites.

## Browser crash capture

`packages/tofu-front-rs/host/src/routes/` declares two authenticated v4 intake routes
for [browser crash capture](../LOGGING.md#browser-crash-capture); the record
kind, bounds and both wire shapes live in
[`client_crash_v1.schema.json`](../../contracts/client_crash_v1.schema.json),
validated by `packages/tofu-server/src/logging.rs`.

- `POST /api/v4/client/crash-report` takes one `clientCrashReport` (JSON) for a
  previous page instance of the calling tab. It answers `{pageInstanceId,
  classification}`; schema violations are 400 with the failing `field`, bodies
  over `maxBodyBytes` are 413.
- `POST /api/v4/client/browser-reports` is the main page's `crash-reporting`
  Reporting API endpoint (`application/reports+json`). Only `type: crash`
  entries whose page URL is this origin (the upload's `Origin`, else the
  request host) are stored; other entries are counted as `ignored` and still
  acknowledged with 200 so the browser does not retry them. A malformed upload
  is 400, an oversized one 413.

Both routes stay behind the default-deny authentication middleware: Chrome
sends a same-origin page's credentials with its reports, so no public path or
open-mode exception exists, and the open-mode cross-site guard still refuses
another site's page. Records carry the authenticated owner; the existing
`GET /api/v4/mobile/client-report` lists owner-stamped records only to that
owner. Tests: the owning crate's test suite.

## 4. Carve-out registry

Some endpoints are **deliberately outside the envelope**. A carve-out is
legal only if it appears here AND in the owning crate's test suite's
`CARVE_OUT_FILES` / bare-payload list with a reason.

| What | Where | Why |
|---|---|---|
| OpenAI compat | `packages/tofu-front-rs/host/src/routes/` | Emulates the OpenAI wire protocol; an `ok` key corrupts protocol fidelity for third-party SDKs |
| Alipay notification | `/api/v4/billing/webhooks/alipay` | Provider acknowledgements are plain `success` (200) / `fail` (400); framework form errors still use problems. |
| Anthropic compat | `packages/tofu-front-rs/host/src/routes/` | Same — Anthropic protocol shape |
| Device bridges | `packages/tofu-front-rs/host/src/routes/`, `packages/tofu-front-rs/host/src/routes/`, `packages/tofu-front-rs/host/src/routes/` | Owner-scoped long-poll protocols parsed by external browser/desktop devices; poll shape is locked outside this repo |
| SSE streams | chat stream, agent-run, translate stream, compat streams | `text/event-stream` framing; use `sse_response()` for the canonical headers, never hand-set them |
| Binary / raw payloads | artifact raw/view/export, paper PDF serving, attachment source, image bytes, podcast audio | `raw_success_response` preserves bytes (including JSON files), Range and leases; v4 failures remain problems |
| Multipart uploads | `/api/v4/media/attachments`, `/api/v4/videos/upload`, `/api/images/upload`, `/api/paper/upload`, `/api/pdf/parse`, … | FormData in, but the *response* still follows the envelope |
| Native list payloads | Canonical handlers return `api_ok({items: …})`; v4 carries that domain object in `data`. Folder, provider, and Orchestration catalogs reject malformed or logical-failure data. Search/queue retain their declared empty fallback; failed translation probes remain null. Those list adapters no longer accept a pre-migration bare-array wire. Domain array return values remain stable for callers. New endpoints MUST declare their item wrapper; externally locked shapes require a §4 carve-out. | The release boundary and owning client jointly enforce admission. Never hide transport/parse failure as authoritative empty durable state. |

Adding a carve-out requires: (1) a row in this table, (2) an entry in the
drift test with the same reason, (3) a commit message explaining why the
envelope is impossible (not merely inconvenient).

The bridge-secret transport namespace is also deliberately unversioned. In addition to `/api/browser/poll`, `/api/browser/download` and `/api/desktop/poll`, it contains the path-parameterized browser file-transfer start/chunk/complete/abort routes under `/api/browser/file-transfers/`. Those four routes use the normal JSON success/error envelope (the chunk request body is raw bytes); control envelopes are capped at 16 KiB and chunks at 256 KiB before parsing/buffering. They stay beside poll because the extension, not a public API consumer, is the only caller. Every non-OPTIONS request still passes the real owner-scoped bridge credential gate. `/api/browser/poll` additionally passes a bounded credential-digest gate before storage authentication and an owner-aware gate afterward. Normal long-polls retain the existing 200 wire; pressure returns 429 with `Retry-After`, oversized poll/result frames return 413, and protocol rejection remains 426 with `Retry-After`. One device retry supersedes its prior waiter without a conflict response, so proxy overlap is invisible to healthy clients. A current extension uses string device/result IDs of at most 128 characters, a capability array no larger than the canonical known-capability set with 64-character string items, and bounded version/profile strings; malformed amplification shapes return 400. It mirrors its protocol in `X-Browser-Protocol-Version` solely to clear an older binary's credential cooldown after an in-place upgrade; the authenticated JSON frame remains authoritative and every admission/authentication check still runs. Completed results replay idempotently after transport failure; a 413 first bisects a multi-result batch and only a still-oversized singleton becomes an explicit command error.

## 5. Enforcement (the ratchets)

| Guard | What it rejects |
|---|---|
| the owning crate's test suite | Any backend `fetch` outside `frontend/src/api/transport.ts` (including variable-URL bypasses) |
| the owning crate's test suite | Any ad-hoc `jsonify(` in `routes/**` outside the carve-out registry; per-file count may only decrease; stale baselines must be tightened in the same commit |
| `packages/tofu-front-rs/host/tests/` (21 batch suites) | Per-batch wire parity (legacy keys byte-identical; additions only +ok/+error/+request_id) + shipped-source tripwires + front/back coordination anchors for every bare-array migration |
| the owning crate's test suite | `@safe_route` rollout state; documents the handlers that must NOT be decorated (side-effecting except blocks) |
| the owning crate's test suite | `BadRequest` → 400 mapping, typed extractors, AST rejection of raw `request.get_json()` calls, and broad-exception misclassification in `routes/**` |
| the owning crate's test suite | Any builtin exception answered with a 4xx in `packages/tofu-front-rs/host/src/routes/`; an untyped command or read failure answered as anything but a logged, redacted 500 |
| the owning crate's test suite | The same rule for Turn owner review, legacy human guidance and conversation search, on both majors: `BadRequest` keeps 400 + message + `field`; a builtin or a storage protocol failure is a logged 500 |
| the owning crate's test suite | The same rule for Research routes and every registered `POST /api/v{1,4}/tasks/start` starter: a builtin fault is a redacted 500, `BadRequest` keeps 400 + `field`, `LifecycleConflict` is 409 and a typed `LifecycleNotFound` (for example a deleted selected Research idea source) is a 404 carrying its message |
| the owning crate's test suite | The same rule for credential reveal, API-key creation, agent run, subscription-adapter accounts, media ingest, billing pages and checkout and database-panel paths: a builtin service fault is a redacted 500, a storage outage keeps the storage taxonomy, typed rejections keep 400 + message (MCP update apply: the owning crate's test suite, typed `MCPServerNotFound` → 404) |

`@safe_route` note: the framework boundary (`tofu-server`) already converts
uncaught exceptions on `/api/*` to the JSON 500 envelope, so `@safe_route` is
NOT required for correctness. Adopt it on handlers that currently hand-roll a
pure `except Exception → api_internal_error(e)` block **only when the block
has no side effects and no distinct `context=` string** (the rollout suite
pins the gate).

## 5.8 Chat task Stop semantics

`POST /api/v4/chat/abort/<task_id>` and the authenticated push
`{action:"abort", channel:"chat", taskId}` command are transport adapters for
one owner-checked task-manager cancellation operation. A successful request
atomically marks the live task aborted, signals its existing abort event,
cancels queued work where possible, invokes every scoped runtime-resource
callback, and immediately republishes the authoritative idle/busy projection.
Duplicate requests are idempotent and must not produce duplicate terminal
cancellation events.

The operation cancels scoped resources only. Existing detached swarm agents and
scheduler jobs retain their current lifecycle. For `run_command`, cancellation
means process-group `SIGTERM`, bounded grace, `SIGKILL` escalation when needed,
and mandatory reap; ordinary foreground execution never returns a long-running
command handle as a side effect of cancellation. Cancellation remains
distinguishable from a handler/transport error, and any retained partial output
is owner-scoped and explicitly incomplete.

The authenticated per-command `POST /api/v4/chat/background-command/<task_id>`
requests **handoff**, not cancellation, of the currently executing
`run_command`/`code_exec` process. Its command-scoped identity must match the
active subprocess, so a delayed request cannot detach a subsequent tool call
on the same task. Only the command owner can acknowledge successful handoff;
the command card and model receive its background handle through the original
tool round. A pending acknowledgement is explicitly `handoff_pending`. No active
or matching subprocess, a terminal task, stdin wait or Stop/interrupt leaves
the original command foreground-owned; the response never invents success.

Managed API and execution processes share these semantics through
[`command_control_v1.json`](../../contracts/command_control_v1.json).
The private loopback endpoint is authenticated and bound to the resident
execution incarnation; it is never exposed in manager status. Requests retain
their explicit owner and exact command identity. Interrupt stamps the current
PID, while background handoff uses the existing command control owner.
Unconfirmed delivery returns 503 and is never replayed automatically. The
existing two-second handoff confirmation budget bounds the entire exchange.
The execution lifespan withdraws admission and joins entered callbacks before
worker cleanup, including when the network observer disconnects or cancels.
The admin `/metrics` exposition uses the same channel's `storage_rpc_metrics`
owner method to export the execution host's storage RPC histogram as
`tofu_execution_storage_rpc_seconds`, with `tofu_execution_metrics_available`
reporting whether that incarnation confirmed the read; error series carry the
classified `code` label (see
[storage operations](../STORAGE_OPERATIONS.md)).

## 6. Adding a new endpoint

**Backend**

1. Define the route registration (method, rule, transport, scopes, owner,
   handler) in the owning module under `packages/tofu-api-contracts/src/route_registry/`. Add the OpenAPI
   operation to `contracts/api_v1_paths/`; add any new schema to
   `packages/tofu-api-contracts/src/openapi_components.rs`. Run `make contracts` to
   render `api_v1.yaml`, the endpoint index and Rust operation types.
2. Register the method in the owning module under
   `packages/tofu-front-rs/host/src/routes/`. Use the shared JSON parsing and
   validation helpers and pass the authenticated owner to the domain port.
3. Use `v4_json_response` and the v4 problem helpers for generic JSON routes.
   Document domain envelopes, binary bodies, and streaming protocols in the
   owning contract.
4. Cover the successful HTTP path and relevant request or authorization
   failure. Use `make contracts-check` to check derived artifacts and the
   front-host Wave 8 audit to check registration.

**Frontend**

1. Add a method on the retained `Api.<domain>` registry in
   `frontend/src/runtime/sections/api.js`, or update the machine-readable
   contract and regenerate its typed client. Never `fetch('/api/…')` outside
   `frontend/src/api/transport.ts`.
2. `onError:'null'` only for genuinely best-effort reads; mutations and
   "user must see the reason" calls must throw `ApiError`.
3. Read typed failures from `err.envelope.kind` (e.g. branch on `409` /
   `overloaded`), not string matching on messages.

## 7. API-domain object contracts

Cross-cutting backend object contracts are defined once, machine-readably, and are
never duplicated here: Project Brain v1 → `contracts/project_brain_v1.schema.json`;
Research snapshot → `contracts/research_record_v1.schema.json`; Research Foundry
program → `contracts/research_program_v1.schema.json`; Coordinator task board
(`GET /api/v4/project/coordination/progress?path=`, scope `conversations`,
read-only) → `progressState` in `contracts/project_coordination_v1.schema.json`;
Coordinator task history (`GET /api/v4/project/coordination/progress/history?path=&group=&q=&cursor=`,
scope `conversations`, read-only, opaque cursor, 400 for an unknown group or a
cursor of another query) → `progressHistoryPage` in the same schema;
lead deliverables (`GET /api/v4/project/coordination/deliverables?conversationId=&path=&cursor=&task=`,
scope `conversations`, read-only, projected from the lead's report Turns and artifact rows, newest
first, opaque cursor (400 when malformed), 403 for a conversation the caller does not own; push hint `{projectKey, kind: "lead_deliverable",
conversationId}` on the `project` channel) → `deliverablePage` in the same schema;
linking a lead's earlier reports to its board tasks (`POST /api/v4/project/coordination/report-links`,
body `{path, conversationId, links: [{turnId, tasks: [title]}]}`, scope `conversations`, idempotent,
403 for a lead the caller does not own; titles resolve leniently and unmatched ones are returned, never
refused) → `{linked, unlinked}`, records `reportLink` in the same schema;
channel accounts, threads and outbox (`/api/v4/channels/*`,
`packages/tofu-front-rs/host/src/routes/`, behavior [CHANNELS.md](../CHANNELS.md)) →
`contracts/channels_v1.schema.json`. See
[research cycle](../RESEARCH_CYCLE.md) for write-failure, snapshot-size, and checkpoint
recovery boundaries.

Global Router ([ROUTER.md](../ROUTER.md)) → `contracts/router_v1.schema.json`
(DTOs generated into `frontend/src/api/router.generated.ts` by
`scripts/`; scope `conversations`, owner from
the authenticated principal). `GET /api/v4/router` reads the binding view plus
`workerModel` and never creates anything; `POST /api/v4/router` (empty body,
`Idempotency-Key` required) ensures the owner's router home and conversation
with a deterministic identity, so retries converge; a home that cannot be
prepared is a 503 whose v4 problem `code` is `router_git_unavailable` or
`router_home_unavailable`; its legacy envelope carries `kind:
storage_unavailable`, `retryable: true` and the same specific `error_code`.
The public problem `detail` gives a safe retry action while process and loader
failures stay in server logs. Clients use the 503 retry class. The browser's existing idempotent
write retries transient 503 responses with one key. `POST /api/v4/router/worker-model`
`{path, workerModel|null}` sets or clears a bound Router's Worker model after
route admission (400 unroutable, 403 unbound); `GET /api/v4/router/worker-model`
`?path=` reads the same view for any Global or Project Router path without
changing it (an unbound path answers `availability: unbound`, `workerModel: ''`).
`GET /api/v4/router/instructions` (`cursor`, `includeCancelled`, or
`instructionId` for one instruction with its applications; active and paused
instructions are listed by default) and `POST
/api/v4/router/instructions/{pause,resume,cancel}` `{instructionId}`
(`Idempotency-Key` required) manage standing instructions: pause and resume are
idempotent, cancellation is final and a cancelled instruction cannot be paused
or resumed (400); unknown query or body fields are 400.
`GET /api/v4/router/projects` (`cursor`: the previous page's `nextCursor`) reads
one page of the owner's bound projects with each lead's passive activity
(`routerProjectsPage`: the `get_router_projects` facts in camelCase, each
optional fact present only when the tool produced it; the router home and the
Watchdog are omitted; unknown or repeated query fields are 400).
`GET /api/v4/router/owner-delegation` reads the owner's delegation to the main
coordinator (`ownerDelegationState`: the grant, whether it covers the current
router, and the retained audit records newest first); `POST` (scope `admin`,
`Idempotency-Key` required) `{granted}` grants only for the owner acting in the
Tofu UI (UI session cookie or loopback open-mode UI plus same-origin browser
evidence; otherwise 403, 401 for a cross-site open-mode write, and 403 while
the router is unbound) and revokes for any authenticated owner request
([ROUTER.md R9](../ROUTER.md#r9-the-owners-delegation-the-global-router-acts-for-the-owner-owner-decision-2026-11-06)).
The same human-UI rule now applies to `POST
/api/v4/update/lifecycle-approvals/{id}/decide`: an API key, script or agent
gets 403 and the request stays pending.

`POST /api/v4/router/questions/confirm-default` (`Idempotency-Key` required,
body `ownerQuestionConfirmRequest` `{coordinatorId, guidanceId}`) settles one
of the owner's open non-blocking owner questions on its stated default and
returns `ownerQuestionConfirmation` `{coordinatorId, guidanceId,
defaultAcceptedAt, defaultAcceptedBy, card}`; a repeat returns the first
confirmation. Nothing is sent to the lead ([ROUTER.md R10, "The owner confirms
a default"](../ROUTER.md#r10-proactive-coordination-owner-request-2026-11-08)).
A blocking, answered, withdrawn or unknown question answers 409
`owner_question_not_confirmable`.

`GET /api/v4/router/office` reads the owner's office facts (`officeFacts`,
[PROJECT_COORDINATION.md "Office team facts"](../PROJECT_COORDINATION.md#office-team-facts-2026-11-13)):
`{contract, streamId, seq, facts, coverage}`, each fact keyed by the real
identifiers it was derived from. The owner comes from the authentication
middleware (401 without a principal); the read never accepts another user's
identity. Apply `office.fact` push frames ([EVENTS.md](EVENTS.md#private-office-facts-frame))
with the same `streamId` and `seq` equal to the last applied plus one; a gap,
another `streamId` (a server restart or a rebuilt baseline) or a reconnected
push socket means read this again. `coverage` names, per source, `complete`,
`newest_page`, `unavailable` (the last read failed; earlier facts stand) or
`unsupported` (this build does not derive it, so keep that source's own read).
503 `office_facts_stopping` answers while the server shuts down.

The bootstrap `contracts/api_v4.yaml` carries the API-major negotiation
operations and the native project-dispatch DAG operations. The front host
serializes that contract for the raw v4 OpenAPI endpoint.
`contracts/api_v1.yaml` describes the full HTTP surface.
Restart approval GET includes diagnostic `preparation` per [`restart_preparation_v1.json`](../../contracts/restart_preparation_v1.json): actual phase, elapsed seconds, optional remaining budget and update time; only the executable restart POST grants acceptance.

Native non-streaming Chat completion responses expose `provider_id` from the
server-owned final dispatch metadata, or an empty string when unavailable.
This is the final attempt's provider, not a claim that all retry/fallback
attempts used it; request receipts remain the full attempt evidence. The
request's preferred provider never fills unknown actual identity.

### Video upload source admission

The default video upload accepts complete source bytes without a private file
size quota. Request overflow uses the shared owned temporary-file buffer and
Multipart parsing consumes transport chunks. Format validation, authenticated
owner scope, actual I/O errors and processing publication failures keep their
existing envelopes. Explicit application/route overrides remain effective;
other source-decoder policies are separate from this transport boundary.

## Owned response resource projections

`GET /api/response-surfaces/providers` and `/resources` authenticate through
the shared front door. Both accept `conversationId` and `turnId`, then resolve
the exact current Attempt and live conversation in the selected owner storage.
Owner, path and duplicate query parameters are rejected. Resources also
require `provider` and accept `connection` and `queue`. A queue requires a
connection. Responses are private, no-store raw JSON.

The Rust front host returns `{providers:[]}` when the owner has no enabled MCP
connections or recorded live bridge activity. Configured connections need a
live resource-catalog binding before the host can confirm their capabilities.
Discovery without that binding and resource reads return
`503 resource_unavailable`. Malformed input returns 400 and missing or foreign
context returns 404. Live resource snapshots use the rich-response schema and
require another ownership check after the provider read. These routes are
read-only. Existing Turn commands own form submission.

### Execution dependency and boot availability

The native `/api/health` `codeFingerprint` uses the SHA-256 of the running
executable and is cached for the process lifetime. On Linux it hashes the
running inode, including after a deployment replaces the executable path.

`GET /api/v4/boot` and `/api/health`'s `boot` projection share the
application's boot verdict, including the verified resident execution dependency.
While a verified live executor is still starting, the snapshot reports
`status=running`, `currentPhase.key=execution_service`, and no error or failed
phase; mutating requests receive `503 server_booting` until it becomes ready.
When the API boot is ready but its executor is unavailable, the existing boot
snapshot reports `status=failed` with `failedPhase.key=execution_service`.
Mutating API requests receive the existing `503 server_boot_failed` envelope
before handler admission; read-only APIs, probes and lifecycle recovery remain
available. The message directs the operator to `serverctl status`; boot retry
does not authorize a lifecycle restart. A recovered execution incarnation
automatically restores readiness. Existing accepted Turns retain their durable
identity and are not replayed by this availability gate.
