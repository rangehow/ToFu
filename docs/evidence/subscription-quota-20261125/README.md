# Subscription plan quota: what each vendor actually exposes

Read 2026-11-25. The question: the Alibaba Bailian Token Plan card said
"no account quota", while the vendor console shows "monthly quota used
72.71%, resets 2026-12-25 00:00 (UTC+8)". Every other subscription was
audited the same way: does the vendor publish the plan's own meters, and can
this project read them with the credential it already holds?

## Answer for the Bailian Token Plan

The console percentage is **not** reachable with the plan key. It comes from
Alibaba Model Studio's account-level OpenAPI; the plan key (`sk-sp-…`)
authenticates inference only.

Measured, with the owner's connected `bailian_token_plan` key (read from the
model-routing credential and used only for these read-only probes):

| Probe | Result |
|---|---|
| `GET https://token-plan.cn-beijing.maas.aliyuncs.com/compatible-mode/v1/chat/completions` | `200`, no quota header of any kind (`x-dashscope-*`, `x-request-id`, `date` only) |
| `GET …/compatible-mode/v1/usage` | `400 InvalidParameter: Required parameter "model" missing` — every path under `compatible-mode` is the chat handler |
| `GET …/compatible-mode/v1/quota`, `/plan/usage`, `/dashboard/billing/subscription` | same `400` chat-handler answer |
| `GET …/v1/usage`, `/usage`, `/plan/usage`, `/quota` | `404` |
| `GET https://dashscope.aliyuncs.com/api/v1/usage`, `/quota`, `/token-plan/usage` | `404` |
| `GET https://modelstudio.cn-beijing.aliyuncs.com/tokenplan/subscription/stats` with `Authorization: Bearer <plan key>` | `400 MissingDate` then `404 InvalidAccessKeyId.NotFound` — this is an Aliyun POP gateway: it wants an AccessKey id + HMAC signature, and rejects the plan key as an access key |
| `GET https://bailian.console.aliyun.com/data/api.json?action=GetSubscriptionStats` with the plan key | `{"code":"ConsoleNeedLogin"}` — console session cookie only |

The documented account-level source (Alibaba `ModelStudio` 2026-02-10 OpenAPI,
<https://api.aliyun.com/meta/v1/products/ModelStudio/versions/2026-02-10/api-docs.json>):

- `GET /tokenplan/subscription/stats` → `SubscriptionStartTime`,
  `SubscriptionEndTime`, per-seat `SeatRefreshTime`, `SeatCredits`,
  `SeatRemainingCredits` — exactly the console's used percentage
  (`1 − remaining/total`), reset instant and plan period.
- `GET /tokenplan/subscription/seat-detail` → per-seat
  `EquityList[EquityType=CREDITS]` with `CycleTotalValue`,
  `CycleSurplusValue`, `CycleStartTime`, `CycleEndTime`.

Both require `security: AK` (an Aliyun AccessKey, RAM policy
`AliyunBailianFullAccess` or a read-only equivalent), which this project does
not hold. The console page uses the same backend behind its login session.

### Minimal viable plan (what would make 72.71% appear truthfully)

1. The owner supplies a read-only RAM AccessKey for the Aliyun account that
   owns the Token Plan (or performs an interactive console sign-in that yields
   an equivalent session token).
2. A reader signs `GET /tokenplan/subscription/stats` (HMAC-SHA1 `acs`
   signature) and projects `SeatCredits`/`SeatRemainingCredits`/`SeatRefreshTime`
   plus `SubscriptionStartTime`/`EndTime` into the existing `windows[]` shape
   (one window named for the plan period, `used_percent`, `resets_at`).
3. Until then the card states `account_credential_required` — never `0`.

The declaration lives in `lib/provider/plan_quota.py`
(`PLAN_QUOTA_ACCOUNT_CREDENTIAL`), so adding the reader later replaces one
table entry and changes no other layer.

## Coverage audit

Measured 2026-11-25 from this checkout, with the owner's connected credentials.

| provider_id | Connected | Provider meters readable | Endpoint / auth | Measured now |
|---|---|---|---|---|
| `opencode_go` | 3 keys | yes | `GET https://opencode.ai/inference/go/v1/usage`, `Bearer <plan key>` | `200` per key: `{"usage":{"rolling":{"percent":17},"weekly":{"percent":6},"monthly":{"percent":3}}}` (and `0/100/50`, `41/16/8` for the other two) |
| `codex` | yes (OAuth) | yes, by design | `GET https://chatgpt.com/backend-api/wham/usage`, OAuth bearer + `chatgpt-account-id` | `NetworkRoutesExhausted: No configured network route connected` — the egress, not the endpoint, fails here; existing reader reports `network_failed` |
| `claude` | no | not integrated | Claude Code's `/api/oauth/usage` is undocumented; no admitted contract | `not_connected` |
| `kimi` | no | not integrated | no documented key-scoped usage API | `not_connected` |
| `bailian_token_plan` | yes | **no** | Model Studio `/tokenplan/subscription/stats` (Aliyun AccessKey or console session) | `account_credential_required` |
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
