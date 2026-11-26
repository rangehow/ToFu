# Subscription detail: progressive quota and value-view polish

Captured 2026-11-26 from the isolated worktree. Screenshots come from the
synthetic Settings fixtures in `tests/frontend/`; no owner data is embedded.

## Why opening a subscription was slow

The Settings open chained three synchronous awaits before the first useful
paint:

- `frontend/src/features/settings/subscription-usage.ts:709-715` (before):
  `refresh()` awaited `/api/v4/oauth/usage` and only then called `mount()`, so
  the value ranking, tile summaries and detail blocks waited for the whole
  projection.
- `routes/api_v1/oauth_accounts.py:135-141` (before): that projection called
  `load_plan_quotas()` inline.
- `lib/provider/opencode_go_usage.py:181` → `_read_one()` → `http_get()`: each
  connected plan account performs a live vendor request sequentially.
- `frontend/src/features/settings/oauth-accounts.ts:132-145` (before): every
  plan detail open awaited `Promise.all([inventory, usage.usage()])` before it
  painted anything, issuing a second full `/oauth/usage` (and therefore a
  second vendor read) for the same opening.

Live production evidence (`logs/app.log`, 2026-11-26):

```text
GET /api/v4/oauth/usage 200 SLOW (18.786s, 1.6KB)  08:08:18
GET /api/v4/oauth/usage 200 SLOW (8.454s, 1.6KB)   13:32:35
GET /api/v4/oauth/usage 200 SLOW (6.464s, 1.6KB)   18:20:28
GET /api/v4/oauth/usage 200 SLOW (5.170s, 674B)    01:04:42
```

The endpoint also fired twice in the same minute on several opens
(`13:43`, `18:16`, `18:19`, `18:20`), and three direct `curl` calls to the
running instance measured `3.34s`, `3.97s`, `3.45s`; the local inventory and
directory endpoints measured `0.246s` and `0.282s`, isolating the vendor read
as the slow part.

Baseline UI probe with a synthetic 3 s vendor read (temporary test, deleted
after the measurement; the app was already built):

```text
PROBE width=1280 oauth-tab->value-visible=3.403s plan-click->accounts-visible=3.105s
```

## What changed

- `/api/v4/oauth/usage` is now the fast local projection only (local record +
  published pricing). The new `/api/v4/oauth/usage/quotas` owns the vendor
  reads; it returns an explicit whole-read `status`/`reason` plus `readAt`.
  `routes/api_v1/oauth_accounts.py:118`, `:164`.
- `subscription-usage.ts` mounts immediately, paints the local record, and
  starts one background quota read per opening (`ensureQuotas`,
  `subscription-usage.ts:824`; `loadQuotas`, `:803`). The last successful
  reading is retained across openings; every detail open reads that shared
  projection instead of asking again.
- Loading, ready and failure are distinct: a plan row says `Reading…` while
  the request is in flight, the last reading keeps its `Quota read <time>`
  source line, and a failure paints a status strip with the concrete reason
  and a `Retry quota` button (`paintQuotaStatus`, `subscription-usage.ts:514`).
- The account inventory paints from the local projection immediately and
  subscribes to the same quota state (`oauth-accounts.ts:122`, `:146`);
  `oauth-account-view.ts` distinguishes loading from an unavailable reason.
- The value rows were re-laid out on the `subscription-usage` typographic
  rules: rank/identity column, a three-column tabular metric strip with a
  hero unit cost and smaller units, a muted calculation block, a constrained
  tier select and the provenance footer. CSS:
  `frontend/src/styles/settings/16-subscription-usage.css`.

## Measured result

`tests/frontend/test_settings_subscription_progressive_browser.py` holds the
quota response open, asserts the first phase, then fulfils it and asserts the
replacement:

```text
PROGRESSIVE width=390  local=1.278s value=1.288s detail=0.104s quota-arrival=0.018s
PROGRESSIVE width=1280 local=0.255s value=0.264s detail=0.091s quota-arrival=0.011s
```

`local`/`value` measure Settings-tab click → local usage/value visible while
the quota request is still pending; `detail` measures plan-tile click →
heading, two account rows and their loading quota blocks; `quota-arrival`
measures fulfilling the held quota response → `62%` visible. The baseline
detail was `3.105s` with the same 3 s provider read.

## Screenshots

- `before-1280.png`, `before-390.png`: pre-change value section.
- `after-1280.png`, `after-390.png`: post-change value section (same fixture).
- `after-opencode-1280.png`, `after-opencode-390.png`: the unranked OpenCode
  row with the purchased-tier control.
- `loading-1280.png`, `loading-390.png`: local record painted, quota strip and
  `Reading…` metric visible.
- `loaded-1280.png`: the held quota has replaced the loading state (`62% / 38%`).
- `failed-1280.png`: HTTP 503 failure strip with the reason and `Retry quota`,
  while the local record stays visible.

## Verification commands

```sh
npx vitest run frontend/src/features/settings/subscription-usage.test.ts
.venv/bin/python3 -m pytest tests/api/test_oauth_usage_api.py -q
.venv/bin/python3 -m pytest -m visual \
  tests/frontend/test_settings_subscription_directory_browser.py \
  tests/frontend/test_settings_plan_accounts_browser.py \
  tests/frontend/test_settings_subscription_progressive_browser.py
```

## Pre-existing style-gate failure (not from this change)

`npm run check:styles` exits 1 in the base tree. All 83 reported violations
belong to `application/14-conversation-context.css`; that file's sha256 at
`HEAD` and `main` is
`a8f0658e99d26a086524445d2e9a3f56979ebe8d1b8dc467d8e8a8fc64a7c135`, while its
manifest `legacyTokenSha256` is
`4d0baaae82c0862a8fd4a2a511fdb73093f043ac9c69d6bed005ef924ac4bc7d`. This
change does not touch that file and its own sheet
(`settings/16-subscription-usage.css`) produces no violations. The digest must
not be updated to admit raw declarations; the owning sheet needs token
migration.
