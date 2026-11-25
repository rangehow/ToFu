# Provider identity: Codex subscription and Alibaba Bailian Token Plan

Owner request: rename the ChatGPT subscription provider to Codex 订阅 / Codex
subscription, and give the Alibaba Bailian Token Plan its own name and glyph
instead of the generic smiley.

## Shared owner

- `frontend/src/core/provider-identity.ts` — one resolver for every settings
  surface. Recognizes `oauth_codex` / `chatgpt.com` as Codex subscription and
  `bailian_token_plan` / `token-plan-*.maas.aliyuncs.com` as Alibaba Bailian
  Token Plan. Unrecognized providers keep their stored display name and brand.
- Consumers: `runtime/sections/settings/provider_render.js` (服务商 list and
  provider detail/picker), `application-shell/model-picker/catalog.ts` (chat
  model picker), `features/settings/core-panel.ts` (visibility/default
  projections). Subscription sign-in shares the same i18n key
  (`settings.oauthProviderCodex`) through `frontend/src/settings-panels/oauth.html`.
- Backend creation-time authority: `lib/llm_dispatch/discovery/_brand.py`
  (`maas.aliyuncs.com` → `bailian` / `Alibaba Bailian Token Plan`) and the
  managed Codex name in `lib/oauth/outbound.py:721`.

## Icon asset provenance

`bailian` was added to `frontend/src/core/model-brand-icons.ts` with the mono
Bailian mark from **lobehub/lobe-icons** (MIT),
`packages/static-svg/icons/bailian.svg`
(<https://github.com/lobehub/lobe-icons/blob/master/packages/static-svg/icons/bailian.svg>).
Brand color `#615ced` is that package's `COLOR_PRIMARY`
(`src/Bailian/style.ts`). The same MIT source already supplies many existing
brand entries in this registry.

## Verification

```
$ npm run test:unit -- frontend/src/core/provider-identity.test.ts
✓ 4 tests passed

$ PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q \
    tests/providers/test_provider_identity.py \
    tests/providers/test_provider_template_brand_icons.py
8 passed

$ PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q -m visual \
    tests/visual/test_visual_provider_identity.py
5 passed

$ PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q \
    tests/frontend/test_settings_subscription_directory_browser.py
2 passed

$ PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q \
    tests/oauth/test_oauth_outbound.py tests/oauth/test_codex_subscription_discovery.py \
    tests/oauth/test_oauth_status_snapshot.py
43 passed

$ npm run check:i18n        # 7 languages, 0 dead keys, all derived locales current
$ npm run check:runtime     # composition, lazy bindings, reachability, TDZ OK
$ npm run check:model-picker
$ npm run typecheck:modules
$ npm run check:settings-panels
```

Browser evidence (`tests/visual/test_visual_provider_identity.py::
test_provider_identity_names_and_brands`, languages en + zh):

- `providers-en.png` — `Codex subscription` (OpenAI glyph),
  `Alibaba Bailian Token Plan` (Bailian glyph), unchanged `Provider B`
  (OpenCode glyph).
- `providers-zh.png` — `Codex 订阅`, `阿里百炼 Token Plan`.

## Residual, unrelated failures observed

- `frontend/src/conversation/ui/tool-cards/tool-cards.test.ts` fails on
  `查看工作者进展` vs `等待工作者结果`; commit `9143f310` changed the zh copy
  without updating that test. No file in this change touches tool cards or that
  key.
- `tests/frontend/test_settings_oauth_default_delayed_browser.py::
  test_default_switch_ignores_retired_roster` compares the route response to
  `SubscriptionAccounts.inventory`, but `routes/api_v1/oauth_accounts.py` adds a
  `usage` block. Both the assertion and the route change landed in `4024002a`
  (Release 0.19.3), before this work.