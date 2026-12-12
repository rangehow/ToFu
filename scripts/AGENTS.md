# Build, frontend, and release scripts guidance

## Scope

`scripts/` owns Node.js frontend build/asset/i18n generators and guards, shell
packaging/release helpers, and the tiny C rootless egress bridge. Rust contract
and docs-hygiene generators live in `packages/tofu-xtask/` (not here); do not
add Python scripts.

## Key owners

- **Frontend composition & build**: `build_frontend.mjs`, `compose_frontend_runtime.mjs`,
  `compose_frontend_styles.mjs`, `compose_settings_panels.mjs`,
  `frontend_vendor_assets.mjs`, `vite_asset_manifest.mjs`,
  `vite_asset_publication.mjs`, `vite_asset_retention.mjs`, `vite_test_bundle.mjs`.
- **Frontend & i18n generators / gates**: `gen_i18n_contract.mjs`,
  `gen_system_note_presentation.mjs`, `gen_ui_nav_targets.mjs`,
  `update_runtime_actions.mjs`, `check_i18n_usage.mjs`, `check_i18n_dead_keys.mjs`,
  `check_frontend_tdz.mjs`, `check_style_tokens.mjs`, `check_lazy_runtime_bindings.mjs`,
  `check_runtime_reachability.mjs`, `check_conversation_renderer_boundaries.mjs`,
  `check_note_presentation_parity.mjs`, `frontend_bundle_canary.mjs`.
- **Release, lifecycle & sandbox helpers**: `release_open_gates.sh`,
  `release_server.sh`, `deploy_receipt.sh`, `supervisor_restart.sh`,
  `manager_activation.sh` (proves the published manager is the executing one:
  `/proc/self/exe` digests only, a launch path is recorded but never evidence),
  `smoke_server.sh`,
  `package_extension.sh`, `verify_macos_dmg.sh`, `native-lifecycle-cli.sh`,
  `bootstrap_rootless_qemu.sh`, `rootless_egress_bridge.c`.

## Boundaries

- Generators are deterministic and support a check mode wired into `package.json`
  (`npm run check:frontend`, `npm run check:i18n`). Never emit non-deterministic
  timestamps or machine-local paths into generated files.
- Keep scripts self-contained with Node 22 built-ins or existing `package.json`
  devDependencies; never import runtime state from `data/` or `logs/`.

## Verification

```sh
npm run check:frontend
npm run test:unit
```
