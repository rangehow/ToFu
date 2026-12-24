# Settings panel fragments

- This directory is the single authoring source for all 25 settings panel HTML
  fragments. `scripts/compose_settings_panels.mjs` publishes every fragment
  verbatim to `static/settings_panels/`; edit here and run
  `npm run generate:settings-panels` (never edit `static/settings_panels/` directly).
- Behavior belongs to the typed feature owner under `../features/settings/`,
  translations to `../i18n/locales/`, and styles to `../styles/settings/`.
- Verify `node scripts/compose_settings_panels.mjs --check`, the owning browser
  journey, then `npm run check:frontend`. Current speech ownership and activation
  semantics are in `docs/FRONTEND_ARCHITECTURE.md`.
