# Provider settings model-card layout evidence

Isolated worktree:
`/mnt/rangehow/github-recovery-2026-11/ToFu/data/integration/worktrees/7fbed8cffe2b/u1/project-worker-8240092c-669b-5422-9c0a-2b8394ceb-0834052c64`

Authoritative work commit: `b8f1dfa4` (`fix(settings): align provider model cards`).
Final merged worktree head before checkpoint: `b8ee1e9c`. Shared `main` was merged twice; the second merge changed only router/attachment/desktop/docs files and had no overlap with this layout source.

## Source changes

- `frontend/src/runtime/sections/settings/access_matrix.js:604` and `:641`: root and alias rows wrap their identity in `.stg-mx-model-card > .stg-mx-identity`.
- `frontend/src/runtime/sections/settings/access_matrix.js:652`: root-row state/preset/ID-count badges get a dedicated `.stg-mx-badges` row; metadata stays a separate `.stg-mx-meta` row.
- `frontend/src/styles/settings/07-access-matrix.css:179` and `:216`: identity column uses a readable proportional width instead of `width:1%` shrink-to-fit.
- `frontend/src/styles/settings/07-access-matrix.css:244`, `:261`, `:364`: identity/badge/meta rows use scoped flex/grid wrapping; long IDs are ellipsized with their existing exact `title`.
- `frontend/src/styles/settings/07-access-matrix.css:584`: row hover, focus, and probing reveal the action lane and make it clickable without leaving invisible pointer interception.

Generated outputs in the work commit were produced only by the standard generators/build: `frontend/src/runtime/settings-presenters.generated.js`, `static/settings.css`. `frontend/src/runtime/app-runtime.js` was unchanged; local `static/vite/` assets/manifests remain uncommitted generated serving-graph files.

## 1. Owner-like viewport

- Before: `evidence/frontend-provider-layout/provider-settings-before.jpg` (1713×1419; asset `18df01ab-e0fa-4d25-9410-ec67232247d0`).
- After: `evidence/frontend-provider-layout/provider-settings-after-856x710.png` (1712×1420 at DPR 2; asset `e50de3dd-c86d-4e40-b8f1-e091e47f8f98`).
- Entire matrix: `provider-settings-after-856x710-matrix.png` (asset `97557768-f8fc-4597-8b07-2f857bae1e64`).
- Command: final visual evidence test below; output `playwright-layout-check.log`, geometry `layout-geometry.json`.
- Result: `violations: []`, three equal-width cards, identical toggle/ID/badge left edges, `documentScrollWidth == innerWidth`.

## 2. Narrow viewport

- After: `evidence/frontend-provider-layout/provider-settings-after-390x844.png` (780×1688 at DPR 2; asset `82192052-2b0a-498e-880c-d08f4565e5ba`).
- Entire matrix: `provider-settings-after-390x844-matrix.png` (asset `93eb4fd4-f03c-4413-b3cc-566d6fdfbb5e`).
- `playwright-layout-check.log:108`: `longNameEllipsized: true`; exact name retained in `title`.
- Result: `violations: []` both with normal names and with a deliberately long model ID; no document horizontal overflow.

## 3. Source boundary and generated bundle

Commands:
`npm run generate:runtime`, `npm run generate:styles`, `npm run check:runtime`, `npm run check:styles`, `npm run check:actions`, `make frontend-build` (also invoked by `make test-frontend`).

Evidence:
- `final-merged-checks-and-build.log:5` `Runtime composition verified (159 sections, 13 lazy bundles)`.
- `final-merged-checks-and-build.log:13` `Stylesheet composition verified (167 sections)`.
- `final-merged-checks-and-build.log:298` `frontend bundle canary: OK (assets/main-BOio6BYe.js)`.
- `final-merged-checks-and-build.log:299` `Published 224 Vite assets...`.
- Original full output also retained in `frontend-build-and-checks.log`.

`git show --stat b8f1dfa4` lists only the four source/declared-generated paths above. No direct edit of `frontend/src/runtime/app-runtime.js` or committed `static/` sources; `static/settings.css` is generator output.

## 4. Existing checks/tests

- `make test-frontend` → `make-test-frontend.log:326`: `380 passed in 127.15s`; build canary `:252`, runtime `:259`, styles `:268`, i18n `:295`. This run was on the first merged head whose frontend source is identical to the final tree.
- Final merged tree: `npm run check:runtime`, `npm run check:styles`, `npm run check:actions`, `npm run typecheck:modules`, `make frontend-build` → `final-merged-checks-and-build.log`, exit 0.
- Real-browser layout/geometry test → `playwright-layout-check.log:120`: `1 passed`.
- Existing provider visual journeys → `visual-provider-identity.log:13`: `3 passed`.
- Provider Node contracts → `provider-node-tests.log`: `17 / 17 pass`.
- Focused Python provider/settings contracts → `provider-python-tests.log:3`: `Verification passed: 3 files executed`.
- Focused tests for the final `main` merge → `merged-backend-tests.log:3`: `Verification passed: 4 files executed`.

Incidental environment findings:
- `/bin/sh` lacks `set -o pipefail`; evidence commands that used `tee` were rerun through `/bin/bash -o pipefail`.
- `/usr/local/bin/chrome-headless-shell` failed with `Invalid file descriptor to ICU data received` under the installed Playwright. The repository's `chromium_env.chromium_executable()` path and `/opt/chrome/chrome` both launched successfully; visual tests used the former. No product workaround was needed.
- A first attempt at hiding the row-action lane with `pointer-events:none` made the existing row-probe visual test fail because it hovers the whole `<tr>`. The reveal selector was corrected to `.stg-mx-row:hover .stg-mx-rowacts`; the existing visual test then passed.
