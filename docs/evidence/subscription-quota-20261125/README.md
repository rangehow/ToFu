# Subscription plan quota: what each vendor actually exposes

Read 2026-11-25; the Bailian Token Plan path was re-probed end to end on
2026-11-26 after the owner asked to use the already-stored plan key. The
question: the Alibaba Bailian Token Plan card said "no account quota", while
the vendor console shows "monthly quota used 72.71%, resets 2026-12-25 00:00
(UTC+8)". Every other subscription was audited the same way: does the vendor
publish the plan's own meters, and can this project read them with the
credential it already holds?

## Answer for the Bailian Token Plan

The console percentage is **not** reachable with the stored plan key. The key
is valid inference credit on `token-plan.cn-beijing.maas.aliyuncs.com`, but the
monthly used percentage is a console-account meter: the personal action
`zeldaHttp.apikeyMgr./tokenplan/personal/api/v2/usage` (the action the official
`bl usage token-plan` command calls) accepts a console access token or an
Aliyun AccessKey exchange, never the `sk-sp-` inference key.

The credential probed here is the owner's connected `bailian_token_plan`
credential (`byo-credential-e893…`, secret `mrs_7f8b…`): a 116-character
`sk-sp-…YPLr` key read from the live model-routing authority in read-only mode.
It stayed in memory for the probes; the scratch CLI config/log that necessarily
held it during the `bl auth login` check was deleted afterwards, and no copy
entered the repository, a report, or a durable config.

### Exhaustive probe (2026-11-26)

Every candidate recorded its full URL, method, auth form, HTTP status and
response excerpt. The complete 134-row matrix is `probe_matrix_20261126.json`
in this directory; the table below is the per-family summary.

| Candidate family | Method + auth | Status | Response key fields |
|---|---|---|---|
| `GET https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/models` | GET, `Authorization: Bearer <plan key>` | `200` | 22 models; first `qwen3.7-max` |
| `POST …/compatible-mode/v1/chat/completions` with `qwen3.6-flash`, `auto`, `qwen3.8-max`, `qwen3.8-flash`, `glm-5.2`, `decision-model-preview` | POST, Bearer | `429` | `error.code=insufficient_quota`; `"Your token-plan 1-month quota has been exhausted. The quota will reset at 12-24 16:00:00 UTC."`; `retry-after: 2454717–2455180` |
| 19 paths under `/compatible-mode/v1/`: `usage`, `quota`, `billing`, `billing/subscription`, `subscription`, `plan`, `plan/usage`, `stats`, `me`, `account`, `dashboard/billing/subscription`, `dashboard/billing/usage`, `credits`, `token-plan`, `token-plan/usage`, `rate-limit`, `limits`, `usage/summary`, `organization/member-seat-stats` | GET, Bearer | `400` | `{"code":"InvalidParameter","message":"Required parameter \"model\" missing from request."}` — every path is the chat handler |
| The same four paths plus `?model=qwen3.6-flash` | GET, Bearer | `400` | Same `InvalidParameter`; the GET query does not satisfy the chat handler |
| `POST …/compatible-mode/v1/usage` and `/quota` with `{"model":"qwen3.6-flash"}` | POST, Bearer | `429` | `code=Throttling.AllocationQuota`; same 1-month exhaustion/reset message — the paths are chat-handler aliases |
| `/compatible-mode/v1/usage` and `/quota` | HEAD, Bearer | `400` | Empty body |
| 32 non-chat prefixes on the token-plan host: `/v1/{usage,quota,models,me}`, `/api/v1/{usage,quota,token-plan/usage,plan/usage,dashboard/billing/subscription,models}`, `/usage`, `/quota`, `/stats`, `/me`, `/account`, `/billing`, `/subscription`, `/plan`, `/plan/usage`, `/token-plan`, `/tokenplan`, `/tokenplan/usage`, `/tokenplan/subscription/stats`, `/tokenplan/subscription/seat-detail`, `/tokenplan/account`, `/tokenplan/organization/member-seat-stats`, `/tokenplan/subscription/shared-packages`, `/modelstudio/billing/overview`, `/modelstudio/billing/trend`, `/modelstudio/models`, `/modelstudio/apikeys`, `/tokenplan/organization` | GET, Bearer | `404` | Empty body |
| `GET https://dashscope.aliyuncs.com/api/v1/{usage,quota,token-plan/usage,plan/usage,subscription/stats,billing,dashboard/billing/subscription,me,account}`, `/compatible-mode/v1/usage`, `/usage`, `/quota`, `/v1/usage`, `/v1/quota` (16 paths) | GET, Bearer | `404` | Empty body |
| `GET https://dashscope.aliyuncs.com/api/v1/models` | GET, Bearer | `401` | `{"code":"InvalidApiKey","message":"Invalid API-key provided."}` |
| `GET https://dashscope.aliyuncs.com/compatible-mode/v1/models` | GET, Bearer | `401` | `error.code=invalid_api_key` |
| The same 18 probes on `dashscope-intl.aliyuncs.com` | GET, Bearer | `404` / `401` | Same shape; the plan key is not a general DashScope key |
| 10 OpenAPI paths on `modelstudio.cn-beijing.aliyuncs.com`: `/tokenplan/subscription/stats`, `/tokenplan/subscription/seat-detail`, `/tokenplan/account`, `/tokenplan/organization/member-seat-stats`, `/tokenplan/subscription/shared-packages`, `/tokenplan/organization`, `/modelstudio/billing/overview`, `/modelstudio/billing/trend`, `/modelstudio/models`, `/modelstudio/apikeys` | GET with Bearer, `x-api-key`, `Authorization: acs <key>:probe`, or no auth | `400` | `Code=MissingDate`; `"Date is mandatory for this action."` |
| The same endpoints with a `Date` header (and `StartTime`/`EndTime` query) | GET, Bearer | `400` | `Code=MissingAccessKeyId`; `"AccessKeyId is mandatory for this action."` |
| `GET /tokenplan/subscription/stats` with a real ACS3-HMAC-SHA256 signature, plan key as `AccessKeyId`, wrong secret | GET, ACS3 | `404` | `Code=InvalidAccessKeyId.NotFound`; `"Specified access key is not found."` — identical for a random fake `AccessKeyId` |
| The same ACS3 request with an empty `AccessKeyId` | GET, ACS3 | `400` | `Code=MissingAccessKeyId` |
| 12 console BFF actions on `https://bailian.console.aliyun.com/data/api.json`: `GetSubscriptionStats`, `GetTokenPlanAccountDetail`, `GetBillingOverview`, `GetBillingTrend`, `GetTokenPlanUsage`, `QueryTokenPlanUsage`, `GetUsage`, `GetAccount`, `GetSeatDetail`, `DescribeTokenPlanUsage`, `GetTokenPlanSubscription`, `ListTokenPlanSubscriptions` | GET, Bearer; `x-api-key` on two; POST on two | `200` | `{"code":"ConsoleNeedLogin","message":"请登录"}` |
| The exact personal action on the same BFF: `?action=zeldaHttp.apikeyMgr./tokenplan/personal/api/v2/usage` (raw and URL-encoded) | GET, Bearer | `200` | `{"code":"ConsoleNeedLogin","message":"请登录"}` |
| `POST https://bailian-cs.console.aliyun.com/cli/api.json?action=BroadScopeAspnGateway&product=sfm_bailian&api=zeldaHttp.apikeyMgr.%2Ftokenplan%2Fpersonal%2Fapi%2Fv2%2Fusage` | POST with no auth, Bearer, `x-api-key`, or the key as a login cookie | `200` | `data.errorCode=BailianGateway.Login.NotLogined` — the exact gateway the official CLI uses |
| `POST https://modelstudio.cn-beijing.aliyuncs.com/modelstudio/cli/generateAccessToken` (the CLI's console-token exchange) | POST Bearer / `x-api-key` | `400` | `MissingDate` |
| The same exchange run by `bl` with the plan key as `BAILIAN_ACCESS_KEY_ID` | ACS | `404` | `InvalidAccessKeyId.NotFound` |

### The official CLI proves the credential boundary

`bl` 2.12.0 (linux-x64, official release manifest
`https://bailian-wiki.oss-cn-hangzhou.aliyuncs.com/release/manifest.json`) was
downloaded to scratch and pointed at a scratch config directory:

```text
$ bl auth login --api-key <plan key> --base-url https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1
API key validated and saved to /tmp/.../config.json

$ bl auth status --output json
{"authenticated": true, "api_key": {"source": "config", "masked": "sk-s...YPLr",
 "base_url": "https://token-plan.cn-beijing.maas.aliyuncs.com"}}

$ bl usage token-plan --output json
exit=3
{"error":{"code":3,"message":"No console access token found.",
 "hint":"Run `bl auth login --console --config token-plan`."}}
```

The CLI's own bundle names the endpoint and marks the command console-only:

```js
var TOKEN_PLAN_USAGE_API = "zeldaHttp.apikeyMgr./tokenplan/personal/api/v2/usage";
var WINDOW_FIELD_PATTERN = /^per(\d+)(Hour|Day|Week|Month)(Percentage|ResetTime)$/;
var DEFAULT_WINDOW_KEY = "per1Month";
// ...
auth: "console"
```

Its console gateway call is
`POST https://bailian-cs.console.aliyun.com/cli/api.json?action=BroadScopeAspnGateway&product=sfm_bailian&api=…`
with `Authorization: Bearer <console access token>`. A console access token is
obtained either from `bl auth login --console` or by exchanging an Aliyun
AccessKey pair at `/modelstudio/cli/generateAccessToken`; neither is the plan
key. The team OpenAPI action `GetSubscriptionStats` (and `GetSubscriptionSeatDetails`)
requires `security: AK` in the published
[ModelStudio 2026-02-10 OpenAPI](https://api.aliyun.com/meta/v1/products/ModelStudio/versions/2026-02-10/api-docs.json);
all 38 published operations declare `security: [{"AK": []}]`.

### Why this key cannot read the percentage

Three independent barriers, all measured:

1. **Credential type.** The `sk-sp-` key is a Token Plan inference key, not an
   Aliyun AccessKey and not a console access token. As an `AccessKeyId` it
   answers `InvalidAccessKeyId.NotFound` (the same response as a random fake);
   as a console bearer it answers `BailianGateway.Login.NotLogined`.
2. **HMAC signature.** The team OpenAPI endpoints require a `Date` header and
   an ACS-signed AccessKey (`MissingDate`, then `MissingAccessKeyId`); the plan
   key has no secret pair to sign with.
3. **Console session.** The personal percentage action is served by the console
   BFF/gateway, which requires a logged-in console access token. The key is not
   one, and the console does not accept it in any header or cookie form.

Scope evidence that the key itself is healthy:

- `GET https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/models`
  returns `200` with 22 models.
- A chat request reaches the plan's quota gate and returns `429
  insufficient_quota` with the reset instant — an authentication failure would
  be `401`, not a quota refusal.
- `bl auth login --api-key <key>` validates and stores the same key.
- The key is scoped to the token-plan host: DashScope CN/INTL rejects it with
  `401 InvalidApiKey`, and every non-chat path on the token-plan host answers
  `404` (or the chat handler's `400`).

The inference endpoint does expose **exhaustion and reset** (`429`, `retry-after`,
`"reset at 12-24 16:00:00 UTC"`), but not the used percentage or remaining
Credits. That is not a quota meter and is not rendered as a percentage; the
card keeps the explicit `account_credential_required` reason.

### Minimal truthful path to the percentage

1. The owner runs the official `bl auth login --console` (browser sign-in; no
   AccessKey required) and then `bl usage token-plan --output json`. The
   command returns the console's `per<N><Unit>Percentage` / `ResetTime` fields
   and `hasQuotaData`.
2. Alternatively, a read-only RAM AccessKey lets a reader sign
   `GET /tokenplan/subscription/stats` (and `/seat-detail`) or exchange the
   pair at `/modelstudio/cli/generateAccessToken` and call the personal action.
3. Until one of those account-level credentials exists, the card states
   `account_credential_required` — never `0` and never an estimate.

The declaration lives in `lib/provider/plan_quota.py`
(`PLAN_QUOTA_ACCOUNT_CREDENTIAL`), so adding the reader later replaces one
table entry and changes no other layer.

## Coverage audit

Measured 2026-11-25; the Bailian Token Plan was re-probed 2026-11-26. The
owner's connected credentials were used read-only.

| provider_id | Connected | Provider meters readable | Endpoint / auth | Measured now |
|---|---|---|---|---|
| `opencode_go` | 3 keys | yes | `GET https://opencode.ai/inference/go/v1/usage`, `Bearer <plan key>` | `200` per key: `{"usage":{"rolling":{"percent":17},"weekly":{"percent":6},"monthly":{"percent":3}}}` (and `0/100/50`, `41/16/8` for the other two) |
| `codex` | yes (OAuth) | yes, by design | `GET https://chatgpt.com/backend-api/wham/usage`, OAuth bearer + `chatgpt-account-id` | `NetworkRoutesExhausted: No configured network route connected` — the egress, not the endpoint, fails here; existing reader reports `network_failed` |
| `claude` | no | not integrated | Claude Code's `/api/oauth/usage` is undocumented; no admitted contract | `not_connected` |
| `kimi` | no | not integrated | no documented key-scoped usage API | `not_connected` |
| `bailian_token_plan` | yes (1 `sk-sp-` key) | **no** | personal console action `zeldaHttp.apikeyMgr./tokenplan/personal/api/v2/usage` (console access token or AK exchange); team `/tokenplan/subscription/stats` (ACS-signed AccessKey) | `account_credential_required`; inference valid: `/models` `200`, chat `429` with reset |
| `bailian_coding_plan` | no | **no** | same Aliyun console/OpenAPI family; plan key reads inference only | `not_connected` |
| `ark_coding_plan` | no | unknown | Volcengine Ark has no documented key-scoped plan-usage API | `not_connected` |
| `minimax_mplan` | no | unknown | no documented key-scoped plan-usage API | `not_connected` |
| `tencent_coding_plan` | no | unknown | Tencent LKEAP publishes no key-scoped plan-usage API | `not_connected` |

Rule the audit produced: a plan either answers with the vendor's own numbers,
or names why it cannot. `not_connected`, `account_credential_required`,
`usage_not_integrated`, `unauthorized`/`entitlement`, `network_failed`,
`credential_unavailable`, `shape_drift` and `http_<status>` are the whole
vocabulary (`contracts/oauth_usage_v1.schema.json`); an unreadable plan is
never rendered as `0` and never as the local record.

## Consequences in this change

- `lib/provider/plan_quota.py` owns the plan-provider reader registry and
  answers for **every** requested plan: the reader's meters, or a named
  reason, with the reason repeated per connected account so the account row in
  Settings can show it.
- `routes/api_v1/oauth_accounts.py` reads `planQuotas` from that module; the
  wire shape is unchanged (`contracts/oauth_usage_v1.schema.json`).
- Settings renders the reason (`frontend/src/features/settings/quota-reason.ts`,
  `oauth-account-view.ts`) instead of the generic "no account quota".
- The local `$/Tokens/Requests` record is untouched and stays labelled as a
  local record.
