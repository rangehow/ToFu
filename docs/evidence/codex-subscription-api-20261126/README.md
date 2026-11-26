# Codex subscription and "equivalent API": what actually exists

Checked 2026-11-26 against OpenAI's official documentation and against the
stored Codex OAuth credential of the running personal installation. The
question was whether a Codex subscription includes an equivalent amount of API
that Tofu can help a user redeem, or whether the same credential can be used
directly.

## Answer

There is no API credit to redeem. A ChatGPT/Codex plan includes a **Codex usage
allowance**, not an OpenAI Platform API balance or API key. The subscription
credential **can** be used directly, but only against the ChatGPT Codex
backend; it is not accepted by `api.openai.com`. Tofu already implements that
direct path as the managed `oauth_codex` provider, so no separate redemption
step is needed.

The three candidate mechanisms resolve as follows:

| Candidate | Verdict | Evidence |
|---|---|---|
| Documented API credit included with the subscription, redeemable into a Platform key/balance | **No** | Pricing page: "API-key billing: API-key sessions use separate API pricing, not your ChatGPT allowance." Credits help page: "These credits are not API credits." The pricing table lists "API Key" as its own plan, billed at API rates. |
| Codex CLI/ChatGPT token quota only | **Partly** | The plan's allowance is consumed by Codex/ChatGPT Work usage (5-hour/weekly windows, optional purchased credits). It is not an API balance. |
| Same OAuth credential can directly call the model endpoint | **Yes, for the Codex backend only** | `POST https://chatgpt.com/backend-api/codex/responses` returned `200` and a streamed `OK`; the same bearer against `GET https://api.openai.com/v1/models` returned `403 missing api.model.read`, and against `POST https://api.openai.com/v1/responses` returned `401 missing api.responses.write`. |

## Official documentation

- <https://learn.chatgpt.com/docs/pricing.md>
  - "**API-key billing:** API-key sessions use separate [API
    pricing](https://developers.openai.com/api/docs/pricing), not your ChatGPT
    allowance. API prices don't estimate included tasks."
  - The plan list has separate `Free`, `Go`, `Plus`, `Pro`, `Business`,
    `Enterprise & Edu`, and `API Key` entries; the API Key entry says "Pay for
    Codex usage based on API pricing."
- <https://help.openai.com/en/articles/12642688>
  - "These credits are not API credits." (The page describes usage credits
    that extend ChatGPT Work/Codex after plan limits.)
  - "Your usage-credit balance is separate from your ChatGPT wallet balance."
- <https://developers.openai.com/codex/auth.md>
  - "Codex supports two ways for a person to sign in when using OpenAI models:
    Sign in with ChatGPT for subscription access; Sign in with an API key for
    usage-based access."
- <https://learn.chatgpt.com/docs/enterprise/access-tokens.md>
  - "Codex access tokens are currently supported for ChatGPT Business and
    Enterprise workspaces."
  - "For general OpenAI API calls, continue to use Platform API keys."
  - Access tokens authenticate Codex CLI/app-server automation; they are not
    Platform API keys and do not create API credit.
- <https://learn.chatgpt.com/docs/sign-in-with-chatgpt.md>
  - "Some apps also let you use your ChatGPT plan for eligible AI requests. It
    uses your Codex / ChatGPT work usage included in your plan."
  - "App usage counts toward your existing plan limits. Connecting an app does
    not add a new allowance."
- <https://learn.chatgpt.com/docs/non-interactive-mode.md>
  - "API keys are the right default for automation because they are simpler to
    provision and rotate. Use this path only if you specifically need to run as
    your Codex account." (the ChatGPT-managed CI/CD path)

## Live probes

Credential: Tofu's stored personal `codex` OAuth token (ChatGPT Pro), loaded
through `lib.oauth.outbound.resolve_oauth_request('codex', {}, None)`. The
probe printed no access/refresh token; the account is identified here only by
its existing SHA-256 fingerprint
`7230bcd5c1890199615abe9fe62b98d0ae44eaf4427370aef0aad2e69f2318ef`.

| Method and URL | Auth | Status | Observed response |
|---|---|---|---|
| `GET https://chatgpt.com/backend-api/codex/models?client_version=0.171.0` | OAuth bearer + `chatgpt-account-id` + `originator: codex-tui` | `200` | 12 models: `gpt-6.2-sol`, `gpt-6.2-astra`, `gpt-6.1-terra`, `gpt-reserve`, `gpt-6.1-sol`, `gpt-6-astra`, `gpt-6-sol`, `gpt-6-luna`, `gpt-5.6-sol`, `gpt-5.6-terra`, `gpt-5.6-luna`, `codex-auto-review` |
| `GET https://chatgpt.com/backend-api/wham/usage` | same headers | `200` | `plan_type: "pro"`; `rate_limit.primary_window.used_percent: 3`, `limit_window_seconds: 604800`, `reset_at: 1796277452`; `rate_limit_reset_credits.available_count: 1`; `credits.has_credits: false`, `credits.balance: "0"` |
| `POST https://chatgpt.com/backend-api/codex/responses` with `{"model":"gpt-6-luna","input":"Reply with OK","stream":true,"store":false,"max_output_tokens":32}` | same headers + JSON | `200` | SSE `event: response.created` … `event: response.output_text.delta` with `"delta":"OK"` |
| `GET https://api.openai.com/v1/models` | `Authorization: Bearer <same OAuth token>` | `403` | `{"error":"You have insufficient permissions for this operation. Missing scopes: api.model.read. …"}` |
| `POST https://api.openai.com/v1/responses` with `{"model":"gpt-6-luna","input":"Reply OK"}` | same bearer | `401` | `{"error":{"message":"You have insufficient permissions for this operation. Missing scopes: api.responses.write. …"}}` |

Unauthenticated shape checks (no credential):

- `GET https://chatgpt.com/backend-api/wham/usage` → `401 {"detail":"Unauthorized"}`
- `GET https://chatgpt.com/backend-api/codex/responses` → `405 {"detail":"Method Not Allowed"}` (POST is the route)
- `GET https://api.openai.com/v1/models` → `401 {"error":{"message":"Missing bearer authentication in header", …}}`

The `credits.balance: "0"` in `/wham/usage` is a genuine provider reading of
the **Codex usage-credit** balance, not an API credit balance; it is not
fabricated and is not rendered as an API quota.

## Running installation

Read from the live personal installation through its v4 API on 2026-11-26
(owner-scoped, no token in the response):

- `GET /api/v4/oauth/subscriptions` → Codex entry `connected: true`,
  `method: "oauth"`, `account_count: 1`, `ready_account_count: 1`,
  `model_count: 11`, `selectedTier: "Pro 200"`.
- `GET /api/v4/oauth/status?provider=codex` → `authenticated: true`,
  `provider_ready: true`, `catalog_source: "remote_cache"`,
  `catalog_model_count: 12`, `catalog_visible_model_count: 10`, quota
  `source: "usage_api"`, `primary.used_percent: 3.0`,
  `primary.remaining_percent: 97.0`, `reset_offer.state: "available"`,
  `reset_offer.available_count: 1`.
- `GET /api/v4/model-routing` → the `oauth_codex` credential has `kind:
  "oauth"`, the connection is
  `https://chatgpt.com/backend-api/codex` with `protocol:
  "openai_responses"`, and `codex_account_grants` names the admitted wires
  (`gpt-6-luna`, `gpt-6-sol`, `gpt-6.1-sol`, `gpt-6.1-terra`,
  `gpt-6.2-astra`, `gpt-6.2-sol`). No API-key credential is attached to it.

This is the user-visible capability the question asked for: the subscription
is already selectable supply; there is nothing to redeem first.

## What Tofu already does

- `lib/oauth/codex.py` defines the subscription transport
  `https://chatgpt.com/backend-api/codex` and the separate control-plane
  `https://chatgpt.com/backend-api/wham`.
- `lib/oauth/outbound.py` resolves the live OAuth bearer, `originator`,
  `chatgpt-account-id`, and the Codex session headers; its managed
  `oauth_codex` provider has `base_url` = the Codex backend and an `oauth`
  credential, never an API-key credential.
- The catalog from `/backend-api/codex/models` is normalized by
  `lib/oauth/codex_catalog.py`, admitted through
  `lib/model_routing/registration.py`, and published as selectable supply.
  The running installation reports `provider_ready: true` and 12 catalog
  models; its model-routing document carries account-scoped grants for the
  admitted Codex wires.
- Settings → 订阅登录 → Codex subscription → 连接 ChatGPT (browser or device
  code) is the user action. The card's description is "Connect a ChatGPT
  subscription to use Codex models." No API key is requested.
- A missing or expired login is `authenticated: false` with an `auth_issue`,
  and request preparation raises `SubscriptionLoginRequiredError("Codex
  subscription not logged in (no valid OAuth token)")`. Quota readings that
  cannot be obtained remain `unknown`/absent, never `0`.

## The only redeemable Codex entitlement

`rate_limit_reset_credits` (the `available_count: 1` above) is an earned
usage-window reset, not an API credit. The existing Settings "Reset now"
command and `POST /api/v4/oauth/reset-offer/consume` redeem exactly that
entitlement, with the reset's own idempotency key. The Codex usage-credit
balance (`credits`) is a separate pay-as-you-go balance for Codex/ChatGPT Work
usage and is not API credit either.

## What would change this answer

If OpenAI later publishes an API-credit grant tied to a ChatGPT plan, the
credential to read/redeem it would be a Platform API key or an organization
admin credential, not this OAuth bearer; the current OAuth token is rejected by
`api.openai.com` for missing API scopes. Until then, implementing a "redeem API
credit" button would be inventing a mechanism the vendor does not provide.

## Reproduction (read-only, no secret persisted)

```python
from lib.oauth.outbound import resolve_oauth_request
token, headers, _ = resolve_oauth_request('codex', {}, None)
headers = {**headers, 'Authorization': f'Bearer {token}'}
# GET the Codex model catalogue and /wham/usage, or POST a minimal
# /responses turn; compare with the same bearer on api.openai.com.
```

The token stays in memory. Do not print it, write it to a file, or add it to a
report.
