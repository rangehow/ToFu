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
- **Frontend & i18n generators / gates**: `check_frontend_parallel.mjs`
  (parallel runner for `check:frontend:fast` / `check:frontend`),
  `gen_i18n_contract.mjs`,
  `gen_system_note_presentation.mjs`, `gen_ui_nav_targets.mjs`,
  `update_runtime_actions.mjs`, `check_i18n_usage.mjs`, `check_i18n_dead_keys.mjs`,
  `check_frontend_tdz.mjs`, `check_style_tokens.mjs`, `check_lazy_runtime_bindings.mjs`,
  `check_runtime_reachability.mjs`, `check_conversation_renderer_boundaries.mjs`,
  `check_note_presentation_parity.mjs`, `frontend_bundle_canary.mjs`.
- **Release, lifecycle & sandbox helpers**: `release_open_gates.sh`,
  `release_server.sh`, `build_release_binaries.sh` (the audited build: artifacts
  plus the receipt that names the source revision, the cargo argv, `--locked`,
  every artifact sha256 and the byte binding under `verification`),
  `release_build_verify.cjs` (the ONE measurement of "are these bytes the
  compilation of this tree": distinctive prose literals from the binary's own
  package history plus the manager's embedded source fingerprint; `verify` exits
  `7`, `coverage` exits `33`, `derive` prints the literals), `deploy_receipt.sh` (the durable receipt: `begin`,
  `stage`, `restarted`, `smoke`, `confirm`, `fail`, plus `show`, `retry`,
  `verify-chain` and `reverify` as read-only/measurement verbs), `deploy_local.sh`
  (publishes, restarts, smoke-gates and confirms; every step runs in a named
  phase, so an aborted deploy records the phase it stopped in instead of leaving
  the receipt reading as in flight; the receipt says `failed` only when the
  published bytes are measured NOT serving and `unverified` otherwise, and its
  scratch root is proved, exported and re-proved after the restart instead of
  inherited), `supervisor_restart.sh` (`--status-file` records the accepted HTTP
  answer for the receipt),
  `manager_activation.sh` (proves the published manager is the executing one:
  `/proc/self/exe` digests only, a launch path is recorded but never evidence),
  `smoke_server.sh` (exit 78 = it could not run at all, e.g. an unusable
  `TMPDIR`; exit 1 = a check against the server failed),
  `package_extension.sh`, `verify_macos_dmg.sh`, `native-lifecycle-cli.sh`,
  `bootstrap_rootless_qemu.sh`, `rootless_egress_bridge.c`.

- **Benchmark runners** share `bench_wire.mjs` for prefix hashing and conversion
  of completion JSON to SSE. AutomationBench and Harbor also share its wire
  proxy. Their entry points own the listener and request policy. Run each of
  the three runners with `--self-test` to check the offline fixtures.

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

Deploy abort accounting — one command, no build and no restart. It drives the
shipped `deploy_local.sh`/`deploy_receipt.sh` against stubbed publish, restart and
smoke steps inside a throwaway project (ports 1/2, nothing published for real).
Among the cases: a restart that reaps the inherited `TMPDIR` (the 2026-12-13 run
that published, restarted and still recorded `failed`), a live bundle that cannot
be measured (`frontend-unmeasured`, exit 31, recorded `unverified`), and a smoke
gate that RAN and failed (`smoke.ran=true ok=false`), each checked against
`deploy_receipt.sh retry`'s exit status (0 re-run / 4 reverify / 5 nothing):

```sh
bash tests/deploy_local_abort_receipt.test.sh
```

The same file runs red against the pre-change scripts; its header names the
two-script `git show <rev>:scripts/...` overrides
(`DEPLOY_LOCAL_OVERRIDE`, `DEPLOY_RECEIPT_OVERRIDE`) that do it.

Audited-build publishing — `build_release_binaries.sh` builds the release
artifacts and writes `data/releases/build-<rev>-<server-sha>.json` (source
revision, the exact cargo argv, the `--locked` bit, every artifact sha256).
`deploy_local.sh --reuse-build <receipt>` publishes those bytes and re-hashes
them first; it refuses by name (`build-stale-source`, `build-artifact-mismatch`,
`build-not-locked`, `build-provider-mismatch`, `build-receipt-incomplete`,
`build-receipt-malformed`, `build-receipt-missing`, exits 20-27) instead of
rebuilding, because a build that was verified and a binary that ships must be the
same object. `--reuse-build` implies `--skip-frontend` — the audited tuple
includes the frontend bundle, so the bundle is asserted against the receipt's
digests (`frontend-bundle-mismatch`, 30) rather than rebuilt — which is why the
line below is complete as printed and must stay that way. Both commands are the
same one-liners:

```sh
./scripts/build_release_binaries.sh
./scripts/deploy_local.sh --reuse-build data/releases/build-<rev>-<sha>.json
```

The receipt names the tree the bytes were **compiled from**: `sourceRevision`,
`headAtStart`, `headAtFinish` and `sourceMovedDuringBuild` are all measured around
the compiler, never at receipt-writing time (on 2026-12-13 a build that started
on `be80504f6` got stamped `e1c01141f`, which landed mid-build, and no gate could
see it because the receipt and HEAD agreed). `--reuse-build` refuses such a
receipt by name — `build-source-moved` 32 when the two readings differ, and
`build-receipt-incomplete` 22 when it predates the readings — and the deploy
states `--source-revision` at publish time instead of letting the publisher
re-read HEAD.

`bash tests/deploy_local_reuse_build.test.sh` drives both in a throwaway git
project, red against the pre-change deploy via `DEPLOY_LOCAL_OVERRIDE`;
`bash tests/build_receipt_source_tree.test.sh` drives the builder alone with a
stub `cargo` that lands a commit mid-compile (red-first via
`BUILD_RELEASE_OVERRIDE=<pre-change builder>`).

The frontend bundle — `static/vite` is gitignored build output, so a complete
checkout can still have no servable UI. `frontend_bundle_digest.mjs` is the one
measurement (manifest digest + tree digest over the files the manifest reaches);
the deploy asserts it on every path that would serve it and refuses by name
(`frontend-bundle-missing` 28, `frontend-bundle-malformed` 29,
`frontend-bundle-mismatch` 30 — absent, unusable, or not the audited/served
bundle — and `frontend-unmeasured` 31 when the live request answered without a
body, which is NOT a mismatch), records `frontend.source: checkout` plus both
digests in the deploy receipt, and the smoke gate requires the page's module
script to be a chunk the served manifest names:

```sh
node scripts/frontend_bundle_digest.mjs --project . --path static/vite
bash tests/deploy_local_frontend_bundle.test.sh
node --test tests/server_smoke_gate.test.cjs
```

Restart status capture — same conditions (stubs on a scratch `PATH`, ports 1/2,
nothing built, published or restarted). It drives the shipped `deploy_local.sh`
end to end so a `200` that curl printed before dying still reaches a `verified`
receipt, and it fails if any `scripts/*.sh` `-w '%{http_code}'` capture puts an
`|| echo` fallback inside the substitution (the `200000` defect):

```sh
node --test tests/deploy_restart_status_capture.test.cjs
```

`DEPLOY_SCRIPTS_DIR=<copy of scripts/>` points it at a mutated copy, which is how
its header produces the red run. The gate's own accept/refuse matrix is
`packages/tofu-manager/tests/deploy_restart_gate.rs`
(`cargo test --locked --offline -p tofu-manager --test deploy_restart_gate`).
