# Settings feature map

## Module ownership

- **Panel & read lifecycle**: `core-panel.ts` assembles Settings and publishes retained bindings; `panel-read-session.ts` owns per-opening read cancellation (close retires reads while accepted writes keep settling); `tab-activation.ts` binds lazy tab init and cleanup (Database/Knowledge refresh per visit); `knowledge-tab.ts` demand-loads Knowledge Workbench and retires polling on close; `server-config-reader.ts` coalesces same-opening config reads; `client-downloads.ts` projects desktop/mobile release cards.
- **Model routing & save pipeline**: `model-routing-authority.ts` owns routing reads, draft/CAS state, and serialized persistence (a null document is never a draft — fresh pages adopt the committed authority; credential replacements settle before refreshing without clearing the draft). `save-export.ts`, `save-input.ts`, and `save-feedback.ts` coordinate detached payload capture, the common save latch, and original-view feedback. `config-import.ts` shares that latch. Composer publication goes to `../model-catalog/model-picker-startup.ts`.
- **MCP settings**: `mcp-settings-reads.ts`, `mcp-commands.ts`, `mcp-command-view.ts`, and `mcp-tool-selection.ts` own catalog/update reads, disposable install dialogs, and ordered per-server tool replacements (accepted commands settle after close and paint only their captured opening).
- **Subscriptions, OAuth & usage**: `oauth-panel-lifetime.ts`, `codex-shared-login.ts`, and `kimi-code-login.ts` own coalesced OAuth reads and per-provider device observation. `subscription-usage.ts` runs one `/api/v4/oauth/usage` and one background `/api/v4/oauth/usage/quotas` read per opening (retaining last successful quota across openings; unknown fields stay visible as `Unknown`). `subscription-navigation.ts`, `subscription-plans.ts`, `subscription-guides.ts`, `subscription-api-credit.ts`, `oauth-accounts.ts`, and `oauth-account-view.ts` project the grouped/filterable directory, adaptive onboarding guides, unified sibling-card plan details, companion API credit overflow, and per-account inventory without staging duplicate providers. `antigravity-card.ts` records only a non-secret `local_cli` binding; `antigravity-prompt-card.ts` never signs in or binds.
- **Speech & Catpaw**: `speech-provider.ts` and `speech.ts` own STT projection and form lifetime through the shared routing queue. `catpaw-connection.ts` and `catpaw-settings.ts` own Catpaw connection intent and bounded polling; local-import authorization stays in the backend.
- **Providers & credentials**: `provider-settings-projection.ts` (render-scoped card/matrix reads), `provider-model-staging.ts` & `provider-connection-staging.ts` (atomic draft preparation), `provider-model-picker.ts` (disposable picker session), `provider-key-reveal.ts` & `provider-key-stats.ts` (temporary reveal & stats), `provider-key-editor.ts` & `provider-mutations.ts` (coalesced key edits & `prepareProviderRemoval`).

Wire schema: `frontend/src/api/api-v1-model-routing.generated.ts`. Rationale: `docs/FRONTEND_ARCHITECTURE.md` ("Committed model-routing projection").

## Verification

```sh
# Focused Vitest & Node settings/provider specs
npm run test:unit
node --test tests/model_picker_startup.test.cjs \
  tests/provider_settings_projection.test.cjs \
  tests/provider_connection_staging.test.cjs \
  tests/provider_model_staging.test.cjs \
  tests/provider_request_names.test.cjs \
  tests/provider_template_picker.test.cjs

# Full frontend contracts & typecheck
npm run check:frontend
```

Backend routing/OAuth route contracts are verified by `cargo test --locked --offline -p tofu-model-routing -p tofu-oauth` and `make test-api-core`.
