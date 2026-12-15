# Codex account usage and earned resets

This guide owns the detailed reset-entitlement lifecycle referenced by the
[authentication/provider domain map](../modules/auth_providers_billing.md).

## Per-account request attribution from Tofu's local record

Settings' Codex account list may show, per account, requests handled, tokens,
cost where the local record priced the request, the covered time window, and a
last-used time only when the record carries one. These figures are **Tofu's
local record of the requests it dispatched**, never provider billing and never
a reconciliation of upstream usage.

`packages/tofu-oauth/` owns the projection. It reads the persisted
per-request `apiRounds` ledger through `conversation.turn_usage`; a round is in
scope only when its stored `subscriptionProvider` marker names the provider.
The marker and `accountId` are stamped at dispatch from the native engine route
binding (`packages/tofu-core-rs/src/engine/provider_routing.rs`,
`packages/tofu-core-rs/src/engine/provider_wire.rs`, and
`packages/tofu-core-rs/src/engine/cost.rs`), and forwarded to browser
projections via `BROWSER_API_ROUND_DISPATCH_FIELDS` in
`packages/tofu-core-utils/src/turn_projection.rs`. Responses carrying upstream
quota headers (`x-codex-*`, `anthropic-ratelimit-*`) also stamp live
`_subscription_quota` snapshots (`used_percent`, `remaining_percent`,
`observed_delta_percent`, `reset_at`) onto turn usage so the conversation footer
and dock display real per-account quota consumption alongside subscription
equivalent value without counting it as API cash spend. A round is attributed
to a configured account only when that stored id names one of the account ids
in the current inventory. Missing, malformed, removed or otherwise unresolved
accounts are counted as `unknown`; route names, model names, provider ids and
ordering never infer an account. Renaming keeps the opaque `oa_...` identity,
and removing an account moves only its own old rows to `unknown`.

Multi-account live quota reads (`packages/tofu-front-rs/host/src/routes/oauth_live_quota.rs`
and `packages/tofu-front-rs/host/src/routes/oauth_accounts/quota.rs`) key their
cache by `(owner_user_id, provider, account_key)` and fetch each linked OAuth
account independently in parallel rather than sharing a single provider-wide
cache slot. Codex model provisioning (`packages/tofu-front-rs/host/src/routes/oauth_flow.rs`)
reads real `context_window`, `display_name`, `default_reasoning_level`, and
`supported_reasoning_levels` directly from `config/oauth/codex_models_cache.json`
when present, preserving upstream capability metadata without invented values.

`GET /api/v4/oauth/accounts?provider=codex` returns this projection under
`usage` (with `status: unavailable` instead of counts when the local record
cannot be read). A scan that reaches the conversation repository's own bound
reports `truncated: true` rather than implying a complete history.

## Per-login usage across the subscription directory

`GET /api/v4/oauth/usage` (admin, owner-scoped, no parameters) projects the
same local record for every subscription login, not only Codex accounts:
`providers` aggregates every round carrying a `subscriptionProvider` marker
(whatever the marker names), and `plans` aggregates marker-less rounds whose
stored `providerId` names one of the owner's committed providers that compile
from a `subscription`-category template. Each bucket carries the same
requests/tokens/cost/priced-requests/first-last-used fields plus a UTC `days`
breakdown. The dollar figure is the public-price equivalent the cost engine
stamped on the round (`lib.cost.compute_cost`), never provider billing; an
unpriced round contributes tokens and requests but no cost. The contract is
`contracts/oauth_usage_v1.schema.json`; `scripts/` derives
the browser client. Storage or routing-authority failure degrades to
`status: unavailable`, never a failed page.

Provider-reported plan meters are their own read:
`GET /api/v4/oauth/usage/quotas` calls the vendor readers and returns
`planQuotas` with the whole-read `status` and `readAt`. It never joins the
local-record scan, so a slow or failed vendor call cannot delay the projection
above; the browser keeps one such read per Settings opening, shows the last
successful reading while it refreshes, and exposes a retry on failure.

Both local-record endpoints share one scan. A scan lists conversation metadata once and
hydrates only conversations whose `(rev, msg_count, updated_at)` witness
changed since the previous scan for the same owner and storage client — the
exact-invalidation pattern of `packages/tofu-turn-lifecycle/`. Retained
rows are compacted to the fields the summaries read; the cache is one
reconstructible slot, replaced wholesale per scan, and an injected repository
is its own cache identity. Receipt deduplication stays global across the scan,
so cloned conversations never double-count.

Settings' 订阅登录 page renders the projection (`subscription-usage.ts`): each
overview tile with records shows `≈$… · … tokens`, and each provider/plan
detail card shows the equivalent value, tokens, requests, a 14-day equivalent
USD bar chart, the coverage window and last-used time. Antigravity (ACP CLI)
and CatPaw rounds do not enter the `apiRounds` ledger and show no local block.

Codex exposes two different reset concepts and they must never be conflated:

- quota-window `resets_at` / `reset_at` means scheduled rolling-window
  rollover;
- `rate_limit_reset_credits.available_count` from the authenticated Codex
  account-usage response means the account owns an earned, manually redeemable
  reset credit.

packages/tofu-front-rs/host/src/routes/providers.rs projects coarse primary/secondary windows from model
responses AND from the WHAM `/usage` rate-limit body (recorded via
`record_codex_usage_snapshot`), so the settings card can show usage before any
model conversation. `packages/tofu-oauth/` separately reads structured
entitlement from `GET /backend-api/wham/usage`, optionally enriched by bounded
details.
Private `/wham/*` paths and parsing stay in that module with pinned fixtures;
the UI never scrapes Codex TUI strings.

The subscription-login card renders upstream `resets_at` Unix seconds beside
each window in browser-local date/time; missing timestamps are omitted, never
derived from `window_minutes` or confused with earned reset credits.

`GET /api/v4/oauth/status` is non-blocking. For an authenticated Codex account
its `reset_offer` projection has an explicit `state` of `available`, `none`, or
`unknown`, plus `available_count`, freshness, and a stable opaque
`notification_key` when available. Missing fields, HTTP failures, decoding
failures, and account-switch races are `unknown`, never zero. A stale read
starts one daemon refresh scoped by the authenticated `owner_user_id` and a
hash of the ChatGPT account ID; the request returns the last projection
immediately. The same status read also carries a `quota_refresh_due` hint and,
when the cached quota snapshot is stale or missing, kicks one singleflight
`/wham/usage` refresh so opening Settings populates the subscription-usage card
real-time without requiring a model turn first.

The mode-0600 owner/account store contains no token or raw account ID and has
no row-count admission/truncation. Passive observations use a 30-minute freshness
TTL and actual observation lifecycle; old unprotected none/unknown rows reclaim
after 24 hours on a refresh/command write, and expired positive observations
reclaim by their reported expiry. Unexpired positive/notification evidence and
pending redemption records remain until resolution or scoped logout. It bounds retry
after actual upstream failures. Independent identities start refresh threads on
demand without a process count quota; repeated requests for one identity reuse
its live claim through completion publication. Failed/partial startup releases
the claim without querying or publishing before activation succeeds. Refresh
and redemption share the exact opaque owner/account lock in
`packages/tofu-oauth/`. Network work holds its active file; one persistent
registry guard covers only inode creation/reclamation. Waiters release failed
nonblocking probes, so completed files can be unlinked without splitting a lock
between old/new inodes. Crash-orphan active files are reaped by a fresh kernel
lock probe, without an age lease. Forked children close inherited descriptors
and reset thread-lock pools. POSIX locking failures fail closed; platforms with
no fcntl retain the existing process-local behavior. All cooperating processes
must use this lock protocol; legacy stripe files are not unlinked by it.
Logout remains independent of upstream network waits.
Logout in `packages/tofu-oauth/` clears passive quota and the known
account projection only after credential deletion; absent identity never
broad-clears the cache.

There is no ownerless periodic server worker. The proactive notice performs one
lazy startup check and a 30-minute visible-page check. A stale read's bounded
daemon result returns on the owner-scoped `oauth/codex-reset` Push receipt, so a
healthy browser avoids a second status request. Subscribed browsers retain one
15-second lost-frame fallback; older browsers retain the 2.5-second retry, both
capped at six. Settings separately permits at most eight two-second re-polls.

A fresh positive offer appears persistently in Settings and once as a global
notification. Browser deduplication retains at most 16 opaque notification
keys, so reloads, tabs, and account switches do not turn one credit into
repeated noise. Tofu never redeems a reset automatically; consuming a one-time
entitlement requires the explicitly confirmed, idempotent command
`POST /api/v4/oauth/reset-offer/consume`, triggered from the "Reset now"
button on the fresh available card (a browser confirm dialog guards the click;
stale projections render no button). `consume_codex_usage_reset` re-reads the
credit details under the owner/account refresh lock, spends the
soonest-expiring available credit, and persists its `redeem_request_id` in
the cache BEFORE the upstream POST so a retry of an ambiguous outcome
(transport error or non-definitive status) reuses the same idempotency key
instead of risking a second spend. Pending evidence survives count churn and
observation expiry until explicit resolution/scoped logout; the existing request
ID reuse rule still applies only to the same credit within its 24-hour window. Definitive outcomes — success
(`code=reset`), no-spend codes (`nothing_to_reset`/`already_redeemed`), and
4xx rejections — clear the record. Every attempt ends with a forced refresh
plus owner-scoped push so the card reconciles immediately, and the response
carries that fresh `reset_offer` projection. Failure codes map to HTTP
401 (`not_authenticated`), 409 (`account_changed`, `none_available`,
`nothing_to_reset`, `already_redeemed`), and 502 (`unresolved`,
`upstream_unavailable`, `upstream_rejected`); `unresolved` means the credit
may have been spent and the refreshed projection is the reconciliation.
