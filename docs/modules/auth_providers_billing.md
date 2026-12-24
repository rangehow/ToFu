# Authentication, providers, and billing

> **Cutover note (2026-12-07):** Python-era paths in this map are historical.
> Current owners are the crates in [`../PACKAGE_MAP.md`](../PACKAGE_MAP.md); verify
> a path with `git ls-files` before following it.

## Tofu-DB wallet and ledger authority

The seven wallet/ledger operations compile through Tofu-DB Transaction IR. Native continuation settles only fresh apiRounds.taskId credits while inherited quotes still cover cumulative tokens; verify native cost/settlement and v4 billed resume tests, with authority/evidence in [DEVELOPER_RUNTIME.md](../DEVELOPER_RUNTIME.md). Billing subjects remain explicit opaque IDs inside a narrowly enumerated tenant-global scope. Every applied amount atomically publishes the immutable ledger entry, exact global ID and nonempty reference claims, wallet balance, constant-time user sum/count, descending list index, active-reserve projection, receipt, and encrypted outbox record. Checked signed arithmetic rejects overflow, insufficient debit writes nothing, and filtered lists fail closed after 10,000 candidates or 8 MiB. Additional billing operations follow the admitted storage operation catalog. Payment record/find/list/settle run on this authority as well as the SQL Sidecar; the application parity tests below exercise both native transports.

This security/money boundary owns principals, credentials, OAuth, owner-scoped
ProviderAccess resources, safe egress, charging, and rate limits. Identity lives in
[`../IDENTITY.md`](../IDENTITY.md); HTTP rules in [`../API_CONTRACT.md`](../contracts/API_CONTRACT.md).

SQLite advertises owner-scoped account reads for the billing ledger and
administrator wallet lookup. The front door grants administrator access only
for an authenticated admin selecting an account. Ordinary ledger reads carry
the authenticated owner and resolve wallet ownership inside the Sidecar's
read transaction. Personal wallet reads continue through the existing exact
owner check. These queries use the existing wallet and ledger authorities.

The SQLite administrator directory uses the existing tenant-user reader through
a dedicated read capability. It accepts the same status, limit, and offset as
TofuDB and carries the authenticated requester's owner scope to the Sidecar.
The public route projects profile fields and omits credential material.

Administrator-issued SQLite user keys carry an authenticated actor and the
target account into a signed Sidecar command. The credential transaction
rechecks the active administrator and target account before storing the hash.
The HTTP response returns the plaintext token once. A SQLite server accepts
the key when it is configured for the target owner. Generic owner-scoped key
creation on the Sidecar uses the existing bridge token contract.

The Rust machine-vault listing reads redacted entries from the encrypted
vault. Legacy .secrets files stay in place and leave that listing readable.
Explicit vault writes populate the encrypted store.

The personal administrator's Antigravity status route opens a temporary
session through the Rust ACP adapter. A verified session supplies the model
catalog to the response and refreshes the owner-scoped runtime cache.

CatPaw Settings reads the saved connection and model count from the signed
owner and tenant’s model-routing document. The read does not inspect installed
bundles or start a provider. Local import and interactive login still lack a
native owner, so the status reports local import and CLI onboarding as
unavailable.

The access-matrix status read identifies an interrupted saved probe when the
legacy provider identity and credential roster match current owner-scoped
model routing. It returns no partial verdicts for that run and leaves the
saved snapshot intact. The read does not start or rerun a probe.

## Ownership

| Concern | Owner |
|---|---|
| Request authentication boundary | `packages/tofu-front-rs/host/src/routes/`, packages/tofu-front-rs/host/src/auth_mode.rs |
| Principal and ownership types | `packages/tofu-front-rs/host/` |
| API credential verification/CRUD | `packages/tofu-front-rs/host/` |
| HTTP/WebSocket credential selection | `packages/tofu-front-rs/host/` |
| Model/provider authority | `packages/tofu-model-routing/`, `domain` |
| Request route resolution/lifecycle | `packages/tofu-model-routing/`, `dispatch_adapter` |
| Storage-free run authority for child invocations | `packages/tofu-model-routing/` |
| Caller-controlled egress policy | packages/tofu-core-utils/src |
| Subscription OAuth | `packages/tofu-oauth/` |
| Unified subscription identity, companion API credits, and channel tiers | [Routing rules](../../packages/tofu-model-routing/src/subscriptions.rs) and [OAuth projection](../../packages/tofu-oauth/src/subscriptions.rs) |
| Kimi Code plan-key connection and retained OAuth status | `frontend/src/features/settings/oauth-accounts.ts`, `packages/tofu-core-rs/src/engine/oauth.rs` |
| Codex device login | `packages/tofu-front-rs/host/src/routes/oauth_device.rs` |
| OAuth PKCE browser flow, loopback relay, and local Codex shared login | `packages/tofu-front-rs/host/src/routes/oauth_flow.rs`, `packages/tofu-front-rs/host/src/routes/non_v4.rs`, `packages/tofu-core-rs/src/engine/oauth.rs` |
| Coding-plan key templates (`subscription` category) | `lib/model_info/data/*.json`, packages/tofu-model-routing/src |
| Codex account usage / earned resets | `packages/tofu-oauth/` |
| Provider-specific outbound identity | `packages/tofu-oauth/` |
| Pricing and cost math | packages/tofu-core-utils/src/pricing/, packages/tofu-core-utils/src/cost_engine.rs |
| Dynamic charge conversion / shared charge result | `packages/tofu-business-domains/`, `cost_types` |
| Frozen native invoice and child fee witnesses | `packages/tofu-business-domains/` |
| Wallet and ledger | `packages/tofu-business-domains/`, `ledger` |
| Reserve/settle choreography | `packages/tofu-business-domains/` |
| Task-backed HTTP billing preparation | `packages/tofu-front-rs/host/src/routes/` |
| Rate limiting | packages/tofu-core-utils/src, `rate_limit_store` |
| HTTP adapters | `packages/tofu-front-rs/host/src/routes/`, `keys`, `providers`, `oauth`, `billing` |

## Unified subscription & companion API credit ("API 增金") authority

Problem: Subscriptions that grant companion/bonus API credits (e.g. OpenAI API credits beside ChatGPT Codex, Anthropic API credits beside Claude Pro/Max, Gemini API credits beside Antigravity, Moonshot API credits beside Kimi, DashScope/Volcengine API credits beside Coding Plans) had no unified slot. Primary subscription endpoints use OAuth cloaking, local CLI bindings, or coding-plan-only URLs that reject standard API keys; Kimi appeared as two separate entries (`kimi` and `kimi_code`); and routing treated manually added API keys as ordinary paid BYO providers rather than overflow capacity tied to the subscription.

Routing owns the subscription rules. OAuth projects the same typed presets
to JSON and translates validation errors into its own error envelope.
Both callers validate the selected URL directly. Keeping two preset tables
would let their defaults diverge. The existing 2048 limit counts Unicode
characters in OAuth forms and encoded bytes in routing.

- **Canonical subscription identity & alias folding**: maps `oauth_<id>`, `sub_credit_<id>`, and `kimi_code` onto their canonical subscription ID (`kimi_code` folds into `kimi` as a single subscription supporting OAuth + plan-key + companion API credit).
- **Companion API credit presets**: every built-in subscription declares its official companion API endpoint, discovery protocol, template key, console link, and optional custom `base_url` override (with custom-endpoint fallback for any future/custom subscription).
- **Linked `sub_credit_<canonical>` provider lifecycle**: `method: "api_credit"` accounts on `/api/v4/oauth/accounts/commands` verify keys via `discover_models` after `validate_egress_url`, store secrets in the owner-scoped encrypted credential vault (`tofu.credential-secret/v1`), normalize companion offerings to default `priority = 100`, keep independent `api_credit` default-account selection from `primary` accounts (`account_default_scope`), preserve primary seat counts in `subscription_pricing`, and remove `sub_credit_<canonical>` cleanly when the last credit key is removed.
- **Deterministic channel-tier routing**: candidate scoring places `subscription_primary` (tier 0) → `subscription_api_credit` (tier 1) → `standalone` BYO (tier 2) at equal owner priority, and when pinned to a subscription provider overflows to its linked `sub_credit_<canonical>` (`preferred_provider_rank = 1`, reason `subscription_credit_overflow`) before standalone providers. Explicit owner priority overrides (`priority < 100`) still win.
- **Unified Settings UI**: Models, Providers, and Subscription Login share the theme-aware warm-paper design tokens across Tofu/Light/Dark themes with minimal explanatory prose; every subscription detail mounts the Companion API Credit panel (`frontend/src/features/settings/subscription-api-credit.ts`) sharing the single inventory read; Providers replaces `window.prompt` with a native dialog (`provider-custom-dialog.ts`) and adds source filters/badges (`provider-source.ts`) with one-click navigation to Subscription Login.

Alternatives rejected:
- Injecting companion API keys directly into primary `oauth_*` or coding-plan providers (fails upstream because OAuth-cloaked and coding-plan endpoints reject standard pay-as-you-go API keys, and breaks Antigravity which has no primary routing provider).
- Authoring a new Python backend registry or parallel subscription-credit endpoint (violates the Rust-first backend decision and fragments revision CAS / account inventory semantics).
- Requiring users to manually create standalone BYO providers and hand-tune numeric priorities (loses subscription linkage, fails automatic primary-to-credit overflow, and adds configuration friction).

Specifications: `packages/tofu-model-routing` unit tests (`cargo test`), the owning crate's test suite, `frontend/src/features/settings/subscription-api-credit.test.ts`, and `frontend/src/features/settings/provider-source.test.ts`.

## Unified OAuth & Codex Execution Chassis

**Problem:** OAuth/subscription model traffic (Codex, Claude, Gemini, Antigravity, Kimi, OpenCode) had six structural gaps: (1) production routed HTTPS calls bypassed the HTTP/2 ALPN pool (`open_stream_with_route_service` used HTTP/1.1 only) and OAuth token refreshes bypassed the shared `subscription`-scoped network route service (breaking SOCKS5/failover/telemetry); (2) Codex Responses requests omitted lossless cross-round `reasoning.encrypted_content` replay, stable per-lineage session headers (`session-id`, `session_id`, `thread-id`), distinct per-request `x-client-request-id`, `x-codex-turn-state` echo, and `reasoning.summary = "auto"`, degrading multi-turn KV/Prompt Cache reuse; (3) Claude OAuth requests skipped cloaking (`apply_claude_cloak`, `?beta=true`, tool-name round-trip restoration) on the native Rust path; (4) HTTP 401 responses failed immediately instead of singleflight-refreshing and retrying once, while borrowed `local_codex` credentials (`~/.codex/auth.json`) were treated as expired 300 seconds early inside the proactive refresh window; (5) multi-account OAuth pools failed to expand `subscription_accounts[]` cleanly (and `oauth_flow.rs` generated invalid `oauth_account_*` secret references failing `^oauth_[0-9a-f]{32}$`), collided in circuit-breaker keys across sibling accounts, and lacked exact upstream reset-time cooldowns; and (6) turn footer, conversation dock, resources hub, and office payroll either mixed subscription equivalent value with API cash spend or dropped per-account attribution/live quota telemetry.

**Decision:** Consolidate all OAuth/subscription channels onto one execution chassis without adding tuning hyperparameters (Principles 4 and 5):
- **Transport & Protocol (`packages/tofu-core-rs/src/engine/provider_wire.rs`, `packages/tofu-core-rs/src/wire.rs`, `packages/tofu-core-rs/src/stream/responses.rs`, `packages/tofu-oauth/src/cloaking.rs`)**: `open_stream_with_route_service` negotiates HTTP/2 ALPN over direct and proxy tunnels via `h2_pool` (with `SO_KEEPALIVE`, RFC 9113 30s/20s `PING`/`PONG` keepalive, and per-`conn_id` `midstream` failure deduplication on post-upload drops so long-thinking pauses neither drop silently nor trip global `AllUnhealthy` route backoff) with automatic HTTP/1.1 keep-alive fallback; `FailoverProviderPort` (`packages/tofu-core-rs/src/engine/supply_broker.rs`) enforces the same `delivery_unknown` and partial-output/tool-delta no-replay invariant as main Turns, and failed parent Attempts immediately cancel spawned Swarm sub-agents via `SwarmAttemptCleanupGuard`; `RoutedOAuthRefreshTransport` reuses `HttpStreamingTransport::with_route_service_scope(..., "subscription")`. Codex Responses wire payloads preserve `store = false`, `stream = true`, `parallel_tool_calls = true`, fixed minimal non-empty `instructions` (`"You are a helpful coding assistant."`) while placing system/developer prompts into `input` as leading `role: "developer"` messages (because `chatgpt.com/backend-api/codex/responses` excludes top-level `instructions` from KV prefix caching while caching `tools + input`), `include = ["reasoning.encrypted_content"]`, `reasoning.summary = "auto"`, deterministic `prompt_cache_key`, stable lineage UUIDs on `session-id`/`session_id`/`thread-id`, fresh UUIDv4 `x-client-request-id`, and `x-codex-turn-state` echo; encrypted reasoning items round-trip across turns and checkpoint recovery with per-account isolation and 1x self-heal on HTTP 400 `invalid_encrypted_content`; OpenAI Chat/Responses routes inject `prompt_cache_key` by default only when the parsed `base_url` host matches an official OpenAI/Codex host suffix (`api.openai.com`, `chatgpt.com`, or their subdomains; scheme and proxy/direct routing are not inspected) or with explicit route-profile `features.prompt_cache_key: "supported"`, with a single HTTP 400 self-heal (unmetered OpenAI/Responses route, before any streamed output) omitting the rejected field only when the request may carry it and the detail contains `prompt_cache_key` plus an unsupported/unrecognized/invalid marker (unrelated 400s are not retried); an explicit `features.prompt_cache_key` of `"unsupported"` or `"unknown"` still opts out on an official-host endpoint. Claude OAuth routes apply `apply_claude_cloak` in a single serialization pass, append `?beta=true`, and restore original tool names on both live `StreamItem::ToolCall` deltas and final tool lists.
- **401 Singleflight Refresh, `local_codex` Consistency & Multi-Account Quota Pool (`packages/tofu-core-rs/src/engine/oauth.rs`, `packages/tofu-core-rs/src/engine/provider_routing.rs`, `packages/tofu-core-rs/src/engine/provider_wire.rs`, `packages/tofu-oauth/src/token_store.rs`, `packages/tofu-front-rs/host/src/routes/oauth_flow.rs`)**: `OAuthTokenManager::force_refresh_access_token` serializes concurrent refreshes per `(owner_user_id, secret_ref)` via `RefreshGate`, coordinates cross-process refreshes on personal host files via `{provider}.json.refresh.lock` before `{provider}.json.lock`, reloads `~/.codex/auth.json` read-only for `local_codex` (which stays valid while `!is_expired(now)`), and CAS-invalidates dead `refresh_token` entries on terminal revocation (`401`/`403`/`invalid_grant`/`refresh_token_reused`) via `tofu_oauth::providers::invalidate_refresh_token_record` (re-reading storage and the host file first so a losing refresh race returns a concurrently rotated token instead of wiping it). Storage writes use collision-free idempotency keys (`oauth-refresh:{secret_reference}:{phase}:{sha256_prefix}:{nanos}:{seq}`), and service-owned host-file syncs (`config/oauth/{provider}.json`) hold an advisory `flock` lock and write via unique 0600 temp paths (`json.tmp.{pid}.{nanos}.{seq}`) + atomic rename with a same-subject guard. On the front host, `oauth_live_quota.rs` refreshes expired or expiring service-owned Codex/Claude bearers through `oauth_flow::refresh_service_oauth_token` (reusing `TaskExecutionPort::oauth_token_exchange`, `tofu_oauth` refresh/CAS helpers, and the same lock ordering) while keeping `local_codex` strictly read-only. `oauth_flow.rs` also inspects both `config/oauth/codex_models_cache.json` (`remote_cache`) and host `$CODEX_HOME/models_cache.json` / `~/.codex/models_cache.json` (`local_cli_cache`, when host files are allowed, newest first) to provision Codex models and populate `catalog_model_count`, `catalog_visible_model_count`, `catalog_source`, `catalog_updated_at`, and `catalog_etag` in `GET /api/v4/oauth/status` (without shadowing stored `oauth_token:codex` rows when no verified host file exists). `ResilientStreamingProvider` handles HTTP 401 before any streamed delta with 1x forced refresh + retry, failing over to healthy sibling accounts on terminal revocation. `StorageProviderResolver::resolve_all` expands linked `subscription_accounts[]` (default first, skipping individually broken siblings) with per-`(credential_id, account_id)` endpoint keys; `oauth_flow.rs` allocates valid `oauth_<32hex>` secret references. Both HTTP/1.1 and HTTP/2 paths parse real upstream quota and reset metadata (`x-codex-*`, `anthropic-ratelimit-*`, `x-ratelimit-*`, `Retry-After`, and 429 JSON `resets_at`/`resets_in_seconds`/`retryDelay`), cooling down only the affected account until its exact protocol reset timestamp with zero magic cooldown constants, immediately failing over to healthy siblings, and preserving sticky per-lineage account affinity for peer subscription accounts to maximize Prompt Cache reuse.
- **Admin-Scoped Configuration & Host Mutations (`packages/tofu-api-contracts/src/route_registry/{pages_and_auth,tasks_and_ops,devices_and_mcp}.rs`, `packages/tofu-front-rs/host/src/routes/{server_config,site_packs,browser,dispatcher}.rs`)**: `POST /api/v4/server-config`, `POST /api/v4/network/proxy-test`, `POST /api/v4/site-packs`, `DELETE /api/v4/site-packs/{pack_id}`, and `POST /api/v4/browser/open-extensions` declare `required_scopes: Some(&["admin"])` in the single-authority route registry and enforce `ctx.has_scope("admin")` defensively in their handlers (`AuthMode::Open` loopback requests continue receiving `local_admin_context()`). `GET /api/v4/site-packs` remains readable to authenticated users; `GET /api/v4/server-config` remains readable to authenticated bootstrap/chat callers but redacts admin-only fields (`server_info["Config Path"]`, `feishu`, `network`, `mt_provider`, `search`, `cost_experiment`, and host `runtime` readiness) when the principal lacks `admin`. `POST /api/v4/browser/open-extensions` also rejects requests carrying forwarded or tunnel proxy headers (`Forwarded`, `X-Forwarded-*`, `X-Real-IP`, `CF-Connecting-IP`, `CF-Ray`, `True-Client-IP`, `Fly-Client-IP`, `X-Vercel-Forwarded-For`) or arriving for a protected/`.trycloudflare.com` tunnel host.
- **Default-Deny Authorization Boundary & Cache Headers (`packages/tofu-front-rs/host/src/{auth,authz,storage_auth,lib}.rs`, `packages/tofu-front-rs/host/src/routes/{mobile,credentials,auth_sources,envelopes}.rs`, `packages/tofu-api-contracts/src/route_registry.rs`)**: `authz::decide_for_operation` fails closed on every non-public operation whose `required_scopes` is `None` or empty by requiring `admin` (`AuthDecision::Forbidden { missing_scope: "admin" }`). `Access::Authenticated` is retired from the route registry; every non-public operation in `OPERATIONS` declares non-empty `required_scopes` (enforced both by compile-time `concat_domain_routes` assertion and `api_contract::every_non_public_operation_declares_non_empty_required_scopes`). `MOBILE_APK_SCOPE` (`"mobile:apk"`) is in `ALL_SCOPES` so temporary APK download QR tokens minted by `GET /api/v4/mobile/android/link` (which requires `admin` in both the registry and `mint_apk_download_token`) retain `"mobile:apk"` and admit only `GET /api/v4/mobile/android/apk` — never other private routes, `GET /` (preventing `tofu_session` cookie issuance), or `/api/push`. `AuthGate::authorize_push` evaluates `GET /api/push` (`Transport::Websocket`, `Require(&["conversations"])`) through the single operation/scope gate, and `FrontHost::handle_push` maps `GateDecision::Forbidden` to HTTP 403 and attaches the `abort_task` callback only when the principal holds `chat` or `tasks` (satisfied by `admin` and `AuthMode::Open` local admin). `GET /api/v4/auth-sources` enforces `require_owner_id`, `v4_json_response` defaults to `Cache-Control: no-store` (leaving `v4_conditional_read_response` as `private, no-cache` and `v4_json_response_with_headers` caller-controlled), and `handle_reveal_vault_credential` emits `no-store` with a `TODO(enterprise)` marker on the host-wide `routes.config_dir()` vault read.
- **Observability & Billing Attribution (`packages/tofu-core-rs/src/engine/cost.rs`, `packages/tofu-core-utils/src/turn_projection.rs`, `packages/tofu-front-rs/host/src/routes/oauth_live_quota.rs`, `packages/tofu-front-rs/host/src/routes/oauth_accounts/quota.rs`, `packages/tofu-front-rs/host/src/routes/router/office_payroll.rs`, `frontend/src/runtime/sections/ui/finish_info.js`, `frontend/src/surfaces/conversation-dock/`)**: Every dispatched round stamps `subscriptionProvider`, `accountId`, and `account_label` (allowlisted in `BROWSER_API_ROUND_DISPATCH_FIELDS`) plus live `_subscription_quota` (`used_percent`, `remaining_percent`, `observed_delta_percent`, `reset_at`) onto usage; live quota cache keys include `(owner, provider, account_key)` and multi-account status fetches each account independently in parallel; Resources Hub reads `provider` before `provider_id` and enriches supply rows with cached live quota; Office Payroll (schema v2) and Conversation Dock split subscription equivalent value (`subscriptionCost*`, `subscriptionRounds`) from API cash spend (`apiCashCost*`, `apiCashRounds`) with finite-number guards.

**Alternatives rejected:**
- Hardcoding fixed cooldown durations (e.g. 60s/5m) on HTTP 429 or proactive quota thresholds (violates Principle 5; protocol headers/bodies already carry exact reset timestamps).
- Enabling sticky lineage affinity for non-OAuth primary/fallback BYO endpoints (breaks priority-order failover and half-open primary recovery semantics).
- Mutating or copying `~/.codex/auth.json` on service refresh (violates borrowed-credential ownership and races the external Codex CLI).
- Implementing separate refresh/quota/failover loops per vendor (Codex vs Claude vs Gemini) instead of one shared provider wire + OAuth chassis (violates Principle 4).

**Specifications:** `packages/tofu-core-rs/tests/oauth_codex_excellence.rs`, `packages/tofu-oauth` unit tests, `packages/tofu-core-rs` (`engine_phase4_full_runtime`, `engine_provider_wire`, `engine_streaming_and_tools`), `packages/tofu-front-rs/host` (`oauth_flow`, `oauth_live_quota`, `oauth_accounts`, `office_payroll`, `resources_hub`), and `frontend/src/surfaces/conversation-dock/surface.test.ts`.

## Personal Antigravity subscription login

**Settings → Subscription Login → Antigravity** is a first-class subscription account, represented by the `local_cli` method in `packages/tofu-oauth/`. It is not a model-provider route. Google's [official FAQ](https://antigravity.google/docs/faq#why-cant-i-use-third-party-software-such-as-claude-code-openclaw-or-opencode-with-my-antigravity-login) states that third-party software using an Antigravity login violates its Terms of Service, that no third-party OAuth configuration exists, and that `cloudcode-pa.googleapis.com` rejects external clients. The only supported credential path is therefore the [official Antigravity CLI](https://antigravity.google/docs/ide/extensions/acp): the Google OAuth session and keyring remain with `agy`, and Tofu never copies a token.

**Account model.** A verification opens one authenticated ACP `session/new` through `agy acp --sandbox`; success is possession proof of the CLI's Google credential and returns that account's `models.availableModels` catalog. The owner-only `POST /api/v4/oauth/antigravity/verify` records one `local_cli` row (provider, opaque account id, last-verified time) in the revisioned routing aggregate. The row has no `secret_reference` and no `credential_id`; `packages/tofu-model-routing/` rejects either on a `local_cli` row. Directory connectivity and readiness come from that row. Sign-out calls the ACP `logout` capability the CLI advertises, then removes the row; a CLI that does not advertise it reports unavailable and keeps the row. The browser-facing ACP login/verify operations are same-origin owner actions, and the card never accepts a login code or token.

**What does not fit.** Antigravity exposes one host profile per OS user, so this subscription has no multi-account rotation, no verified email or plan-tier claim, and no machine-readable quota. The official product exposes quota only in the interactive [`agy /usage` panel](https://antigravity.google/docs/cli/commands/usage), and its FAQ prohibits third-party quota access. The verify response therefore carries `quota.status = unavailable` with `reason = cli_usage_only`, and the card states that Tofu neither reads nor estimates a number. Do not add a quota scraper, a zero/estimate, or a second credential store.

**Interactive chat selection.** The Rust configuration response projects the verified account and its owner-scoped ACP model cache under `external_runtimes`. An admitted Antigravity selection carries `externalRuntime: {runtime: "acp", subscription: "antigravity"}` as defined by `contracts/conversation_settings_v1.json`. The execution identity contract defines the attempt-bound `external_runtime.local_cli.antigravity` grant for a personal admin request, bound to the exact `(conversationId, turnId, attemptId)`. The native Turn submission routes an eligible interactive text selection through the ACP worker and rejects requests outside that scope.

The Rust server configuration read projects the saved personal CLI binding. A bound account with an empty cache exposes the refreshing state so the browser can call the ACP status endpoint. The configuration read uses the selected model-routing authority and the owner cache directly.

The native verification route uses the shared same-origin human UI check before opening the ACP session. A successful handshake commits the host profile through the existing owner-scoped model-routing revision transaction. Subsequent verifications refresh the same account ID, and a definite missing CLI or login requirement clears the binding.

The catalog marks verified models `available` when the current resident supports interactive Antigravity Turns. It projects `no_route` when the resident is absent or incompatible, and the picker disables those rows. A successful CLI probe refreshes the catalog without overriding the resident gate.

The native sign-out route uses the same browser authority and account transaction as verification. A CLI that advertises ACP logout receives that request in a sandboxed process. The server clears the owner binding and cache after the CLI confirms sign-out or reports that authentication is required.

The native `POST /api/v4/oauth/antigravity/login` uses the same-origin personal administrator session. A read-only status probe reports browser login availability when ACP requires authentication and advertises its personal agent method. An explicit login can pass the local desktop display settings to the sandboxed CLI. It requests that method once and then opens a new session to confirm sign-in. Settings bounds the handshake to 30 seconds and the complete login to five minutes. A client disconnect cancels the in-flight RPC and reaps the CLI. The browser then calls verification to bind the account and publish its model catalog.

**Prompt capability.** Settings → MCP → Antigravity sends one text prompt through native `POST /api/v4/oauth/antigravity`. The same-origin personal administrator supplies only the text. The ACP adapter opens a fresh scratch session in `--sandbox` with the CLI's current model and denies permission requests. It accumulates text from that session and returns a reply only when ACP reports `end_turn` with text. The account binding stays with verification. The handshake has a 30-second limit. The five-minute deadline includes streaming and applies behind buffering proxies. An observed disconnect cancels the request and reaps the CLI. The CLI owns upstream spend, credentials, and its conversation history. Host isolation and the local Antigravity policy still apply.

The prompt deadline and disconnect handling also cover a full CLI stdin pipe.
The owned runtime retires its child process before joining the blocked writer.

**Decision.** Direct OAuth using the CLI's embedded client id (as [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI/blob/main/internal/auth/antigravity/auth.go) does) was rejected: the official FAQ treats third-party Antigravity login as a Terms violation and reports external clients receiving `403 SERVICE_DISABLED`/`PERMISSION_DENIED`. Copying the CLI keyring was rejected as an undocumented secret duplication with no supported refresh or revocation. The chosen local-CLI binding keeps the credential with its owner, makes possession proof observable through an authenticated session, and uses the protocol's own logout. Verify with the owning crate's test suite, and the Antigravity browser journeys.

**Automatic CLI preparation.** Opening the directory only reads status. Entering Antigravity detail with a missing CLI starts one same-origin personal administrator install (`POST /api/v4/oauth/antigravity/install`), displays progress, then reports the version and path and rechecks readiness. A failed attempt offers explicit retry. The Rust server uses the [Google installer manifest and SHA-512 scheme](https://antigravity.google/cli/install.sh) on Linux and macOS amd64/arm64, including Linux musl. It downloads through the owner-bound subscription network policy with redirects disabled. It checks the release URL, verifies the full payload digest, copies only the regular `antigravity` archive member, and publishes `~/.local/bin/agy` atomically. A destination lock serializes installers across processes and an existing executable returns `already`. Accepted installs settle if Settings closes. Downloads have a 900-second deadline, a bounded manifest body, and temporary payload cleanup.

## Identity boundary

Authentication produces immutable `AuthContext`; repositories use explicit
`owner_user_id`, never a bearer-key credential as owner. Handlers default deny
through `require_scope`, and storage services receive the authenticated owner.

API credentials have no requests-per-minute quota. New credentials default `rate_limit_rpm` to zero; the field remains accepted as deprecated metadata, and historical nonzero values do not constrain throughput. No request-rate headers or RPM backend mutations are emitted. Explicit `rate_limit_tpd` spending policy still governs model-token expenditure and its outage policy. Personal spending observations refill before their admission decision. Personal spending state retains one observation per configured credential for the process lifetime. Unrelated credentials never evict unspent allowance or negative token debt. Distributed spending authority and outage policy retain their existing lifecycle. Capacity/eviction gauges no longer imply a quota. Endpoint/IP frequency decorators and the `TOFU_RATE_LIMIT` switch are removed.

Open-mode grants have no per-peer request quota. `TOFU_OPEN_MODE_RPM` and
`TOFU_OPEN_MODE_EXEMPT_PATHS` are retired and ignored. The authentication
boundary still decides whether a remote peer can receive a synthetic grant;
private-mode credentials, scopes, revocation, and owner checks still apply.

Problem: every page the local user visits can reach a loopback server, so the
synthetic grant let any website write as the owner (CSRF) and read the push
stream or call control RPCs over `/api/push` (browsers apply no CORS to
sockets). Decision: a browser request that Fetch Metadata marks as not
`same-origin`/`none` (or, without Fetch Metadata, whose `Origin` differs from
`Host`) receives no synthetic grant for unsafe HTTP methods or the push socket;
it must present a credential like private mode. Safe cross-site reads, whose
responses CORS already withholds, and headless clients are unchanged.
Alternatives rejected: a `Host` allowlist (would also stop DNS rebinding, but
breaks forwarded-port and proxy hosts without new operator configuration) and
blocking every cross-site request (breaks links and navigations into the UI). Tests: the owning crate's test suite.

Problem: behind a path-prefixed IDE gateway (`https://<id>-vscode-….mlp.internal.example.com/proxy/15000`)
the gateway rewrites `Host` (code-server there needs `--trusted-origins` for the
same reason) and Chrome sends no Fetch Metadata on WebSocket handshakes, so the
`Origin`≠`Host` fallback refused every push socket of the owner's own page
(411 `[Push] WS rejected (reason=cross_site)` and zero connects on 2026-11-15)
while same-origin HTTP, which carries `Sec-Fetch-Site`, kept working.
Decision: the page shell mints a per-browser nonce cookie
(`tofu_push_session`, HttpOnly, SameSite=Strict) and publishes
`pushOriginProof` = HMAC(application secret, purpose label, digest of the
`tofu_session` credential, nonce) in its boot config
(`routes.api_v1.auth.push_origin_proof`). The push socket offers it as the
WebSocket subprotocol `tofu.origin-proof.<hex>` beside `tofu.push.v1`; the
server verifies it against the cookies of the same handshake and echoes only
`tofu.push.v1`. A valid proof replaces only the `Origin`/`Host` comparison: an
explicit Fetch Metadata verdict stays authoritative, and the proof never
substitutes for the loopback or credential checks. Like a CSRF token it is
per session: a proof is useless without its own browser's cookies, another
browser session's proof fails, and login/logout changes it. Another site can
neither read the shell (no CORS) nor send the Strict cookie. It never appears
in a URL, so access, gateway and devtools URL logs do not record it; the
earlier secret-only proof in an `originProof` query value is retired and
refused.
Alternatives rejected: trusting `X-Forwarded-Host` (the gateway does not
forward the public host, and the header is caller-supplied); a proof derived
from the application secret alone (the same value for every session forever,
so one leak would disable this protection until the secret rotates); a query
value (recorded by access, gateway and history logs); a per-socket ticket
endpoint (a new request and store for the same guarantee); and the nonce
cookie alone (same-site pages on other ports send it, which the `Origin`
check refuses today). Tests: the owning crate's test suite (session
binding, real Hypercorn handshake and access log),
the owning crate's test suite.

No current-user global enters domain/repository code. Tests, desktop bridges,
and headless adapters cross the production auth or capability boundary.

## Secret storage

Problem: Settings, OAuth and local endpoint removal can drift when each owns a
Provider dependency cascade. Decision: `packages/tofu-model-routing/`
owns the shared candidate transformation. It removes the Provider, accesses,
connections, credentials, offerings and referencing deployments; independent
Creator/Model catalog entries remain. Callers retain their owner boundary,
registration admission, revision CAS, retries and post-commit secret cleanup.
The in-place entry point avoids another full copy of an already detached
candidate; the copying entry point retains its detached result and sorted unique
cleanup references. Alternatives rejected: duplicated cascade implementations
or one generic transaction wrapper that changes HTTP conflicts and OAuth retries.

`ModelRoutingRepository.mutate` commits only when the mutation changed the
aggregate: a candidate equal to the stored document returns the current
revision without a `model_routing.commit`. The revision is the change stamp
that every concurrent writer CASes against and that settings/dispatch read as
"model routing changed", so a write carrying no content makes other owners
lose their CAS (and rebuild live slots) for nothing. Mutations may edit the
working document in place and return `None`; equality decides. Periodicity
never justifies a commit — a catalog or health pass that finds nothing new
writes nothing. A CAS conflict is the aggregate's normal concurrent-change
signal: the repository translates the storage verdict into
`ModelRoutingError(kind=model_routing_revision_conflict)`, and `mutate`
re-reads the winner's document and replays the same pure mutation until it
commits. There is no retry allowance to exhaust; a conflict-aware sweep
(`template_supply`, `provider_catalog_sync`) keeps that same contract.

The same domain owner selects unreferenced secret cleanup candidates from the
committed aggregate. Provider deletion, bundle replacement and credential rotation
retain any reference still used by another credential. HTTP cleanup must explicitly
receive the committed document; only rollback of newly created, uncommitted secrets
uses no document. This prevents one provider mutation from invalidating another
provider's shared credential while preserving last-reference reclamation.

Problem: a later aggregate commit can reference a cleanup candidate after the
application selects it, and a secret refresh can race an expiry scan. Decision:
the storage transaction rechecks current owner/tenant credential references,
including disabled credentials, before deletion. Caller prune references add
retention pins; they cannot remove the current aggregate's protection. SQL
cleanup takes the existing aggregate fence before reading references, then the
candidate's secret fence and rechecks its timestamp in the conditional deletion.
Secret puts retain their independent per-key fence. Native cleanup uses its
existing authority transaction; the in-memory repository uses its existing lock.
Malformed reference metadata refuses cleanup with an integrity error. Removing
the last reference still permits reclamation. Delete receipt replay preserves its
original result; prune remains a repeatable scan without receipts. Alternatives
rejected: snapshot-only filtering leaves the race;
locking every secret put on the aggregate would serialize independent writes;
a separate reference index adds a second consistency obligation. This guard
does not change aggregate admission or authorize future references to missing
secrets. Verification: the owning crate's test suite and
the owning crate's test suite.

Credential and OAuth secrets use owner-scoped Sidecar operations. Model-routing secrets are authenticated ciphertext via packages/tofu-front-rs/host/src/routes/fernet.rs; only request route materialization decrypts them, and HTTP projections expose hints. Importing provider metadata or the secret-envelope contract does not initialize Fernet or touch the personal key file. Cryptography and the deployment key load only at an explicit seal/open/bound-payload operation; binding validation and failure behavior remain identical there. The personal key file is read once per file identity (device, inode, size, mtime, ctime) and reused while one stat still reports that identity, so a route group decrypting several credentials pays one stat each instead of a directory check, an exclusive-create attempt, a read and a permission stat on the data volume; replacing, rewriting, re-permissioning or deleting the file reads or creates it again (the owning crate's test suite).

ProviderAccess aggregates and credential references are owner/tenant keyed;
Provider IDs are locators, not authorization. Aggregate mutations use revision
CAS and secret writes use a separate encrypted operation, never plaintext JSON.

`sanitise_extra_headers` rejects injected authorization, cookies, host/proxy
selection, and framing headers.

Credential secrets are sealed as a `tofu.credential-secret/v1` envelope (`api_key`/`oauth` plus encrypted `extra_headers`); dispatch decodes it at route materialization and presentation surfaces must never render the raw envelope as the key. `key_hint` derives from the usable key via `credential_secret_display_hint` (`headers` marks header-only credentials). `split_header_secrecy` decides where each provider header lives: credential-named or transport-reserved names stay inside the encrypted envelope, and plain routing headers are inspectable Connection `extra_headers`. Bootstrap's `_repair_credential_secrets` converges early-v2 documents to that split idempotently — conflicted headers stay encrypted so the envelope-over-connection dispatch precedence is preserved.

## Egress boundary

Every outbound use of a caller-controlled `base_url` passes
`validate_egress_url` at use time. Registration-time validation improves UX but
cannot replace the use-time check because DNS may change.

The guard resolves every address and always denies metadata/link-local, multicast, reserved, and unspecified destinations, including the metadata endpoints outside link-local space (Alibaba Cloud `100.100.100.200`, AWS IPv6 `fd00:ec2::254`). Private and loopback model servers are supported for self-hosted installs; multi-user deployments should enable `TOFU_BYO_BLOCK_PRIVATE` (every non-global address, including RFC 6598 shared space) and `TOFU_BYO_BLOCK_LOOPBACK`. The public-only packages/tofu-core-utils/src/network_auth policy accepts only globally routable addresses. An allow-list is an explicit operator decision, not an automatic fallback. Exact HTTPS origins in `lib.proxy.SUBSCRIPTION_HOSTS` (port 443, no URL userinfo) may defer failed local DNS to the existing subscription proxy/owner desktop egress boundary. Resolved dangerous addresses still fail; arbitrary BYO hosts require local validation. Local DNS failure alone must not remove a subscription model.

Provider discovery, balance probes, ephemeral dispatch slots, and custom-tool
webhooks must reuse this policy. Adding a new network path without the guard is
a security defect.

## Provider dispatch flow

1. The route resolves the authenticated owner/tenant boundary.
2. `lib.model_routing` parses a structured ModelRef or explicit Provider+Offering
   pending identity (`model@provider` rejected); the candidate compiler
   hard-filters authorization, capability, context, health, and price budget
   before ranking ProviderAccess routes. Explicit priority 0 is the highest rank, not a missing-value default.
3. `dispatch_adapter` decrypts only selected Credential references, validates
   egress once per distinct Connection base URL, retains every eligible ranked candidate
   ([MODEL_REGISTRATION.md](../MODEL_REGISTRATION.md)) and publishes the group's request-scoped
   slots in one dispatcher-lock critical section ([llm_io.md](llm_io.md), "Route group publication"); the shared LLM
   transport records factual health against Deployment/Connection/Credential. Ranking scans eligible candidates lazily with stable top-K selection; a full primary prefix skips unused model-fallback scans, and fallback excludes the resolved primary identity.
4. The route group is disposed at terminal settlement and a redacted bounded
   RouteSnapshot is persisted with the turn.

Candidate initialization skips only typed missing/invalid credential secrets and invalid endpoints, retaining later candidates already admitted by the same routing policy. It does not expand provider pins or authorization. Storage failures and owner-boundary errors abort initialization and dispose any handles already minted. If no candidate survives, the first typed credential failure remains distinguishable from an invalid endpoint.

The native direct-stream relay follows the same steps without persisting a Turn: its server-minted request record owns billing idempotency while the shared `ExecutionSession` owns route disposal and the admission lease. Provider binding uses an execution `ContextVar`, so concurrent asyncio Tasks on one event-loop thread cannot see one another's request-scoped route group.

Problem: a subscription login could provision an old authored roster and wait
for a later worker sweep; only Codex had an owner-initiated `/models` refresh,
while Claude, Kimi and plan-key subscriptions kept stale first-run templates.
Decision: packages/tofu-model-routing/src is the common owner. Every
successful OAuth login settles that provider's authenticated catalog before its
readiness response; the one explicit owner-initiated status read from opening
Settings settles every connected OAuth subscription. Coding-plan Connect probes
the plan endpoint with its key, then persists the secret-free listing as a
same-key user-tier template drop-in. The staged provider keeps the template key
identity: the card's connected projection and disconnect are keyed by that
template, so importing the probe's discovered `byo-…` identity would project a
committed login as signed out and block reconnect on the existing endpoint
(alternative rejected: matching the card by connection URL instead, which
leaves disconnect and the provider identity split across two keys). Last-good snapshots are keyed by explicit
owner/tenant and replace authored static cold-start rosters; newer successful
listings replace them atomically, while failure keeps the last good one. Fresh
Codex account evidence still uses scoped grants; other OAuth providers receive
ordinary new-model grants through the same registration CAS. Antigravity's ACP
card owns no model-routing supply, so it has no roster to refresh. Ordinary
status repolls and all-provider status reads remain read-only, and the existing
Codex refresher owns later supply changes; no polling interval, tuning knob or
new setting is added.

The personal Settings browser can start Codex device authorization through
`POST /api/v4/oauth/device-login`. The server uses the fixed OpenAI device and
token endpoints through the shared subscription egress authority. The device ID,
exchange code and credentials stay on the server. The same-origin status poll
shows only the verification URL, user code and current outcome. Replacement,
expiry and sign-out retire the old attempt. A successful exchange replaces the
private Codex record only if the previously observed credential still matches,
under the same locks as refresh. GET requests are read-only. Native Kimi device
authorization remains unavailable. The resident resolves OAuth secrets from the
owner's model-routing aggregate. Kimi device login needs a protected enrollment
that binds the stored grant to the official Kimi Code endpoint and the current
credential generation. Refresh needs the original device identity, the fixed
first-party token endpoint and a generation-checked update on both authorities.
The SQLite transport currently exposes no scoped OAuth secret refresh write.
Alternatives rejected: shortening the background poll, refreshing on every
status repoll, adding a browser-owned discovery timer, writing tracked source
templates at runtime, widening unscoped Codex grants, and treating a cached
listing as registration or consent evidence.
Specifications: the owning crate's test suite.

Subscription OAuth follows a separate token lifecycle but converges on the same LLM transport. `provider_ready` requires an eligible OAuth route from the owner-scoped candidate compiler; catalog counts, token validity and live health remain separate facts. `packages/tofu-oauth/` is the sole owner of upstream identity headers; control-plane and request routes must not copy those rules. Codex refresh tokens rejected with a terminal OAuth code are cleared atomically and not retried; the access token is kept only until its recorded expiry, and later requests require a fresh project sign-in. The browser accepts a relayed `oauth_callback` only from the loopback relay origin of a pending flow echoing its state nonce; `exchange_code` requires an exact state match, the manual-paste path (`manual: true`, implied by `callback_url`) being the sole state-fallback exception.
Native execution serializes automatic OAuth refreshes within each process by
owner, tenant and secret reference. A request that waited reads the sealed token
again before sending a refresh exchange. Successful rotation is therefore
visible to concurrent requests even when they started with the same expired
snapshot. Cross-process refresh and credential replacement still require a
storage-authority fence.

Problem: the two OAuth status cards separately read, normalize and index the
same owner routing aggregate. Decision: `managed_oauth_provider_statuses` shares
one request-owned document and compiler per provider group, for both status
responses and reconciliation readback. Each new call still reads current owner
authority, and each token status retains its live credential checks. Alternatives
rejected: a global or TTL readiness cache can hide revocation; skipping route compilation would turn
catalog presence into authorization. The 216-model isolated ABBA medians were
23.8/23.5 ms before and 11.7/12.1 ms after, with repository reads and compilers
both reduced from two to one per status response. These exclude storage/network
I/O. `test_oauth_status_snapshot` verifies parity, fresh revocation, owner
isolation and recovery after a failed snapshot.

Problem: one status response resolved the borrowed Codex login four times
(catalog account fingerprint, card, two reset-offer reads) and ten times when the
throttled reconciliation ran, and that pass read the routing authority once per
provider step plus its readback before the route read it again. Each resolution
revalidates native launcher metadata and reads the credential files with about
60 GIL-releasing filesystem calls, so on a busy server a status read cost
seconds (live SLOW log: up to 19.9 s). Decision: `token_store.token_snapshot()`
scopes one response, and each reconciliation pass, to one resolution per
provider; `save_token`, `delete_token` and a refreshing shared read drop that
provider, and nothing outlives the block. Reconciliation reads one authority
revision for all provider steps, re-reads only after its own commit (the CAS
still rejects a moved aggregate) and returns its readback, which the route
reuses. Read-path permission hardening stats instead of re-chmodding an
already private store, a verified Codex home is resolved once per read, and a
non-symlink launcher stamp reuses its lstat. Alternatives rejected: a
cross-request or TTL credential cache would hide logout, renewal and account
switches; dropping reconciliation from the status read would lose shared-login
discovery, expired-login renewal and desktop snapshot refresh, which no other
owner performs for this surface. In-process A/B with the live 606-model
aggregate and a borrowed local login on the FUSE mount (8 requests per leg):
steady responses fell from 341 to 62 filesystem calls and 4 to 1 resolutions,
160 to 138 ms idle and 5.4 to 1.5 s with three CPU-bound threads; reconciling
responses fell from 942 to 209 calls, 10 to 2 resolutions and 4 to 1 authority
reads, 653 to 336 ms idle and 15.8 to 6.0 s under contention, with identical
bodies. The remaining reconciling cost is dominated by the hot provider-template
reload in `_upsert_oauth_provider` while the Codex catalog lists models the
directory lacks; it has no exact cheaper witness yet.
`test_oauth_status_credential_reads` counts resolutions and authority reads
and proves a snapshot never outlives its response.

Optional Deployment probes start tasks and requested cells on demand. The fixed `TOOL_MAX_PARALLEL_WORKERS` hint governs idle reuse, with no active call or matrix-size quota. Idle workers retire; unsaved terminal outcomes remain available as secret-free fallbacks. Results update a Deployment through its owner CAS aggregate, preserving authorization and enabled state.

Daily key health: HTTP 402 stops the provider account key; an ambiguous `insufficient_quota` 429 stops only the observing key/model pair so one vendor behind an aggregate gateway cannot poison siblings. Settings manual ON wins for attended dispatch over per-model stops and success-rate disables, but a KEY-WIDE 402 stop recorded after that manual ON wins under both admission policies. Re-enabling a key clears that day's stops, so a stop still recorded under an override is necessarily the provider's NEWER statement that this key cannot pay — the newest explicit statement wins, not the older one (2026-11-09: a persistent manual ON on one gateway credential made the durable stop inert and six waiting tasks re-charged a live 402 at the same second). The override row is preserved; explicit re-enable or the recovery rules below can restore capacity, and the Settings key card renders the paused key with the stop reason and its `exhausted_at` time instead of a healthy manual-ON badge. `sticky_cooldown_remaining_s` never treats a billing-stopped key as a warm hold. A recorded key/model billing stop is never last-resort promoted, under either admission policy; credential-health (success-rate) disables keep that promotion. Optional background work may enter request-local strict admission where recorded key/model billing stops beat a stale manual ON; a wholly rejected pool raises `DispatchNoAdmissibleSlot` (projected retryable `no_slot`/503). A planner choosing credentials for such work reads the same refusal before minting a slot through `is_key_refused_for_optional_work` (owner-wide auxiliary summaries: `docs/CONTEXT_BUDGET_POLICY.md`, recorded billing stops); ordinary dispatch reads it with `honor_override=True`, so a manual ON restores capacity exactly as `is_key_enabled` does for per-model stops and success-rate disables — but never for a key-wide 402 stop. `LLMDispatcher.has_capable_slots` treats a recorded billing stop as durable disqualifying evidence under ordinary admission too, never as healable cooldown, so the no-slot branch cannot poll a pool only an owner or a provider reset can unblock. Every dispatcher picker reads that one key admission (`_KeyAdmission`): the conversation picker and request-scoped route groups (fallback rounds included), racing (`pick_top_n`), model discovery (`pick_best_slots`) and key rotation (`pick_key_for_model`); specs the owning crate's test suite. Legacy per-model stops are day-scoped. A legacy key-wide 402 stop crosses the day boundary as `probe_due` (`_state._carried_billing_stops`): the gateway's credit (`您的Credit已耗尽`) refills daily at an instant its responses do not state, so every request stays refused except one real request at a time, which only a reserving dispatcher pick sends (`LLMDispatcher` billing probes, `billing_stop_probe_due`). Served ends the stop durably (`record_outcome`); a 402 records it again for the rest of the day; any other outcome leaves it due for the next real request, so there is no probe loop and no timer. Explicit re-enable clears the stop.

Problem (2026-11-12 10:24–15:18): after a key-wide 402 stop on …5409, ten more live 402s on the same key, from task rounds, request-scoped route groups of Opus content-filter fallback rounds and Fetch:Extract. All of them read the one key admission; the deployed `_raw_enabled_unlocked` returned the persistent manual ON before the stop (6d028dc5d8 reverted by cc34c56eb9; re-landed by 214650e681, live from the 15:53 restart). On 11-13 the 06:17:42 stop held on every path. Racing, model discovery and key rotation still skipped key admission entirely. The day boundary then re-admitted every request at once; on 11-12 and 11-13 the credit was available by the first requests after midnight, but the retained logs do not establish the refill instant.

An already admitted owner invocation has a narrower recovery exception than
ordinary selection: the [quota gate](llm_io.md#waitable-quota-in-an-admitted-python-invocation)
may make one request with its exact previously refused credential/account when
due. Other pickers still refuse the stopped scope. Key-wide and per-model
billing stops have distinct receipts; only verified success can clear the
same receipts. Managed per-model reset evidence survives a daily telemetry
rollover, so crossing midnight cannot short-circuit a provider's deadline.
A manual OFF or a newer managed refusal is authoritative; explicit re-enable
still clears the recorded stops. Legacy callers retain the legacy day-boundary
402 probe. Never infer a wallet recharge or a billable amount from the wake.

Billing-stop attribution: the dispatcher's failure policy stamps the refused route on the quota error (`DispatchFailurePolicy._billing_stop_evidence`), which becomes the typed `billingStop` error-envelope field (public Provider/Credential/Deployment ids, the wire model, the already-public key TAIL, the HTTP status, `scope` = `key` for a 402 or `model` for an ambiguous quota 429, and the observation time). The Watchdog's `turn` fault signal then names the key tail and wire model in its subject and the stop's status/deployment/time in its detail. This is the only reliable identity of the exhausted key: a Turn's `routeSnapshot` and `lastRoundUsage` describe the last SUCCESSFUL round, so after a failover they name a different credential. It changes no retry, routing or 429 quota-watch behavior.

Problem (2026-11-06 edit benchmark): most DeepSeek-V4-Pro credentials answered HTTP 402 "Credit exhausted" and the rest were rate-limited, yet every later request spent one more live 402 on an already-stopped credential. Two mechanisms compounded. The provider last-resort guard promoted one billing-stopped key back to enabled whenever every sibling in the owner + Provider namespace was raw-disabled, and each request mints a fresh request-scoped route group, so the slot-local one-hour quota cooldown died with the request while the durable stop was the only surviving evidence. Separately, `has_capable_slots` consulted key health only inside strict optional-work admission, so once the picker refused every stopped slot the no-slot branch still saw healable capacity and polled it indefinitely without sending a request.

Decision: a billing stop is the provider's own statement that this credential cannot pay for another request, so it is durable disqualifying evidence for selection AND for capacity, not a transient condition a retry or a last-resort reprieve can cure. It clears on the appropriate provider evidence (the subscription reset, a verified response to its authorized probe), legacy expiry, or an owner re-enable. No cooldown constant, retry cap or other knob was added.

Alternatives rejected: a longer slot-local quota cooldown (does not survive the next request's fresh route group, and is a tuning knob); keeping last-resort promotion for a sole billing-dead key (reproduces the measured one-402-per-request burn); enabling strict billing-stop admission for all attended dispatch (would also drop the retained credential-health last-resort reprieve and let a stale manual ON outrank a fresh stop); leaving capacity key-health-blind outside strict admission (the indefinite poll).

Verification: the owning crate's test suite (failing first on the previous lib: re-pick of a stopped credential, healable capacity, endless no-slot polling, one more provider call), `test_key_stats_model_exhaustion` (promotion expectations rewritten with the incident, manual-ON and strict-admission precedence), `test_key_stats_no_429_auto_disable`, `test_credential_health_attribution`, the owning crate's test suite and `test_gateway_errors_accounting`.


Daily credential attribution: `PermissionError_.is_credential_error` identifies 401 rejection (excluding missing-credential delivery errors) and explicit invalid/revoked/expired credentials in a 403. A model/region/policy 403, harness failure, unknown exception, network outage, 5xx or ordinary 429 cannot disable a key. `credential_failures` alone joins successes in the existing minimum attempt / health-rate gate; `failure` remains request telemetry. Historical failures without that evidence stay informational. Picker and Settings share one predicate; the displayed disable reason retains the credential rejection even after unrelated failures. Billing stops, day rollover, manual overrides and the last-resort guard retain their existing scopes.

Problem: aggregate request failure rate attributed harness/transport faults to credentials. Decision: require typed, positive credential evidence and persist its own counter/reason. Alternatives: adding exception-string exclusions still misclassifies future harness failures; treating every 403 as key-wide poisons models the credential can access. Verification: the owning crate's test suite and key-stats suites.

### Key-health persistence

#### HTTP owner boundary

Problem: the key-health store and the dispatcher slot pool are process-wide.
`POST /api/v1/dispatch/key-override` trusted a caller-supplied `provider_id`,
so any authenticated principal could toggle another owner's credential;
`GET .../key-stats` labelled every process-wide row with the personal owner's
namespace; and the quota, endpoint-metrics and model-health routes aggregated
every owner's slots, exposing their models, base URLs and last-error
diagnostics. Decision: all four routes derive the owner from
`request_user_id()` at the HTTP boundary. The key-health read filters its
snapshot to that owner's `owner:<owner>:` namespace before grouping; an
override must name a provider inside it and is otherwise refused with 403.
Slot telemetry filters `get_slots_info()` rows by their explicit
`owner_user_id` before aggregation. The stores keep their process-wide shape
and full provider id; a direct in-process caller must pass the slot's
`key_stats_provider_id()` (`packages/tofu-model-routing/`).
Alternatives rejected: adding an owner parameter to the JSON store (a second
authority beside the already owner-prefixed pair key), and accepting a bare
provider id by prefixing the caller's owner (it would keep an ambiguous write
path alive after the frontend already sends the full namespace).
Specs: the owning crate's test suite.

`data/config/key_stats.json` holds two classes of data. Health telemetry (success, failure and credential-failure counts, 429 and gateway counts, the 429 streak and the last errors) is reconstructible: the next requests re-observe it. Manual overrides and billing stops are admission decisions: an override is durable user state, and a lost stop costs a live 402 per model to rediscover.

Problem: every successful dispatch called `Slot.record_success` → `record_outcome`, which re-read, rewrote and fsynced the store and re-read the server config for the namespace fold, all while holding the process-wide key-stats `_lock` and the store's sidecar flock. The picker calls `is_key_enabled` under the dispatcher lock, so one success's disk transaction serialized every concurrent pick and success in the process, and another Tofu process holding the flock stalled them too. The dispatch-pick investigation measured about 40–50 ms per success on the deployment FUSE volume and up to about 0.5 s on the first dispatch.

Decision: recording applies telemetry to the in-memory snapshot at once and coalesces it per pair key and day; the request thread holds `_lock` only for that update and never touches disk. A demand-driven `tofu-key-stats-flush` worker, which retires when idle, merges it into the latest document once per `KEY_STATS_FLUSH_INTERVAL_SECONDS` (2 s, resource class `fixed`: a hardware-independent bound on how long telemetry stays unwritten, never sizing or delaying work). `shutdown_key_stats` waits out the worker's commit and flushes the rest after production shutdown stops dispatch producers, and again at interpreter exit for other processes ("Key-health exit flush" below). `set_key_override`, `clear_key_override` and `mark_key_exhausted` still commit before returning, after earlier telemetry in the same transaction, so a re-enable resets the 429 streak at its own position. Each write remains one transaction against the latest document under the sidecar flock, so processes sharing the config directory merge rather than overwrite; the flock covers only that read-modify-write, and the namespace-fold map is resolved before it. No disk I/O happens under `_lock`. Reads load the opened inode without the writer lock, using `fstat` for its exact fingerprint, and never write. A rollover or namespace fold is persisted by the next flush. A past day's unwritten telemetry is dropped at rollover, as if it had been flushed before midnight. A failed commit keeps its mutations applied in memory and pending and leaves the file untouched. Retries coalesce, so a long outage keeps the queue bounded by keys and decisions. A forked child never replays its parent's queue.

Consequences: a crash (SIGKILL/OOM) loses at most one interval of telemetry, never a committed decision. Other processes see counters up to one interval late, so their credential auto-disable can lag by that much. When processes interleave 429s and successes on one key, the cross-process 429 streak is ordered per batch. A billing stop still costs its caller one commit, without holding `_lock`; on an async dispatch loop that commit runs on the loop thread, as every outcome did before.

#### Telemetry is published without a durability barrier

Problem: every telemetry flush still rewrote the whole store with an fsync.
On STORAGE-PRESSURE-COMPARE-1's fixed task that was 4 fsyncs per Turn, one per
model round (`.eval-runs/write-amp-20261113/results/ATTRIBUTION.md`).
Telemetry needs no barrier: its contract is already a crash-loss window. But
the barrier cannot simply be dropped from the one shared file, because a power
loss during an unsynchronized rewrite could lose the decisions inside it.

Decision: the two durability classes live in two documents of one store.
- `key_stats.json` keeps the overrides and billing stops, plus a `generation`.
  A decision commit rewrites it with an fsync and bumps the generation. That
  rewrite also carries all telemetry so far, so the generation retires the
  telemetry document it absorbed.
- A telemetry-only commit, decided under the store flock by comparing
  decisions before and after the batch, publishes `key_stats.telemetry.json`
  instead: one atomic replace without fsync, naming the generation and day it
  extends. It never rewrites the decision document.
- Readers merge a telemetry document only when it names the current
  generation and day. It then is the complete telemetry, folds included, and
  the decision document contributes decisions only.
- A torn, stale or foreign telemetry document is ignored and republished by
  the next telemetry commit. A power loss therefore loses at most the
  telemetry since the last decision commit, never a decision.
- The store fingerprint covers both documents, so freshness checks stay one
  observation (`_store_fingerprint`).

Alternatives rejected:
- Dropping the fsync of the single shared document would expose decisions to
  power loss.
- A per-process telemetry file needs a reader-side merge across processes and
  per-process retirement.
- An append-only telemetry journal adds a format and a compaction owner for
  reconstructible data.

Spec: the owning crate's test suite.

Alternatives rejected:
- Per-success writes without fsync still rewrite the store and take the flock on the request path, serialized under `_lock`.
- A background thread per write creates unbounded threads and reorders writes.
- An append-only event journal adds a file format and a compaction/recovery owner for reconstructible data.
- Deferring overrides and stops too would let a crash or a second process lose or miss decisions.
- A launch knob for the interval: it is a fixed bound, not tuning.
- Deriving the interval from hardware is forbidden (`docs/RESOURCE_CONTROL.md`).

Measurement: a synthetic microbenchmark on local xfs on the shared host, with interleaved before/after runs with and without 40 ms of emulated fsync latency, 200 sequential successes, 8 threads × 25 success+pick, and a 174,769-byte synthetic server config. Per-success latency fell from a 72.8–108 ms mean to 5.4–9.3 µs, and `_lock` hold per success from 72.8–108 ms to 2.0–3.6 µs. A pick right after a success fell from 2.0–2.2 ms to 6.4–11.5 µs, because our own commit no longer forces a reload. The concurrent mean fell from 470–1,212 ms to 0.25–0.31 ms, and wall time for 200 calls from 12.1–30.6 s to 7–9 ms. The first dispatch of a cold process fell from 31–115 ms to 6.4–9.1 ms. One background commit took 13–208 ms, dominated by fsync while the disk was shared with concurrent test runs. An earlier, quieter run measured 7.4 ms per success before the change (51.8 ms with 40 ms of emulated FUSE fsync latency). Every run persisted exactly 605 of 605 successes. FUSE writes were not measured; the per-read freshness `stat` costs 2.4 µs p50 there. Verification: the owning crate's test suite, whose failing-first spec is `test_success_recording_never_waits_for_store_io`, and the production shutdown order in the owning crate's test suite.

### Key-health exit flush

Problem: interpreter exit ran `shutdown_key_stats` with a 5 s deadline that no contract recorded (production shutdown has its own process backstop, `TOFU_SHUTDOWN_HARD_SECS` in packages/tofu-server/src). Processes that record and exit together queue their exit commits on the store's flock, and every commit also read the server config, and on a first commit imported the face module, while holding it. Once that queue outlasted the deadline the exiting thread stopped joining the flush worker, could not take `_persist_lock` from the worker's commit in progress, returned False, and the process died with the worker's batch and everything recorded after it. `test_cross_process_counters_and_overrides_do_not_lose_updates` flaked about once in 20 runs on a loaded host.

Decision: delete the deadline. Exit never abandons a commit it can still complete ("Joined producers" in [DEFENSIVE_PATTERNS.md](../DEFENSIVE_PATTERNS.md)): `shutdown_key_stats` joins the worker however long its commit waits for the flock, then commits what was recorded after that commit took its batch. The flock covers only reading, applying, folding and the atomic fsync'd write: `_namespace_fold_map` (the config read and import) runs before it. A failed commit still returns False after one attempt and keeps its mutations pending; production shutdown stays bounded by its hard deadline.

Alternatives rejected:
- Keeping a fixed deadline and handing later mutations to the in-flight commit: the in-flight batch itself is still dropped whenever the queue outlasts the deadline.
- A longer deadline: another arbitrary knob, and it still loses once the processes' queued commits outlast it.
- Per-process journal files merged by a later commit: a new file format and recovery owner for reconstructible telemetry.
- Skipping fsync for telemetry commits: the same document carries manual overrides, which are durable user state.

Measurement (shared host, `/tmp` on local md RAID, 20 rounds per tree alternating base/fix, every round a fresh process set released by one barrier and exiting without a flush): with the flaky spec's shape (8 recording plus 5 override processes) neither tree lost an update in these quieter rounds; the slowest round took 5.39 s from release to the last exit before and 4.05 s after (means 1.57 s and 1.36 s). With a slow volume emulated by holding the flock 0.75 s longer per commit (8 processes, 3 successes and one 429 each), the old exit path lost counters in 20 of 20 rounds, 144 of 480 successes, two or three processes' counters entirely per round; the new one lost none in 20 of 20 rounds, at 6.3–10.7 s per round. Verification: `test_processes_that_record_and_exit_at_once_lose_no_counters` (the slow-volume case is `slow`-marked), `test_shutdown_waits_out_an_in_flight_commit_and_persists_what_follows` and `test_store_commit_runs_no_import_or_config_read_under_the_flock` in the owning crate's test suite.

### Key-health admission reads

Problem: a dispatcher pick reads one `is_key_enabled` verdict per candidate slot, and every read stat'ed the store for cross-process freshness while holding `_lock`. Each `stat` releases the GIL; under GIL pressure the thread then waits a whole scheduling round to get it back while still holding `_lock`, so every other reader, including the dispatcher-lock holder, queued behind it. With about 1,600 live request-scoped slots one pick paid about 1,600 such handoffs inside the global dispatcher lock. Separately, the flush worker was started while holding `_lock`: `Thread.start` waits until the new thread runs, so a concurrent admission read (and the dispatcher-lock holder making it) waited for a thread start; a production stall dump showed exactly that chain.

Decision: an admission read never stats the store while holding `_lock`. It fingerprints the store first (`_observe_store`) and compares under the lock, reloading only when the store changed. `key_admission_batch()` lets the reads of one selection share one freshness check: entering the block checks once, before the caller takes its own locks, and the reads inside use the in-memory snapshot, which already holds this process's decisions and telemetry, so a decision recorded inside the block is still seen and a commit by another process is seen by the next batch. The batch is a context variable, local to its execution context. The flush worker is claimed under `_lock` and started after the lock is released; shutdown tolerates a claimed worker that has not started yet, because its own final flush persists everything that worker would have written. The dispatcher's use of the batch is described in [llm_io.md](llm_io.md) ("Slot pool scopes").

Alternatives rejected: a time-based freshness cache adds a staleness window to tune; an inotify watcher adds a thread and a platform dependency; starting the worker at import keeps an idle thread in every process. Verification: the owning crate's test suite.

### Key-health siblings

Problem: the last-resort guard needs a key's siblings, the live credentials of its owner + Provider namespace, on every admission read. `_list_siblings` rebuilt that map for every namespace by walking every live dispatcher slot, once per 30 s (`_SIBLINGS_TTL_SEC`) and again for any namespace missing from the cache, inside the pick under the global dispatcher lock: O(all live slots), about 1,600. Between rebuilds it served lists up to 30 s stale, so a withdrawn credential could still win last-resort promotion while the live keys stayed disabled, and a newly minted one was not counted. Settings reads of namespaces without live slots rebuilt it on every call.

Decision: `SlotPool` keeps an exact index of live credentials per key-health namespace (`Slot.key_stats_provider_id()` → `Slot.key_stats_key_name()` → number of live slots), updated in the same dispatcher-lock critical section as route-group publication and withdrawal, and rebuilt with the pool on configuration reload or generic list edits. A credential stays listed while any live slot uses it. `_list_siblings` reads one published sorted tuple (`SlotPool.key_stats_key_names`), so no admission read walks the pool and the result is exact the moment a group is minted or withdrawn. Each slot is uncounted under the identity it was counted with, so editing a pooled slot cannot unbalance the counts. The TTL and its cache are deleted.

Alternatives rejected: a shorter TTL (a staleness knob, still a periodic full walk under the dispatcher lock); invalidating the cache on publication and withdrawal (a full rebuild per route-group mint); a credential set without counts (withdrawing one of several slots sharing a credential would drop a live credential).

Measurement (scratch harness, shared host, fresh processes alternating base/fix, 1,600 live slots in 30 route groups of 53 plus 10 configured, real key admission on an isolated store, 8 CPU-bound threads, one thread doing pinned picks): steady-state picks stayed within noise, p50 0.37–0.39 ms before and 0.39–0.40 ms after (3,000 picks per run, three runs each; p99 about 5.6 ms, one GIL switch interval, in five of the six runs). The pick that paid the 30 s rebuild before took p50 1.8–6.7 ms, mean 17–24 ms and up to 0.4–0.9 s; it no longer exists. benchmarks/ (retired to git history) (four pinned and one unpinned picker, a group minter, 8 CPU-bound threads, 65 s, four alternating runs per tree) cannot resolve the change: its pinned p50 is bimodal on both trees, 0.25–0.29 ms or 0.9–1.2 s (two of four runs slow before, one of four after), and its unpinned picks and group mints take 0.2–1.5 s at p50 on both. Verification: `test_pinned_pick_never_walks_the_live_pool`, `test_key_health_siblings_follow_route_group_mint_and_withdrawal` and `test_key_health_siblings_follow_reload_and_list_edits` in the owning crate's test suite.

### Codex model catalogue lifecycle

`packages/tofu-oauth/` keeps a private, reconstructible last-good personal
catalogue: normalized rows, account fingerprint, and ETag, never a token. The worker carries its resolved owner and tenant through every refresh and provisioning path, including cache hits, pending admission and fallback; account fingerprints remain a separate credential-switch fence. Login
or row changes reset to three minutes; stable 200/304 responses and errors back
off 6→12→24→48→60 minutes. Logout ends it; unauthenticated launch creates none. `codex_version` returns a pinned floor/last-good version without waiting for npm. One demand-driven owned worker coalesces refreshes, with a monotonic 60-second failure backoff and reset/shutdown publication fences; no executor or timer is added. Problem: cold/stale request preflight blocked on registry latency and concurrent calls duplicated work. Decision: background cache refresh; alternatives rejected: synchronous npm checks or one worker per request. Spec: `test_codex_version` (24 concurrent callers, one fetch).
Measurement (synthetic, Python 3.12.13): with a 250 ms fetch delay, 30 cold resolver calls had p95 250.841 ms before and 0.218 ms after; imports/token resolution/model inference are excluded. Across 20 batches of 24 readers, all returned before fetch release with one fetch per batch; live workers/retained handles were 1/1 while blocked, 0/1 after completion, and 0/0 after joined reset. Cache I/O used warm local temporary storage, not deployment FUSE; this is not an end-to-end Codex speed claim.

### ChatGPT/Codex subscription is not API credit

The ChatGPT plan includes a Codex usage allowance, not an OpenAI Platform API
credit. The pricing guide states that API-key sessions use separate API pricing
rather than the ChatGPT allowance, and the credit help page says usage credits
"are not API credits"; there is no redemption or claim endpoint that turns a
subscription into a Platform key or balance. Codex access tokens are a
Business/Enterprise authentication credential for CLI/app-server automation,
not a Platform API key, and they do not create API credit.

The subscription is still usable directly through the Codex backend.
`oauth_codex` targets `https://chatgpt.com/backend-api/codex` with the stored
ChatGPT OAuth bearer and `chatgpt-account-id`; the same bearer is rejected by
`api.openai.com` for missing API scopes. Settings → 订阅登录 → Codex
subscription → 连接 ChatGPT (browser or device code) is the only user action:
the discovered roster passes `packages/tofu-model-routing/` and becomes
selectable supply without a pasted API key. A missing or expired login is
`authenticated: false` with an `auth_issue`, and request preparation raises
`SubscriptionLoginRequiredError` naming the absent OAuth token; it never falls
back to an API key. The only redeemable Codex entitlement is the earned
rate-limit reset (`rate_limit_reset_credits`), owned by the existing reset-offer
command and distinct from both API credit and the Codex usage-credit balance.

Evidence and live probe output:
`../evidence/codex-subscription-api-20261126/`.

## Codex account usage and earned resets

Quota-window rollover and manually redeemable reset credits are distinct.
Their owner-scoped cache, refresh, Push, logout, and notification lifecycle is
specified in [`../CODEX_ACCOUNT_USAGE.md`](../runbooks/CODEX_ACCOUNT_USAGE.md).
The same runbook owns the per-login local usage projection
(`GET /api/v4/oauth/usage`, `packages/tofu-oauth/`): one witnessed scan
feeds both the Codex account attribution and the subscription-directory
provider/plan totals with their public-price token equivalents. The scan
pipelines cold/changed conversations through the shared bounded history read;
unchanged conversations reuse their witnessed records. This removes serial
storage round trips without changing attribution or history coverage. A
separate usage store or a shorter history window would require new authority
or change those totals. The route never performs a provider network call;
vendor meters come from the separate
`GET /api/v4/oauth/usage/quotas` read, so opening Settings never waits for a
vendor before showing the local record.

## Subscription plan tiers and value ranking

Effective unit cost is the monthly price divided by the last 30 days of local
tokens; the price catalogue is `packages/tofu-oauth/`. It contains
only vendor-published monthly tiers with an official HTTPS source and check
date. A subscription with one published tier is unambiguous; a multi-tier
subscription stays unranked until the owner records the tier they purchased.

That choice is owner data, not a tuning parameter: `subscription_tiers` on the
revisioned tenant/user-scoped model-routing aggregate maps provider → exact
catalogue tier name. `SubscriptionAccounts.select_tier`/`clear_tier` write it
through the same revision-CAS repository as `subscription_accounts`; an
explicit clear stores `null` and suppresses provider hints so the row returns
to unranked. Generic routing writes preserve the private field and cannot
change it. `GET /api/v4/oauth/usage` stamps the routing revision into
`subscriptionPricing.revision`; the ranking row sends that revision with
`select_tier` / `clear_tier`, so concurrent edits are detected rather than
silently overwritten.

Tier detection never guesses. Codex's OAuth token `chatgpt_plan_type` claim is
adopted only when it names exactly one catalogue tier (`plus` → Plus) and the
subscription has one connected account; `pro` matches Pro 100/Pro 200/Pro 500
and therefore stays undecidable, and a multi-account subscription is always
ambiguous. Claude and Kimi expose no billing tier; plan-key meters report usage,
never the purchased tier. Quota percentages are never used to infer a tier.

The collapsed ranking row shows the subscription and account count, unit cost,
30-day tokens and provider quota. Expanding the row reveals the monthly fee,
calculation, official source link and check date, plus the existing tier
controls. The methodology fold carries the definition and exchange rate.
Owner and provider sources retain their evidence. Verify with
the owning crate's test suite,
`frontend/src/features/settings/subscription-usage.test.ts`, and
the owning crate's test suite and
`test_settings_subscription_progressive_browser`; viewport screenshots live
under Git history and
Git history

## Plan quota: the vendor's own meters

The Rust quota route reads connected plan accounts from the owner's routing
document. OpenCode Go and Command Code meters use first-party GET requests
through the shared subscription network. Each request revalidates the routing
revision and key before sending. Responses retain the existing 30-second
per-request deadline and 1 MiB body limit. Plans that require console
credentials or lack a connected key return account-level reasons. The local
usage route remains independent of vendor reads.


A coding plan's remaining allowance is provider accounting, never a local
estimate: packages/tofu-model-routing/src holds the one registry that maps a
subscription provider id to the reader that asks that vendor, and
`GET /api/v4/oauth/usage/quotas` publishes its answer as `planQuotas` beside
the local `$/Tokens/Requests` record. That route may spend seconds on vendor
network reads, so the local record has its own fast route: the browser holds
one quota read per Settings opening, paints the last successful reading while
the refresh runs, and names a failure with a retry instead of blocking the
record. A reader returns either the vendor's meters
(`windows[]` with `used_percent`, `remaining_percent`, `resets_at`) or an
explicit `unavailable` plus a `reason`; every requested plan gets an entry, and
the reason is repeated per connected account so the Settings account row can
name it.

The reason vocabulary is the contract's: `not_connected`, `unauthorized` /
`entitlement` (the provider refused this key), `account_credential_required`
(the vendor exposes quota only to an account-level credential),
`usage_not_integrated` (no reader for that vendor yet), `network_failed`,
`credential_unavailable`, `shape_drift`, `http_<status>`. A plan is never
rendered as `0%` and never borrows the local record when the vendor did not
answer.

Alibaba Model Studio is the measured `account_credential_required` case. The
personal Token Plan percentage is the console action
`zeldaHttp.apikeyMgr./tokenplan/personal/api/v2/usage`, which the official
`bl usage token-plan` command calls through the
`bailian-cs.console.aliyun.com` gateway; both the command and the gateway
require a console access token (or an Aliyun AccessKey exchange). The team
OpenAPI `GET /tokenplan/subscription/stats` and `/seat-detail` on
`modelstudio.cn-beijing.aliyuncs.com` require a Date header and an ACS-signed
AccessKey. A Token Plan key (`sk-sp-…`) authenticates inference only:
`GET /compatible-mode/v1/models` answers 200 and a chat request answers 429
with the plan's exhaustion/reset instant, but the console gateway rejects the
key with `BailianGateway.Login.NotLogined`, the OpenAPI gateway with
`InvalidAccessKeyId.NotFound`, and every non-chat path on the token-plan host
is 404 or the chat handler's 400. OpenCode Go is the readable counterpart
(`GET /inference/go/v1/usage` with the plan key). Command Code is the other
readable plan: the same Bearer key reads `GET /alpha/whoami?limits=1` and then
`GET /alpha/billing/credits?orgId=…`, whose `credits.windowLimits` states the
rolling 5-hour (`fiveHour`) and `weekly` meters as used/cap credit values with
an epoch-millisecond `resetAt`; packages/tofu-model-routing/src publishes
exactly those two windows and never a monthly percentage, because the payload
states remaining credits rather than the plan's monthly pool. OpenDesign is
the second `account_credential_required` case: its plan key authenticates the
`amr-link.open-design.ai` inference/models host only (`/v1/usage` is 404),
while `GET amr-api.open-design.ai/api/v1/wallet/balance` requires the
signed-in console control key. The probe log, the per-provider audit and the
minimal account-credential plan are in
Git history

Verify with the owning crate's test suite,
`frontend/src/features/settings/quota-reason.test.ts` and the plan-account
browser journey.

## Billing flow

`GET /api/v4/billing/payments` lists the authenticated billing account.
A request without an account receives `403`. An administrator can select
one account using `user_id`. `GET /api/v4/billing/redeem-codes` requires
administrator scope, including when filtering by batch or redemption status.
The SQLite sidecar verifies its configured owner and the account binding for
ordinary payment reads before applying status filters and pagination.

`lib.cost.compute_cost` is the rate engine used by charging and user-visible
cost projection. Model rates come from packages/tofu-core-utils/src/pricing/; do not add a second live
rate table under billing. Static pricing import does not initialize the shared
HTTP stack; only an explicit online refresh owns that lazy dependency.

Model-id lookups must go through `lib.pricing.pricing_for_model` (or `lookup_pricing`), never a raw `MODEL_PRICING.get`: the seam folds one trailing dated-checkpoint stamp (`-MMDD` / `-YYYYMMDD`) so a pinned snapshot (`deepseek-v4-pro-0813`) inherits its rolling alias's row. A dated pin therefore needs no pricing row of its own — add the alias it folds to instead.

A resolved context tier carries only the rates its source declares; every
other rate is inherited from the model's declared row, then the documented
defaults (cache read 0.10, cache write 1.25 of input). Problem: the legacy CNY
tier table declares only input/output per context, and its translator wrote
`cacheReadMul` 0.0 over the model row, so declared cache hits (hy4-preview's
¥0.3, every Qwen row's 10%) were billed as free. Decision: tiers inherit, and
the CNY table may declare its own cache rates per row (the two rows without a
model row keep the 1.0 write rate the translator always applied).
Alternative rejected: copying cache rates into every tier row, a second
declaration of the same fact that drifts. Specification:
the owning crate's test suite.

FRIDAY (the YourProvider AIGC gateway, `your-llm-gateway.example.com`) bills Claude cache
tokens by its own multipliers of the model's base input. Problem: every
consumer priced FRIDAY Claude rounds with the creator's row, so Opus 5.5 and
Sonnet 5.5 cache reads (Anthropic: 0.05x) were displayed and debited at half
of FRIDAY's documented read charge. Evidence: 学城 2762588777 《Friday 大模型平台
Claude 模型接入推荐实践》 §1.3 (modified 2026-05-15, read 2026-11-08), verbatim
`| 5m（默认） | × 1.25 base | $3.75 |`, `| 1h | × 2.0 base | $6.00 |`,
`| 命中读取（任意 TTL） | × 0.1 base | $0.30 |`. Decision: the FRIDAY gateway
profile (`bundles/yourprovider/gateway_profiles/friday.json`, `docs/PUBLIC_CORE.md`
D3) declares those multipliers once (`claude_cache_multipliers`) and its exact
provider ids (`yourprovider`, which a fresh install of the YourProvider template
creates, and `example-corp`, the deployment's provider imported by the v1→v2
cutover); packages/tofu-core-utils/src/pricing installs, at import, one provider row per
Claude-family `MODEL_PRICING` row for each of them. A core with no overlay
installs none. The row keeps the creator's base
input/output, currency, tiers and their evidence and replaces only the cache
multipliers, so `lookup_pricing(model, provider_id)` returns it to every
consumer: the per-round and Turn cost stamps the conversation shows, the My
Day calendar, the message-cost endpoints, billing receipts, native settlement
without an Offering price, and compaction summary pricing and cache economics.
Any other provider, such as a direct Anthropic key, keeps the creator's row.
Gaps: FRIDAY publishes no base price for any Claude model, and the page
predates Opus 5.5 (GA 2026-09-22) and Fable 5.1, whose official reads are
0.05x and 0.025x; nothing else ties 0.1x to them, and the gateway's responses
carry token counts only. A FRIDAY provider installed under another id keeps
the creator's row until it is added there. Stored costs are not rewritten:
round and Turn stamps settled before the change keep their recorded rates,
while surfaces that price from usage at read time (today's My Day total,
unstamped rounds, past days not yet in the daily cost cache) use the new row.
Alternatives rejected: changing the creator rows (would misprice direct
Anthropic routes); Offering `actual_pricing` from template recipes (needs a
base price FRIDAY does not publish, template convergence never rewrites a
stored price, and display pricing does not read it); installing every
Offering price into the registry (reprices 62 unrelated live offerings); a
resolver-only overlay (registry snapshot readers such as compaction's verified
lookup would not see it); binding provider ids from the routing authority at
route time (processes that price before reading it would disagree).
Specification: the owning crate's test suite.

For billed requests, `packages/tofu-business-domains/` owns the full sequence:

1. estimate and reserve before dispatch;
2. settle the reservation against terminal usage;
3. append an idempotent ledger entry and update the wallet in one transaction;
4. reclaim abandoned reservations through one durably claimed scheduler task.

Problem: task-backed chat and agent-run routes duplicated reservation, HTTP
refusal and lifecycle binding. Decision: `packages/tofu-front-rs/host/src/routes/` owns
that concrete HTTP preparation over `request_flow` and `ExecutionSession`, with
explicit account, session, task, conversation, final messages, config, completion
hint and model lookup. Empty accounts skip estimation, conversion, reservation
and binding; nonempty accounts bind even a zero reservation. Completion integer
conversion stays inside the reservation failure guard. Chat's settlement model
lookup remains late-bound to its config; agent-run retains its resolved model.
Refusal/error causes and original exception propagation are unchanged. The
session still owns rollback, pre-dispatch refund and terminal settlement,
including deferred cleanup debt.

A refused reservation is the 402 `insufficient_credits_response`, shared with
the direct relay: kind `insufficient_funds` on both majors (v1 `error_kind`, v4
problem `code`) and a v1 string `error` naming the recovery, adding credit
(docs/contracts/HEADLESS_API.md 3.8). Problem: on 2026-11-09 it became a
`budget_exceeded` envelope, which told the caller to adjust a task budget,
turned the v1 `error` string into an object and made the SDK's
`TofuError.kind` `budget_exceeded`. Alternatives rejected: a new typed
error-envelope kind (that enum names task failures, and its locale and label
parity would need a browser release for an HTTP refusal the browser never
reads); reusing `quota` (it names a provider key, recovered in Settings → Keys).

Alternatives rejected: a generic billing/dependency framework obscures the
existing owners; copying the block permits financial error paths to drift;
folding in the direct relay changes its invoice and thread-placement contract.
the owning crate's test suite exercises both handlers without
storage or services. Empty accounts retain zero estimate/reserve/bind/wallet
calls; billed preparation retains one prompt estimate, one reserve and one bind,
including zero holds, with no extra wallet read. Positive holds still make one
wallet reserve; disabled/free preparation makes none. Routing alone is already
offloaded; preparation stays on the request loop and settlement on its owning
terminal caller. This consolidation reduces runtime duplication, not ledger
operations, and establishes no whole-service latency improvement.

Direct paid relays use `request_settlement` and the shared `reservation_admission` wallet barrier. The [direct request settlement contract](../contracts/HEADLESS_API.md#direct-request-settlement) owns complete physical-attempt invoices, unknown holds, cold recovery and limits.

`wallet_janitor` alone queries bounded stale reserves, skips known-running requests, and uses settlement's idempotent release; `janitor` is thread-free compatibility. Its durable five-minute task runs only for multi-user billing, so open/private/BYO-only modes poll zero times. `TOFU_BILLING_JANITOR=0` and the legacy TTL alias remain. Distributed scheduling invents no owner; `TODO(enterprise)` requires owner enumeration and durable in-flight leases.

Native billed roots with positive holds acknowledge one zero-value `native_admission` ledger entry before model dispatch. Registered children resolve that exact live root through the shared execution account; they do not invent a second wallet. `packages/tofu-business-domains/` owns this barrier and its root-local ACK cache. The ledger kind and guard vocabulary are generated from `contracts/tofudb_ir_v1.json`; the existing wallet transaction and immutable ledger remain the authority on both SQL and Tofu-DB.

Problem: a Flow child may incur paid fees before its root has a terminal result or a native ROOT checkpoint. Best-effort task-result metadata can be absent or replaced, causing a cold janitor to classify the hold as legacy and refund it. Decision: wallet admission and every standalone release serialize on the same wallet authority. Admission requires the original positive, unreleased reservation and no terminal debit. A protected hold can only be released by exact settlement; generic ledger append cannot bypass the barrier or manufacture an admission. Missing native invoice evidence stays unresolved even if task/conversation records are deleted. The admission entry never claims a price, usage or completed result.

Each admission attempt uses a fresh command delivery identity and the same stable ledger identity. Reusing an earlier command receipt could skip the live hold check after settlement; identical live retries instead revalidate and return the existing ledger entry. Lost ACKs cannot grant a cached provider permit. The joined model callback rechecks cancellation after ACK, and failed admission remains provably unsent. Subsequent requests on the same live root reuse its exact acknowledged owner/wallet/task/amount tuple. Unbilled or zero-hold execution creates no entry.

Alternatives rejected: persist only an in-memory flag or task metadata (crash, checkpoint replacement and deletion lose it); query a marker then refund outside the transaction (a concurrent admission can win between the read and release); or freeze an incomplete root invoice while children are still running (missing quotes become a false zero-debt settlement). One bounded immutable ledger entry per billed root is financial evidence and follows ledger retention, not cache GC. It introduces no poller, thread, extra balance charge or per-round durable write.

A private SQLite measurement over 64 roots and 640 acknowledged retries recorded 64 admission commands and zero cached commands: median warm admission 1.248 ms, cached validation 5.463 µs, and 272 JSON bytes per ledger entry. The root cache tuple plus lock occupied 128 shallow bytes, excluding referenced values. Total physical file growth was 2,776,880 bytes, including ordinary receipts, indexes, logs and allocation; this is not per-entry storage cost. These measurements do not establish native-engine or end-to-end model/Goal recovery latency.

The append-only ledger is authoritative; wallet balance is a recomputable cache. Reserve and settle must share one enablement decision per request; if billing is disabled after a reservation was created, settlement releases that durable hold rather than stranding it behind the disabled path.

### Dynamic and frozen charge ownership

Problem: the dynamic rate adapter also owned native child fee witnesses,
account coverage and frozen credit folding. Checking each transferred row
scanned every grant and hashed unrelated rows, multiplying work as actors grew.

Decision: `cost` retains canonical dynamic pricing and unit conversion;
`cost_types` owns their shared integer result. `native_cost` keeps frozen
credit folding and its mutually dependent live/recovered witnesses together.
Terminal capsules and wallet recovery remain with `native_settlement`.
Internal callers import the native owner directly; the public
`cost.CostBreakdown` export remains the same shared type.

Each projection builds a temporary index from original producer/round to all
candidate grants, only when transferred rows need validation. A candidate still
passes its existing exact digest and owner checks. The index preserves distinct
payers, repeated local round numbers and multiple candidate witnesses; it never
caches authorization across projections. Duplicate transferred rows, modified
evidence, unknown usage and uncovered account spend still refuse settlement.

Alternatives rejected: a generic pricing strategy would obscure the prohibition
on repricing frozen fees; separating mutually validating witnesses and folding
would introduce circular dependencies; a persistent permission cache would need
invalidation and could authorize changed evidence. Limiting actors or invoice
rows would change accepted work. The optimization removes unrelated checks
without changing ledger operations, fees, retained evidence or admission policy.

Verify the native fee lookup, child transfer, recovered actor, prefix restore,
terminal settlement and wallet lost-ACK specifications, plus the canonical
generated pricing oracle. Performance comparisons must use identical original
quotes and account coverage, and report invoice-validation cost separately from
end-to-end execution.

### Payment amount conversion

**Problem:** binary floating-point conversion lost integer credit units, while
invalid or zero configured rates silently selected the default. **Decision:**
`payments/amounts` converts exact decimal rates using the existing credit unit
and half-even rounding, independent of the caller's decimal context. Only an
absent `credit_per_minor_unit` selects 1.0. Nonfinite/nonpositive rates, noninteger
minor amounts, zero rounded credits and signed 64-bit overflow refuse before
storage. The accepted payment row freezes its credit amount for settlement.
**Alternatives rejected:** rounding through floats retains precision loss;
substituting a default for invalid configuration silently changes the purchase.
Verify the owning crate's test suite and payment concurrency tests.

### Stripe webhook admission

**Problem:** checkout completion can precede payment, while separate event
handlers could credit the same transfer under a session ID and a PaymentIntent
ID. Signature dictionaries also discarded valid signatures during key rotation.
**Decision:** `packages/tofu-business-domains/` authenticates the unchanged body
against every v1 signature with one unambiguous timestamp and the existing
five-minute tolerance. It admits received nonnegative integer amounts and
explicit currency/owner facts. Checkout events require one-time payment mode
and `payment_status=paid`; delayed success uses the same path. Zero received
funds, unpaid sessions and unrelated events acknowledge without storage writes.
Malformed signed facts return 400. A requested amount never substitutes for
an absent or zero received amount.

PaymentIntent identity is the sole Stripe settlement key, including expanded
intent objects. `payments/stripe` joins authenticated facts to a durable local
quote and binds its provider identity before settlement. Storage errors propagate
for retry; transactional wallet/ledger idempotency and rollback remain authoritative.
**Alternatives rejected:** crediting completion mints unpaid balance; a session
fallback splits deduplication; accepting only the last signature breaks rotation;
a second receipt store duplicates the existing financial authority.
This follows Stripe's [payment event guidance](https://github.com/stripe/ai/blob/main/skills/stripe-best-practices/references/payments.md#webhooks-and-fulfillment)
and [secret rotation contract](https://docs.stripe.com/events/manage-webhook-endpoints#roll-endpoint-signing-secrets-periodically).
Verify `test_stripe_webhook_admission`, `test_stripe_payment_settlement` and the
Sidecar settlement rollback specification. Payment record/bind/find/list/settle
run on SQLite, PostgreSQL and both native transports.

### Stripe checkout quote and provider binding

SQL ownership is explicit: `operation_domains/billing` declares operations;
`operations_pkg/_billing_wallets` owns wallet/ledger/reservation transactions,
`_billing_redeem` owns redemption and `_billing_payments` owns quotes,
binding and settlement. Both credit producers call the same wallet owner;
`_billing_values` holds only shared scalar/JSON validation. Native checkpoint
settlement imports the wallet owner directly. Keeping all implementations in the
catalog or duplicating wallet application in each producer was rejected because
it obscures transaction ownership and allows financial invariants to drift.

**Problem:** creating the remote Session before a nonfatal local write could
expose a payment link without a durable quote. A later PaymentIntent callback
created another row using the current credit rate, leaving the original Session
pending and changing an already quoted purchase.

**Decision:** `payments/_common.prepare_payment` records one pending quote with
an independent local ID and empty provider ID before provider IO. Creation requires
both the API secret and callback signing secret. Stripe receives the local ID in
both Session metadata and `payment_intent_data.metadata`, and as the request's
idempotency key. Owner, amount, currency and credit are frozen in that row.
`billing.payment.bind` atomically verifies those facts and claims one nonempty
provider identity. Competing payments cannot share a claim; a different identity
cannot replace an accepted binding. Failed/unbound rows cannot settle. Binding
and settlement retain independent command receipts so retry after either commit
acknowledgement is lost can finish without repricing or credit duplication.

Legacy canonical PaymentIntent rows retain their original quote. A pending
legacy Session row can migrate only when an authenticated Checkout event names
that Session and it matches the row's saved `raw.checkout_session`; the same
transaction replaces the provider claim. The old Session identity remains in
settlement evidence. Callbacks cannot create a missing quote from user metadata;
unmatched historical payments require reconciliation. Historical duplicate rows
are not deleted or repriced. Offline native migration preserves independent
pending quotes without inventing empty provider claims.

**Alternatives rejected:** callback-created quotes permit repricing; keeping both
Session and Intent rows duplicates purchase state; a new order table or receipt
store duplicates existing authority. Existing SQL partial unique indexes and
native claim indexes already express optional provider identity.

**Checkout error taxonomy. Problem:** `/api/v1/billing/checkout` answered every
`RuntimeError`/`ValueError` from order creation with 400 and its raw text, so a
malformed merchant key, a missing signing dependency, a network failure or a
Stripe outage read as the customer's mistake. **Decision:** order creation raises
`BadRequest` only for caller-attributable refusals: an unconfigured provider
(`field=provider`), an invalid currency (`field=currency`) and a Stripe HTTP 400
parameter rejection (for example an amount below the provider minimum). The
route keeps those 400s with their `error_kind` (`not_configured`,
`stripe_checkout_failed`); any other failure is a logged, redacted 500 and a
storage failure keeps the storage taxonomy. **Alternatives rejected:** treating
every Stripe 4xx as the customer's fault would also blame them for an invalid
secret key (401) or provider throttling (429).

Provider references: [Stripe metadata propagation](https://docs.stripe.com/metadata)
and [idempotent requests](https://docs.stripe.com/api/idempotent_requests).
Verify `test_stripe_checkout_admission`, `test_stripe_checkout_lifecycle`,
`test_payment_binding_contract` and `test_payment_quote_migration`; SQL rollback,
legacy migration, concurrent claims, cold restart and lost acknowledgements are
part of the contract. Growth evidence and retention live in
[storage operations](../STORAGE_OPERATIONS.md#payment-quote-retention).

### Alipay local-order authority

**Problem:** valid provider signatures alone did not bind a callback to this
merchant's order, amount or wallet. Order IDs could collide within one millisecond,
and request signing incorrectly used the notification exclusion rules.
**Decision:** checkout signs page-pay fields including `sign_type`, assigns a
random order ID, and durably records the pending payment before returning the
redirect. The existing row freezes wallet, CNY cents, credit micro-units, app ID
and seller ID; no second order store is introduced. Configure
`payments.json:alipay.{app_id,seller_id,private_key_pem,alipay_public_key_pem}`.
The requested seller is also present in `biz_content`.

`payments/alipay_protocol` owns signing and authenticated immutable payment
facts without configuration or storage IO; `payments/alipay` owns checkout
and the local-order join. Both providers share `payments/amounts` conversion
and `_common` persistence/settlement instead of duplicating money state.

Notify requires RSA2, one scalar value per form field, a valid signature, and the
configured app/seller. Paid notifications must also match the local order's
merchant binding, currency and exact amount. Only `TRADE_SUCCESS` and
`TRADE_FINISHED` settle; other authenticated states do not credit. Neither
`passback_params` nor order-name parsing selects a wallet. Plain `success` follows
the atomic settlement acknowledgement; storage errors retain retry behavior.
Replays and concurrent notifications use the existing payment/ledger idempotency.
Changing a rate after checkout does not reprice an accepted order.

**Alternatives rejected:** reconstructing orders from callbacks trusts remote
metadata as financial authority; timestamp IDs collide; separate receipt/order
stores duplicate existing durability; applying current rates on settlement
changes a purchase already quoted. Legacy outstanding orders without a locally
recorded merchant binding fail closed and require merchant reconciliation; do not
backfill ownership or balances from callback metadata. These durable pending
orders are financial evidence, not TTL-evictable cache entries.

A synthetic 2026-10-28 retention measurement created 16 orders and delivered 64
success notifications on each of SQLite, native daemon and native embedded.
Every backend retained 16 payment rows and 16 ledger rows: callbacks created no
additional payment rows. Compact UTF-8 JSON measured 346 bytes per pending row,
917 per settled row and 276–278 per ledger entry. Observed total file growth after
pending creation was 428,480 / 89,791 / 94,901 bytes, respectively; after callbacks
it was 2,537,920 / 422,619 / 416,214 bytes. Physical totals include receipts, logs,
indexes and allocation, so they are neither per-row costs nor throughput claims.
Each new checkout retains one pending record even if the buyer abandons it;
cleanup must not treat that evidence as a reconstructible transport cache.

Protocol references: [Alipay notification validation](https://developer.alibaba.com/docs/doc.htm?articleId=105902&docType=1&source=search&treeId=193)
and [official page-pay request signing](https://github.com/alipay/alipay-sdk-python-all/blob/master/alipay/aop/api/DefaultAlipayClient).
Verify `test_alipay_admission` and `test_alipay_payment_settlement`: independent
RSA checks, bad merchant/amount/no-order refusals, opaque wallets, same-millisecond
orders, storage restart, concurrent delivery, committed lost ACKs and public HTTP.

## Subscription account model

Host-local OAuth configuration belongs to the personal owner in Open or Private
mode with no tenant. Other owners and tenant sessions use their own account
authority. The presence of personal configuration does not change their
subscription directory, account inventory, usage, or legacy login detection.

In this personal scope, the OAuth status endpoint reads an existing service-owned
Codex login through the same account-binding and expiry checks used by native
Codex requests. The response reports the account's verified login state and
effective expiry without exposing credentials. Routing and catalog readiness
remain separate from local login status.

The subscription directory uses the requesting owner's model-routing document
for account and model projections. Personal mode includes an owned Codex
record after its account binding and expiry have been verified. The directory
uses that credential's expiry to distinguish a connected account from one
ready to use.
The directory remains available with legacy Claude or Kimi files on disk.
Claude and Kimi connection and readiness are projected from the owner's
routing account evidence.

The directory counts cached Antigravity models only for a verified personal
CLI account in the same owned routing document. It uses the same normalized
cache as the Antigravity composer catalog. A leftover cache has no effect on
the other subscriptions.

The account inventory projects the owner's durable subscription accounts at
their current routing revision. Native usage attributes receipts to exact
account IDs. Receipts for removed accounts and those without an account ID
appear under Unknown. Account availability and management fields remain
readable when tenant scope or storage reads prevent attribution.

Owned durable OAuth and local CLI account rows support `rename` and `default`
through `/api/v4/oauth/accounts/commands`. Both commands commit the existing
owner/tenant's routing document with the submitted `expected_revision`. The
response carries the committed revision. Alias and default changes preserve
other providers, credential references and account generations.

`remove` retires the exact owned OAuth or local CLI account at the submitted
revision and leaves the default unset when that account was selected. New
dispatches cannot resolve the retired account. After commit, the storage
authority attempts to reclaim its encrypted OAuth generation and retains it
if another account or routing credential still references it.

Existing Codex companion credit links with one bound OpenAI first-party
connection support API key rotation. Before staging the replacement, the
shared network authority verifies that the key lists an already authorized
wire model at the official catalog. The routing CAS retains the account ID,
default, connection and model grants. It reclaims the old encrypted key only
after confirming the commit and rechecking current references. An unconfirmed
commit keeps its staged generation available to the storage authority.

Settings can add another key to an existing Codex companion credit registration
with one approved OpenAI connection and one registered model and wire. The
catalog check must confirm that wire for the new key. Adding preserves the
provider registration, authorized models and existing account defaults. It
returns the new account ID and committed revision.

The first Codex companion link can use one maintained OpenAI text model already
registered as ready in the owner's routing document. Rust uses the existing
registration admission to validate the new official connection and deployment,
then verifies that exact wire through the OpenAI model catalog. The same
revision commit publishes the new supply and its first account. The owner's
existing model records stay intact, and catalog entries without matching
maintained registration do not gain a credential grant.

The subscription usage endpoint compiles the owner's stored native Turn usage
and aggregates distinct observed request receipts. It reads the conversation
projections in a batch and reports unavailable analytics when the scope or
storage reads cannot establish a result. Subscription pricing combines the
published catalog with the owner's selected tiers and the recorded exchange
rate. Selecting or clearing a published tier uses the owner's routing revision.
A revision conflict leaves prior selections intact. Repeating the current
selection at its current revision leaves that revision intact. A clear is
stored explicitly so the pricing projection can distinguish it from a plan
that has never been selected.

**Vocabulary.** A *subscription* is the upstream product the owner buys, identified by its model-routing provider id (`codex`, `claude`, `kimi`, `opencode_go`, `bailian_token_plan`, …). Its *access methods* say how an account authenticates and which execution engine may use it: `oauth` (browser/device sign-in owned by Tofu), `plan_key` (a plan-scoped API key), or `local_cli` (the vendor's installed CLI owns the credential). An *account* is one authorized credential or verified host-CLI profile of that subscription; a subscription has one or more. The *default account* is preferred by ranking, and changing it never grants or revokes supply. `packages/tofu-oauth/` is the single catalogue of this vocabulary; `packages/tofu-oauth/` owns account lifecycle for every method.

**One subscription, several access methods.** `SubscriptionSpec.accesses` publishes each method with `supported_runtimes`, `credential_owner` (`tofu`, `vendor_cli`, `plan_credential`) and `availability`; `method` remains the primary method for older clients. `/api/v4/oauth/subscriptions` additionally returns `access_methods` from `contracts/oauth_accounts_v1.schema.json`. ChatGPT therefore stays one `codex` subscription with two `available` paths: `oauth` executed by the ToFu runtime, and `local_cli` executed by `codex_app_server`. `bind_local_cli` accepts any subscription that publishes the method, records one verified host profile, and never creates a second subscription, a fake OAuth credential or a copied token. A mixed Codex directory counts Tofu-owned OAuth rows and CLI possession proofs separately.

**External agent runtimes.** A runtime is the engine that executes an agent turn, not another model identity or provider connection. `packages/tofu-agent-runtime/` (Rust) owns the runtime contracts, capability gates, context projection/handoff records, session bindings and the Codex app-server and ACP adapters (Antigravity and OpenCode); `tofu-agent-runtime` exposes them through a local stdio JSON service. It never reads vendor token files: Codex login, renewal, thread state and native compaction stay with `codex app-server`; Antigravity login stays with `agy acp`; OpenCode login stays with `opencode auth`. A runtime that can execute an agent turn is refused for model-round, title/embedding/L2-summary and unauthorized background-worker purposes unless it declares the corresponding capability. See [`../AGENT_RUNTIME_UNIFICATION.md`](../AGENT_RUNTIME_UNIFICATION.md) for the ownership matrix, context layers, failure/usage semantics and current gaps.

Direct OAuth is account-scoped for Codex and singleton for Claude/Kimi. Desktop subscription adapter auth files are a separate authority; their IDs do not identify direct OAuth credentials. The direct mutation endpoints reject undeclared fields rather than applying unsupported account selectors to a provider-wide credential. Plan-key accounts are ordinary routing credentials: the credential owns the encrypted key and model grants, while the private account row adds alias, default selection and the key fingerprint.

**Problem.** A server-side code exchange can complete after another login replaced its flow or logout cancelled it. **Decision.** Bind the final credential write to the same pending provider, owner and flow generation. This fences the local write, not the upstream grant. **Alternatives rejected.** A pre-network check alone leaves the publication race open; separate account files would introduce another credential authority.

The internal `packages/tofu-oauth/` lifecycle service stores private subscription metadata in the existing owner/tenant model-routing aggregate and encrypted token generations in its existing vault. Every account row carries `method` (`browser`, `device`, or `api_key`) and, for a plan-key account, `credential_id`; OAuth rows own a `oauth_…` token generation and plan-key rows keep an empty `secret_reference` because the routing credential owns the key. Legacy OAuth rows without these fields upgrade as `browser` on the next normalized write. A metadata revision fences management commands; a different, immutable secret reference fences the authorization generation. Rename and default changes do not replace a generation. Removing the default clears the selection rather than choosing another account. Generic routing projections do not advertise account records or resolve their vault references. SQL and native commit paths check staged reference existence inside the commit fence; cleanup retains references in the current aggregate. Obsolete and abandoned staged references are reclaimed by the existing orphan collector. The internal Codex account flow completes a browser PKCE exchange with exact state or polls a bound device grant. It requires the returned bearer to prove the same upstream account as its token metadata and writes only through the account lifecycle service. Python request groups expand each scoped grant into one candidate per authorized account generation (default first, stable order) from their issuing routing snapshot and bind the selected generation per slot; native application routes pin the exact generation from their issuing routing snapshot. An aggregate without Codex OAuth account rows keeps legacy behavior even when the unified inventory holds other subscriptions' plan-key rows; a Codex-scoped aggregate without a default refuses the Codex route. Python checks the bound generation again at wire dispatch. A caller-pinned binding treats a rejection as terminal rather than invoking the legacy refresh or rotating credentials; a router-selected binding (`subscription_account_rotation`) retires only the rejected generation and rotates to a sibling account authorized by the same scoped grant, never to the legacy singleton or another provider. The admin-scoped `/api/v4/oauth/subscriptions` directory lists every subscription with its method, connection state, account counts, default and model count. `/api/v4/oauth/accounts?provider=<id>` lists any subscription's accounts and accepts exact revisioned management via `/commands`; `/flows/{flow_id}` reads one owner/tenant-bound flow. `contracts/oauth_accounts_v1.schema.json` owns both generated clients; `scripts/ --check` rejects drift. Plan-key `add` verifies the key against the plan's authenticated `/models` listing, rejects a duplicate fingerprint, and creates or reuses the ProviderAccess with one new credential whose authorization covers every confirmed Offering. `reauth` with `method=api_key` replaces that credential's secret generation without changing the account id. `remove` deletes the credential; removing the last account removes the provider and disconnects the subscription. Alias and default commands create the private row lazily for a legacy connected key, so no migration pass is required. Browser completion requires the code and state (paste the full callback URL in the UI); device flow uses explicit poll commands at the returned interval. Linking an account neither imports the legacy credential nor selects a default, and removing the default never falls back. The explicit `admit_supply` command can initialize a clean owner's Codex route from a fresh first-party catalog for the named account. Only observed, visible wires matching maintained official model identities gain exact account/wire grants through normal registration and revision CAS. Scoped catalog requests require server-side subscription egress: the shared route authority refuses desktop relay routes before the vault credential is read, and catalog HTTP does not follow redirects. Linkage or changing the default does not grant supply; this initial-admission command refuses to replace an existing provider. Legacy catalog reconciliation cannot rewrite scoped Codex supply. Scoped credentials require explicit reauthorization when expired or rejected (a Python or settled native HTTP 401 marks only the selected generation). The native path neither retries, refreshes, nor switches accounts on that rejection; Python's router-selected path excludes the retired generation's slots and serves the unchanged request from a sibling account or an API-key route, while a caller-pinned Python binding surfaces the rejection unchanged. Legacy singleton refresh is unchanged.

Router-selected account generations also rotate on quota exhaustion: a subscription-quota 429 records a `subscription_account`-scoped cooldown in the requesting owner's health table, honoring the provider-named reset window (`RateLimitError.retry_after_s`), and durably excludes only that generation's slots for the call. The compiler skips expired sign-ins and cooled accounts, so the next request selects a sibling account or an API-key route without re-contacting the exhausted window. One account's credential-source outage excludes only slots bound to that same account; bound and legacy-unbound slots are different sources. A verified provider success clears only its own account fact. Quota snapshots are recorded per account through `account_quota_cache_key` (`oauth_codex:<account_id>` for Codex, `subscription:<provider>:<account_id>` for a plan key), never a provider-wide key that would conflate linked accounts; the compiler ranks fresher accounts above nearly-spent ones and skips an account whose window is fully spent with a future reset, while stale or rolled projections are ignored. A plan key's account identity is deterministic from its credential, so legacy connected plans project one account without a row. Provider usage readers return one reading per account and publish the same secret-free snapshot routing consumes; one key's 401/403/shape drift stays an explicit unavailable entry beside its siblings. Specs: the owning crate's test suite.

### Account attribution evidence boundary

**Problem.** The current default, linked account inventory, and quota observations
cannot identify the account that served a historical Turn. Route credential IDs
identify a routing credential, not an OAuth account. **Decision.** Do not add an
account attribution label to Turn detail from these fields. `AccountBinding`
retains the exact owner/tenant-scoped opaque account ID and secret generation
privately; production native credential resolution preserves that binding across
rename/default changes and refuses a removed generation. Returning headers from
that resolver proves credential preparation, not HTTP send or provider return.
The native route result pairs execution with issued route metadata; Python
`usage._dispatch` records slot/route ancestry, not resolved account identity.
Neither is a joined actual-use account receipt. An absent binding remains
unknown, including legacy history. Failed caller-pinned dispatch is terminal,
not permission to substitute the current default or another provider;
router-selected rotation stays inside the same scoped grant's authorized
generations and is stamped per dispatch attempt, never resolved from the
current default at render time.

the owning crate's test suite is an executable boundary proof:
two independently issued routes have identical route semantics/digests while
the production resolver returns different synthetic A/B credentials, and an
already-issued A remains A after selecting B. It covers rename, removal,
missing default, owner refusal, cancellation, terminal failures and legacy
metadata absence without a provider call. No headers or account subject enter
public route metadata. This proves the existing route evidence is insufficient;
it does **not** claim an observed HTTP request or actual upstream account use.

**Alternatives rejected.** Looking up the current default/alias at render time
rewrites history; quota availability is not execution evidence; persisting the
selection or a credential callback alone as “actually used” mislabels a pre-send
boundary. A future attribution field must join the exact owner-scoped binding
to the observed execution attempt and outcome, keep missing/failed/unknown
evidence explicit, and disclose only a safe alias rather than credential or
personal identity data. This proof adds no receipt, scope, account picker,
transport behavior, or runtime helper.

## Codex subscription recovery

The existing bounded catalog worker doubles stable-poll intervals up to one hour, but wakes at least five minutes before a stored Codex access token's expiry. A near-expiry idle poll uses the same cross-process OAuth singleflight refresh as requests, even when the model catalog is still fresh; transient catalog/provisioning errors retry within 15 minutes. An explicitly revoked or absent refresh token is never replayed and cannot be renewed without the user's authorization. An explicit logout stops the catalog worker and forgets staged rows only after credential deletion succeeds. Last-admitted catalog rows remain available during transient network/auth outages, whereas freshly fetched rows are not published until model-routing admission succeeds. The repair cannot override deliberately disabled provider access or an explicit capability/credential restriction; see `docs/MODEL_REGISTRATION.md`. Browser/code login commits share the refresh/logout transaction boundary, so an old refresh cannot overwrite a completed new login. Failed refresh fallback re-reads current credentials and current time; expiry crossed during a wait, logout, and replacement login never return the pre-refresh bearer. Problem: slow network operations outlive credential snapshots. Decision: reuse the existing transaction lock and revalidate fallback authority; alternatives rejected: a second credential store, recursively locking generic `save_token`, or trusting stale expiry. Specs: `test_oauth_token_store` login/refresh and expiry-boundary regressions.

## Coding-plan subscriptions

**Multi-account plans.** Every plan-key template is a multi-account subscription. Settings → 订阅登录 → a plan opens its account inventory: Add account verifies the pasted key, then the same card lists each key as an independent account with its own alias, default selection, provider meters and Remove/Replace-key actions. Routing ranks the default first, rotates to a sibling on quota exhaustion or rejection, and removes the provider only when its last account is removed. The card's model count is the confirmed Offering count, identical to the Provider badge.

**Problem.** One plan key was the subscription, so a second paid key required a second Provider and the two views disagreed on identity, roster and disconnect. **Decision.** The routing credential is the plan-key account, linked to the private account row by `credential_id`; Settings and routing read one projection. **Alternatives rejected.** One Provider per key duplicates the roster and splits the card identity; a second key store splits credential authority; frontend-only aliases cannot drive the default or status; forcing Claude/Kimi OAuth into account generations would require a second per-account refresh authority, so those two cards remain single-account until that owner exists.

Settings → 订阅登录 also connects coding plans. Mechanisms and terms were
checked against each vendor's official documentation on 2026-11-06; the
OpenCode Go and Bailian Token Plan facts were checked on 2026-11-24.

**Kimi Code membership connection.** Settings uses the shared plan-key account
inventory for new Kimi Code connections, following the
[Kimi Code membership guide](https://www.kimi.com/en/help/kimi-code/membership-guide#api-access).
Existing sealed OAuth credentials still have status and sign-out controls. The
native engine sends the saved device identity and identifies itself as Tofu when
using those credentials. [Kimi Code OAuth identity](../IDENTITY.md#kimi-code-sign-in)

The account inventory can rename, choose the default, and remove Kimi Code plan
keys through the shared revisioned account command. Removing the last key retires
its plan connection and grants while keeping the catalog model and other accounts.
The storage authority deletes retired secret generations that have no remaining
reference after the account change commits.

The Kimi tile reads primary account readiness from the subscription directory
when Settings opens. Account edits update it through the existing inventory
refresh, which takes precedence over a directory response at the same or an
older revision. Retained OAuth sessions keep their own status and sign-out
control.

Native Settings enrollment accepts the first Kimi Code console key as
`provider=kimi`, `method=api_key` through the account command API. It
uses the maintained Kimi Code membership endpoint and confirms the exact
`k3.1-pro` wire via an authenticated catalogue read with Tofu identity.
The standard Model registration check admits its Moonshot Model from the
maintained creator recipe, release, pricing, context and reasoning evidence.
The membership Offering retains the plan's 262,144-token context limit.
The owner/tenant routing CAS publishes the Model, ProviderAccess, credential
and Settings account together, retaining the encrypted key in the routing
vault. Adding a second key and rotating a known account require that same
maintained membership supply, verify the new key, and leave its roster intact.
Rotation preserves account identity and grants while retiring the previous
encrypted generation after the commit. Other plan rosters require separate
admission evidence.

**Plan-key templates.** A template of category `subscription` is a vendor's own
plan-bound coding endpoint reached with a plan API key
([recipes](../PROVIDER_TEMPLATE_RECIPES.md#coding-plan-subscriptions)). Settings →
订阅登录 renders one card per such template (`subscription-plans.ts`): key-console
and plan-details links, a password input, then status and Disconnect. Connect
compiles the template and stages it with the key through the same Provider add
command as the 服务商 picker, which lists these templates under 订阅套餐;
Disconnect is the ordinary Provider removal. The browser keeps no plan list or
credential. A card's "N 个模型" badge and the 服务商 provider badge both count
identified Models (`identity_state: confirmed`), never unresolved pending wire
ids, so the two views cannot disagree (OpenCode Go previously read 37 vs 27).

| Plan | Template | Terms for a tool such as Tofu |
|---|---|---|
| Kimi Code (console key) | `kimi_code` | third-party tools allowed; the client identity must stay honest |
| Alibaba Bailian Coding Plan | `bailian_coding_plan` | interactive use inside coding tools only: no automation scripts, application backends or non-interactive batches; inputs and outputs may be used to improve models |
| Alibaba Bailian Token Plan | `bailian_token_plan` | AI coding tools and OpenClaw-type agents only: no workflow/automation platforms, API test tools or custom application backends; out-of-scope use may suspend the subscription or ban the key |
| Tencent Cloud Coding Plan | `tencent_coding_plan` | interactive use inside coding tools only, same exclusions |
| Volcengine Ark Coding Plan | `ark_coding_plan` | personal development; plan quota applies only inside AI coding tools, not to API calls |
| MiniMax M Plan | `minimax_mplan` | any OpenAI- or Anthropic-compatible tool; interactive personal use |
| OpenCode Go | `opencode_go` | coding-agent traffic; identify the client and send a stable `x-opencode-session`; traffic is monitored for abuse that degrades other users |
| Open Design | `opendesign` | external agents (Claude Code, Codex, OpenCode, Hermes and others) are supported; API and the OpenDesign app share the plan's Coding Plan credits and windows |
| Command Code | `command_code` | Provider API for external clients; GOAT and above meter API calls against plan credits, while the Go allowance never pays an API request; subscriptions are sold only through commandcode.ai |

Token Plan is a separate product from Coding Plan and pay-as-you-go Qwen, with
its own `token-plan.cn-beijing.maas.aliyuncs.com` endpoint, plan key and
Credit-based monthly quota (personal Lite/Essential/Standard/Pro and team
seats). Its roster seeds the text/vision models both tiers document; the
Connect-time authenticated `/models` probe narrows that seed to the account and
adds tier-specific models (`qwen4-max-preview` on personal, `qwen3.6-plus` on
team). The `auto` router, image, speech and realtime models are not chat
offerings.

Never make Bailian, Tencent or Ark models the default for background jobs such
as titles, translation or evaluations. Plan Offerings carry no price tier, so
the `cheap` pools that auto titles and language correction request skip them.
Tofu has no interactive-only Offering policy yet, though: unpinned background
dispatch is otherwise pool-wide (a capability request with no matching slot
falls back to any text slot, and owner-wide auxiliary summaries consider every
enabled text Offering), so a connected plan can still be selected for such work.

OpenCode Go serves every paid Go text model through its OpenAI-compatible
Chat Completions endpoint, so Tofu authors one face and lets Go translate to
each model's native API. The `opencode_go` template declares
`cache_affinity_opencode_session`; the common prompt-cache lineage key rides
`x-opencode-session`. Go requires that stable session id for routing and
prompt-cache reuse, and rejects a generation request without it, so cell probes
mint a fresh one-request session. The template's roster omits free-tier models,
which OpenCode serves only inside OpenCode (other harnesses receive HTTP 403).
DeepSeek V4.1 Flash/V4 Pro and LongCat 2.5 need the workspace region set to
Global, and Muse Spark contributor models need the workspace's
training-permission setting. All 28 roster models now have official Model
facts; Qwen4-Max, Muse Spark 1.2, MiniMax M3.1 Flash, Hy3 and Hy4 Preview were
registered on 2026-11-24 and MiniMax M4 on 2026-12-09, so every plan Deployment
admits as `ready`.

**Open Design.** Facts were checked on 2026-11-26. `opendesign` is OpenDesign
Cloud's OpenAI-compatible link
endpoint `https://amr-link.open-design.ai/v1`; the key is created at
`https://open-design.ai/cloud/api-keys`, and API calls share the workspace's
Coding Plan credits with the app. The cold-start roster is the Coding Plan
models a paid workspace lists; the authenticated `/v1/models` listing settles
membership, and Top Models stay out because a Go workspace cannot use them.
DeepSeek V4.1 Flash Eco is the same model's slower serving tier and rides the
V4.1 Flash recipe's `request_ids`. The plan key cannot read the wallet
percentage: `/v1/usage` on the link host answers 404, while
`GET https://amr-api.open-design.ai/api/v1/wallet/balance` requires the
signed-in console control key. The account row therefore states
`account_credential_required`.

**Command Code.** `command_code` is Command Code's Provider API at
`https://api.commandcode.ai/provider/v1` (OpenAI Chat Completions, OpenAI
Responses and Anthropic Messages). The same key authenticates the CLI and the
API. Its `/provider/v1/models` listing is public and states each model's
`supported_endpoints`; discovery projects those into `api_faces`, so a
decision-only `/v1/systemone` row is not chat supply. Because a public listing
proves reachability rather than key possession, plan Connect also calls
`GET /alpha/whoami?limits=1` with the pasted key before staging a credential.
The static fallback seeds the public listing's models whose exact identity has
maintained Model facts; the authenticated listing supplies the rest. GOAT and
above meter API calls against included credits; the $1 Go plan's allowance
never pays an API request.

**MiniMax.** The pay-as-you-go `minimax` template and the `minimax_mplan`
subscription template were re-checked on 2026-12-09. MiniMax M4 (released
2026-12-03) is the current flagship: 1,000,000-token context, text and image
input (OpenCode's M4 metadata lists no video input, unlike M3 and M3.1 Flash),
thinking always on with `reasoning_effort` `low`–`max` (default `max`),
and a list price of $0.80 input / $3.10 output / $0.05 cached-input per million
tokens ([pricing](https://platform.minimax.io/docs/pricing/overview),
[thinking controls](https://platform.minimax.io/docs/api-reference/text-openai-api)).
It is registered once in `static/provider_templates/minimax.json`, in the M
Plan roster that every tier includes, in
`lib/model_info/model_inference_defaults.json` and in the pricing table;
MiniMax M3.1 Flash stays the cheap tier. The same
refresh moved the relay rosters: `opencode_go` admits `minimax-m4` (1M context,
262144 output, text and image input only) and `command_code` admits
`minimax/minimax-m4`; `sambanova` now lists MiniMax-M3.1-Flash. The plan also
covers H3 Image and speech models, which stay unregistered because the media
catalog maintains OpenAI and Google facts only.

**Subscription value comparison.** Settings → 订阅登录 leads with a
subscription-level ranking. Effective unit cost = monthly price (per connected
account) ÷ tokens actually used in the local record over the plan's 30-day
billing period; the dollar amount stays the existing public-API-price
equivalent, never provider billing. Quota utilization is the provider's own
meter for the tightest account in its longest window. Prices live in
`packages/tofu-oauth/`, which admits only an unambiguous official
list price (Bailian Pro ¥200/month). A plan that publishes several tiers
(OpenCode Go, Tencent) is `ambiguous`; a plan with no published price is
`unknown`; a published price with no connected account is
`account_not_connected`. Those rows stay visible with the missing input named
and never enter the ranking. CNY prices use the shared display exchange rate
(`lib.pricing`) and the rate travels with the projection; a missing rate is
explicit rather than guessed. Multi-account subscriptions sum their local
usage and use the tightest account's quota; the per-account rows remain under
a disclosure. Specs: the owning crate's test suite,
`frontend/src/features/settings/subscription-usage.test.ts` and
the owning crate's test suite.

OpenCode publishes each Go plan's own meters at
`GET https://opencode.ai/inference/go/v1/usage` with the plan's API key as a
`Bearer` credential: `rolling` (5-hour), `weekly` and `monthly` each state
`status`, the used `percent` and `resetsAt`. packages/tofu-model-routing/src
reads them for the connected plan on a Settings open and
`GET /api/v4/oauth/usage/quotas` returns them as `planQuotas`; the plan card renders
these provider meters beside the local record. A missing key (401), an
uncovered key (403), an unreachable endpoint or a drifted body stays an
explicit `unavailable` reason — never a zero or a local estimate. Specs:
the owning crate's test suite.

Not integrated: Zhipu's GLM Coding Plan, whose terms name the permitted tools
(Tofu is not one; outside them the plan quota does not apply and the account
balance is charged); Qwen OAuth (free tier discontinued 2026-04-15) and iFlow
(closed 2026-04-17); Baidu Qianfan's Coding Plan (model updates stopped; Baidu
points to its Token Plan); CodeBuddy, Trae and Lingma (closed backends without a
third-party API); web-chat reversers (cookie scraping, against vendor terms).

Owner steps:

- Kimi Code uses Settings → 订阅登录 → Kimi Code → 套餐 Key → 添加账号.
- Bailian Token Plan or Coding Plan, Tencent, Ark, MiniMax, and OpenCode Go:
  open the card's 获取 Key link and create the plan key; paste it into the card
  and press 连接; pick a plan model in the composer for interactive work.

Open Design and Command Code use the same Connect flow: the card's 获取 Key
link opens the OpenDesign Cloud API-key page or Command Code's API-keys page;
paste the plan key and press 连接. Command Code's facts were checked on
2026-11-26.

The Kimi card and revisioned key submission are covered by
`frontend/src/features/settings/kimi-code-login.test.ts`. Native refresh and
inference identity are covered by the loopback test in
`packages/tofu-core-rs/tests/engine_phase4_full_runtime.rs`.

## Failure semantics
- Missing/invalid credentials: `401`.
- Authenticated principal without required scope: `403`.
- Unknown owner-scoped provider: `404`, without revealing another owner's row.
- Invalid provider input or rejected egress: `400`.
- Insufficient wallet reservation: `402`.
- Rate-limit rejection: `429` with the published limit headers.
- Upstream/provider failure: typed dependency error; secrets never enter the
  response or normal logs.
- Codex reset-credit detection failure: cached state is stale or `unknown`;
  never manufacture `available_count: 0` and never block OAuth status reads.

## Invariants

- Authentication is resolved once at middleware; authorization defaults deny.
- Owner and tenant are explicit at every repository call.
- Credential IDs never substitute for ownership identity.
- Secrets are encrypted at rest and redacted at every public projection.
- Caller-controlled egress has one use-time SSRF guard.
- Cost math has one engine; ledger append and wallet update are atomic.
- Reservation and settlement are idempotent and crash-recoverable.
- Rate limiting is shared-store capable; process-local counters are not an authority for multi-worker deployments. The memory backend keys dynamic paths by route template, retains only launch-probed finite LRU buckets, API-key token pairs, and exact timestamps, and cleans each bucket against its own window; capacity eviction preserves fail-open availability. Sidecar events carry exact expiries and prune an age-indexed bounded batch on every check, including across one-shot identities.
- Routes only parse/project; storage and business decisions live below them.
- Quota reset timestamps never imply an earned reset credit.
- Earned reset checks and prompt histories are owner/account scoped and bounded.
- Detection may be automatic; one-time entitlement consumption never is.

## Change routing

| Change | Start here | Required neighbors |
|---|---|---|
| Principal/scope semantics | `packages/tofu-front-rs/host/`, auth middleware | `contracts/identity_v1.yaml`, API contract |
| API-key lifecycle | `packages/tofu-front-rs/host/` | Sidecar identity operations, redaction tests |
| Model-routing entity/policy | `packages/tofu-model-routing/` | v2 contract, Sidecar operation, API and migration tests |
| New provider network call | packages/tofu-core-utils/src | use-time guard tests and failure redaction |
| OAuth wire behavior / Codex earned-reset signal | focused `packages/tofu-oauth/` module, `codex_usage` | `outbound`, provider integration tests, OAuth status projection, logout lifecycle, typed notification tests |
| Subscription account lifecycle | `packages/tofu-oauth/`, `accounts`, `plan_accounts` | `contracts/oauth_accounts_v1.schema.json`, compiler/dispatch quota ranking, account API and Settings browser tests |
| Unified OAuth/Codex execution, 401 refresh, quota failover & billing split | `packages/tofu-core-rs/src/engine/provider_wire.rs`, `packages/tofu-core-rs/src/engine/oauth.rs`, `packages/tofu-core-rs/src/engine/provider_routing.rs` | `packages/tofu-core-rs/src/wire.rs`, `packages/tofu-core-rs/src/stream/responses.rs`, `packages/tofu-oauth/src/cloaking.rs`, `packages/tofu-oauth/src/token_store.rs`, `packages/tofu-core-utils/src/turn_projection.rs`, `packages/tofu-core-rs/tests/oauth_codex_excellence.rs` |
| Daily key health/admission | lib/key_stats/ | dispatcher picker and optional-work policy tests, key-stats persistence specs |
| Model rate / wallet/ledger mutation | packages/tofu-core-utils/src/pricing/, `packages/tofu-business-domains/` | packages/tofu-core-utils/src/cost_engine.rs tests, billing settlement, idempotency, rollback, janitor tests |
| Rate policy | packages/tofu-core-utils/src | shared store and response headers |

## Test map

> Historical Python verification command (retired 2026-12-04).
> Use the owning crate's `cargo test` command from `PACKAGE_MAP.md`.

Use `rg --files tests | rg '(identity|api_key|model_routing|oauth|billing|cost|rate_limit)'`
to locate renamed focused suites before broadening the gate.

## Native resolved request cost

Problem: native execution lacks the canonical per-component fee arithmetic. Decision: tofu_runtime::pricing consumes normalized counters, their existing cache split and one resolved price bound to the exact total prompt count. It preserves packages/tofu-core-utils/src/cost_engine.rs operation order and ties-to-even rounding for display and 9-digit USD billing components, thinking-only output and CNY conversion. Invalid prices, nonfinite results, invalid splits and stale prompt bindings refuse before a quote. It owns no wallet, prices, currency refresh, tier lookup or source/peak metadata; those remain the explicit existing owner-resolved snapshot. Zero usage returns no quote. Alternatives rejected: another model price table drifts; reselecting tiers per component changes the bill; ordinary Rust round differs from Python at half ties; quoting nonfinite values hides missing price evidence. The current Python oracle captures 1,710 synthetic resolved cases, including full cache, mixed vendor keys, CNY, free prices, wide counters and half ties. CI checks the unchanged Python bodies against the retained fixture before Rust parity. This native kernel is not yet selected by the production fee/wallet path; route-owned price binding and full entry migration remain required before a default cutover.

Raw pricing usage now enters pricing_usage::normalize as a borrowed Value. The generated packages/tofu-core-utils/src/cost_engine.rs aliases preserve first-truthy selection, zero-string nested fallback, null versus present cache fields, mixed native residual input and integer coercion. Python int/Unicode-derived read-only tables preserve supported decimal text and whitespace without depending on Rust Unicode versions. Selected malformed, negative, wide or unsupported counters refuse; they never become a free quote. This explicit native refusal is stricter than legacy display-only zero substitution. Normalization is not a complete financial observation: usage.rs and the existing shared account retain unknown-usage settlement authority. Alternatives: key-presence alone mistakes null for residual semantics; treating zero strings as absent changes alias ordering; copying the JSON or calling Python per request adds context-sized work; inferring finance from display counters refunds unknown dispatched usage. The same oracle now checks raw normalization, cache split and rounded fee components, plus all generated decimal/space entries.

Native pricing_tiers::Card borrows one owner-supplied normalized card, validates finite rates/FX/multiplier and stable inclusive threshold order once, then selects one tier from actual totalInputTokens with a binary search. Equal thresholds retain first-match semantics; above the final threshold uses the final entry. Quote retains a borrowed tier reference, scalar resolved rates and the existing Cost. Explicit already-resolved peak policy scales input/output once; all cache components inherit that same selection. The Python normalizer/selector plus full compute_cost oracle checks 168 flat/tiered, boundary, duplicate, peak and currency cases. Alternatives: estimating from uncached input chooses the wrong tier; sorting/copying every quote adds repeated work; independent component selection changes invoices; adopting another provider table splits price authority. Card compilation and clock/date/route authorization remain existing host owners; no production settlement/wallet/default switch follows from this kernel alone.

Native billing_credits::convert consumes canonical nine-decimal USD components and an explicit resolved nonnegative margin. It rounds input/output/cache-read/ cache-write individually with ties-to-even, sums integer micro-credits and truncates base*margin before checked total addition. The micro-per-USD constant is generated from packages/tofu-business-domains/src/billing, preserving existing wallet units. The unchanged Python conversion/margin bodies provide 8,565 supported comparisons, including half ties and the sub-cent 450-micro case; the same tests cover raw usage through native cost into credits. Invalid money/margins and component, sum, margin or total overflow refuse, never wrap or saturate. Alternatives: converting the four-decimal display total loses fees; summing USD first changes component rounding; resolving margin globally hides ownership; updating wallet units without migration corrupts balances. This pure adapter neither claims complete usage nor writes wallets/ledgers. Production settlement binding and default entry remain pending.

## Native priced settlement transport

Problem: native fee arithmetic could not reach the application model/round settlement ports. Decision: explicit model_control.pricing permits one bounded ModelPricing snapshot only in the existing settle ACK, after the owned tree account settles actual usage. The caller supplies the authorized resolver; its frozen numeric shape derives from the stdio contract. Known usage is required; unknown usage skips preparation and stays incomplete. Rust independently checks known usage and exact prompt binding, computes canonical components/credits, and attaches one boxed cost to the existing StreamResult/round_settled evidence. Known zero usage carries null amounts and zero credits; missing evidence never becomes a zero bill. NativeContextPolicy forwards its owned consumer declaration and exact settlement. SDK requires accepts_native_cost and native CLI requires round control before any model reservation. Resolver/quote/consumer faults preserve paid usage, join existing callbacks and fail without provider replay. Alternatives: a separate price RPC adds a round trip; pricing before budget settlement can strand financial leases; trusting provider cost fields grants invoice authority; a new fee ledger duplicates durability. Six pinned-process cases cover exact fees, unpriced defaults, prompt mismatch, delivery fault, unknown and known-zero usage. All use one HTTP request and reserve/dispatch/settle exactly once. The consumer still owns durable publication; this port does not debit wallets or select a production default resolver/entry.

NativeRoutePricing supplies the production resolver for an explicit priced native route. Problem: global model/provider lookup ignored the owned offering price, so configured custom models could fail settlement or use an unrelated same-name rate. Decision: compile_native_route carries the selected offering’s actual_pricing in its detached owner/tenant/revision-bound metadata; NativeModelAccountPolicy.bind_pricing freezes that snapshot beside existing credential scopes and clears callbacks after the joined run. The default resolver prefers that flat per-million USD/CNY declaration through lib.pricing.declared_pricing. Explicit absolute cache rates convert to the existing multipliers; free rates stay zero, while positive cache rates over zero base input refuse at binding before paid I/O. An absent offering price retains lookup_pricing’s logical-model/provider tier/peak policy; explicitly supplied owner-aware lookup ports keep their existing contract. Actual settled input, exchange-rate authority and resolved margin remain unchanged. Owner/tenant mismatch and missing real price evidence refuse; display-only estimates never become invoices. Alternatives rejected: global/wire-alias prices cannot distinguish owned offerings; rereading mutable task/catalog state after dispatch changes the bill; a new price registry duplicates authority. Conflicting global prices, independent owners, detached snapshots and the installed native settlement exercise exact prices and credits. The full production HTTP test also covers completed-Turn durability across service SIGKILL/restart and pre-provider refusal of an unrepresentable price; it uses a synthetic provider and does not qualify active-task recovery or a two-hour real-model run.

NativeTaskCostPolicy wraps the existing round port and binds issued logical model/ provider metadata. It validates known native amounts/credits, freezes the current settlement digest, and appends one record to existing task.apiRounds before joined consumer delivery. Callback failure retains that paid projection; identical retries repeat delivery only, changed/older candidates refuse, and pending cost debt blocks later admission. No second receipt history or financial account is created. Existing usage accumulation and frozen-cost aggregation populate task fields; the private native projection marker makes live/Turn terminal folds use those exact costs instead of looking up later prices. The ordinary terminal writer persists the authoritative Turn, retaining apiRounds/nativePrice/ nativeCredits through its existing sanitizer. SQLite scratch authority tests exercise real pinned native model/tool/model execution in sync/streaming modes and read back exact credits/aggregate from Turn. Alternatives: repricing changes history after table updates; recording after callbacks loses paid evidence on errors; another cost store splits durability; retry append double-counts bills.
The shared child-round stamper observes the same frozen-cost marker before any
Python price lookup. **Problem:** the final fold respected native snapshots while
the earlier stamper could fill an unpriced native row from today's catalog.
**Decision:** preserve absent, null and empty native costs exactly; ordinary
Python requests retain their request-bound pricing policy. **Alternative
rejected:** filling the gap with a current price invents a historical quote and
can change subsequent native aggregation. Verify
the owning crate's test suite and native cost projection.

### Native credits into existing wallet settlement

Problem: Python terminal repricing changes settled Rust fees, and root-only quotes omit child consumption. Decision: native_task_cost folds original per-round integer components/margin into the unchanged atomic wallet settlement. Missing account, unknown/uncovered usage, invalid/duplicate rows and signed overflow refuse; known unsent zero consumption can release its hold. Pricing is marked before dispatch. transfer_native_child_fees admits same-model descendants; tree journals require checkpoint_tree_usage; ordinary Continue validates the owned source invoice. It validates captured attachment ancestry and settled actor usage before terminal ACK. Original quotes retain taskId/billableTaskId/sourceRound; immutable grants hash each row. Foreign, altered or duplicate rows refuse; detached retries verify without appending. Recovered actor completion preserves each historical `billableTaskId` instead of retagging the entire result to the new root. Problem: a child can contain several executor generations; selecting retry rows only by the current child ID loses its historical rows and replacing their payer assigns old debt to new work. Decision: the existing grant binds both the original child rows and their exact transferred producer/source-round/payer identities. An inherited prefix requires an acknowledged shared-account rebind with exactly matching original token consumption. Missing payer identity, changed prefixes and failed frontier ACKs refuse before parent projection. All rows cover cumulative consumption; only rows whose witnessed payer is the current root enter its wallet capsule. Alternatives rejected: omitting historical rows breaks full token coverage; retagging them charges prior work again; trusting a prefix without account rebinding creates an unproved billing exclusion. These witnesses remain local to the existing root lifetime and add no durable record or worker. They do not authorize actor execution: atomic native actor takeover and durable restoration of mixed-origin actor fees must still be connected before automatic Goal recovery. Verify `test_recovered_actor_fee_transfer` for multiple generations and altered proofs, and `test_recovered_actor_fee_wallet` for original/successor settlement and lost ACKs on SQLite, native daemon and embedded authorities. For 2/32/256 original-plus-fresh rounds, a seven-sample local measurement recorded median host transfer times of 252/2,177/16,359 µs and newly allocated immutable grant retention of 4,005/11,473/69,409 bytes. These cover fee validation/copying and both row-hash indexes; they exclude model execution, native handoff, storage and parent result serialization. Grant lifetime remains the root lifetime. Account locking precedes shared content locking and performs no I/O. Actor completion never certifies tree quiescence. Descendants transfer to the owned root with executor/source ordinal intact; intermediates acquire no wallet/Turn/recovery authority. No pool, ledger or wallet schema is added. Edges detach with actors; dictionary capacity/grants last with the root (512 live edges: 13,056 bytes on Python 3.12). Tree restore validates root/tree coverage precedes retained witnesses; capsules include transferred fees. Bare Continue validates source owner/accepted lineage, exact quotes and all capsule components before increasing spent budget once. Same-executor recovery still funds its unsettled rows; only a preceding foreign-task prefix stays paid elsewhere. Wallet retries/recovery consume the same capsule without replay. Alternatives: repricing loses paid rates; separate child wallets split ownership; ignored child usage undercharges. Tests: test_native_child_fee_transfer, test_native_task_cost, test_relay_billing_gate, test_native_priced_child_wallet_transfer and native_cost cases in test_native_task_terminal, test_native_priced_tree_checkpoint_handoff and test_native_invoice_prefix_restore. Default remains unqualified.
### Native terminal fee recovery

**Uncertain usage and terminal outcomes.** Problem: refusing an invoice for unknown native usage also prevented an already failed Turn from being persisted. Decision: `native_settlement.terminal_metadata` permits error, interruption and abort outcomes to retain `nativePricingRequired=true` and `usageComplete=false` without a settlement capsule. The ordinary task-result/Turn writer still owns terminal publication; the existing wallet recovery owner continues to refuse settlement or refund until exact native evidence is available. Successful outcomes, missing financial accounts, invalid known quotes and mutation of an already frozen invoice retain their original validation. Alternatives rejected: a zero invoice would refund uncertain debt; withholding the failure record keeps the conversation running after execution has stopped. Verify `test_native_terminal_projection` and `test_goal_native_source_sigkill`, including committed whole-set handoff with a lost response, no subsequent provider call or effect admission, one durable consumed receipt, and repeated wallet recovery. The genuine crash fixture's target remains an explicit port composition; automatic pending dispatch and recovery after another process loss remain fenced.

Problem: the reserve sweeper refunded a hold after process loss even when Rust fees were confirmed and terminal delivery had not acknowledged the wallet. Decision: reserve admission binds the opaque wallet subject explicitly. Native terminal projection freezes one closed-schema nativeBillingSettlement capsule before its outcome digest and the existing owned task-result CAS; metadata also marks native-required work before terminal. The capsule contains owner/task/wallet identity, original reservation, model and fixed integer component totals, not usage/history or a new ledger. NATIVE_BILLING_SETTLEMENT_SCHEMA in packages/tofu-business-domains/src/billing is its machine-readable shape authority. The existing sweeper maps wallet subject through tenant.user.get, reads the owned terminal result, validates the capsule and calls the unchanged idempotent wallet settlement. Missing native terminal evidence, changed identity/reservation, invalid amounts and uncertain reads retain the hold as an error. Legacy orphan handling remains at its existing owner. Live delivery and recovery use the same frozen model/amount/note with schema-ordered components despite storage JSON key reordering; later caller aliases or price changes cannot change the command. Terminal retries additionally fence usage, round fees, reservation and capsule mutations. Alternatives: TTL refund loses paid work; replaying execution repeats effects; a second financial database splits authority; parsing an opaque wallet ID as a numeric repository owner bypasses the identity mapping. Tests clear live task/account state and run a fresh interpreter over the actual SQLite authority after terminal metadata publication; normal and lost-ACK cases retain exactly one debit/release. Real native sync/streaming tests verify capsule publication through canonical persistence. This covers committed terminal fee handoff, not a kill before terminal CAS, in-flight model takeover, missing initial checkpoint evidence, no-reserve recovery scanning, or production-default cutover.
