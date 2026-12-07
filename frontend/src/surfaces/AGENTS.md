# Declarative UI Surfaces (`frontend/src/surfaces/`)

## Responsibility
Colocated, single-owner, LLM-debuggable UI surface architecture built on `lit-html`
and the Tofu design system (`docs/DESIGN_SYSTEM.md`).

## Directory contract (one surface = one folder)

```text
frontend/src/surfaces/<surface-name>/
  index.ts          # Public mount(host, props, ports) -> SurfaceHandle<Props>
  view.ts           # Pure declarative lit-html template (zero .innerHTML concat)
  surface.css       # Token-only styles (zero [data-theme], zero !important)
  surface.test.ts   # Vitest unit spec (rendering, focus preservation, teardown)
```

## Rules for LLM authors & debuggers

1. **Single ownership**: every mounted surface stamps `data-surface="<id>"` and
   `data-surface-owner="<repo-relative-path>"` automatically via `defineSurface()`
   or `markSurface()`. Major sub-regions carry `data-part="<slot>"`.
2. **Fine-grained updates, never `.innerHTML` wipes**: use `lit-html` (`html`,
   `nothing`) via `defineSurface()` so updates patch changed text/attributes
   without destroying focus, selection, or `<details>` folds.
3. **Budget discipline**: `runtime.ts` (`lit-html`) and `frontend/src/ui/lit.ts`
   (declarative `.ui-*` kit helpers) are imported ONLY by lazy/deferred feature
   surfaces (`world`, `onboarding`, `settings`, `paper`, `devices`,
   `command-palette`) so the `main.ts` startup bundle stays under
   `BUILD_MAIN_MAX_KIB`. Always-loaded shell adapters (`topbar-status`,
   `composer-bar`, `welcome`, `connectivity-status`) use the zero-dependency
   `provenance.ts` helper (< 0.5 KiB).
4. **Token-only CSS**: surface stylesheets consume `00-design-tokens.css` tokens
   exclusively — never hardcode hex colors, `rgba()`, raw px spacing, or
   `[data-theme=...]` overrides.
5. **Unit, style & visual verification**: run the surface's `surface.test.ts`
   (`npm run test:unit`), `npm run check:styles`, and `npm run check:frontend`.
   For visual changes, also run `npm run audit:ui -- --fail-on-warnings`
   (`scripts/ui_lab_audit.mjs`, pure Node + headless Chromium CDP) to inspect
   desktop/mobile screenshots and automated contrast, dark-mode luminance,
   duplicate-control, and overflow checks in ~5 seconds. In a live browser, call
   `window.__tofuInspect.inspectSurfaceTree()` to inspect mounted surfaces and
   provenance.
