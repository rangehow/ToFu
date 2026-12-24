# Developing Tofu

This repository is developed by language models. Optimize every change for
unambiguous ownership, bounded discovery, machine-checkable contracts, and
small verification loops.

## Start here

1. Read [AGENTS.md](AGENTS.md).
2. Use [docs/README.md](docs/README.md) and [docs/PACKAGE_MAP.md](docs/PACKAGE_MAP.md) to find the domain owner and contract.
3. Inspect one bounded batch with `rg`/`rg --files` (or `git ls-files`/`git grep`); do not dump the repository.
4. Run the smallest test that describes the behavior before editing.

Contracts and domain maps are authoritative. README files explain entry points;
they never redefine protocol fields or implementation rules.

## Architecture rules

- One concept has one owner. Do not add fallback state machines, transports,
  repositories, configuration merge policies, or error taxonomies.
- Authentication and authorization are decided once at middleware boundaries,
  default deny. User identity is an explicit service/repository parameter.
- Routes parse HTTP and call application services. They contain no SQL and no
  durable business transaction logic.
- Application services depend on repository protocols and semantic storage
  operations. Only the storage sidecar contains backend-specific SQL.
- Request handlers are stateless. Session state belongs to a declared store
  with a lifecycle and disposal path.
- Frontend domain behavior is TypeScript under `frontend/src/`. Retained
  runtime sections only inject ambient UI dependencies and must shrink.
- Failure behavior is part of the contract: preserve typed errors, rollback,
  idempotency, cancellation, retries, and user-visible recovery.
- Compatibility code is not a default. When an old surface is retired, remove
  its route, client, fallback, tests, and documentation in the same change.

Every new or substantially changed module starts with a short responsibility
header naming its inputs, outputs, owner boundary, and dependencies.

## Generated files

Never hand-edit generated artifacts. Edit their source and run the owner:

| Artifact | Source | Command |
|---|---|---|
| `frontend/src/runtime/app-runtime.js` | `frontend/src/runtime/sections/` | `npm run generate:runtime` |
| `static/styles.css`, `frontend/src/styles/settings/settings.generated.css` | `frontend/src/styles/` | `npm run generate:styles` |
| Settings panels | `frontend/src/settings-panels/` | `npm run generate:settings-panels` |
| Runtime action catalog | action source modules | `npm run generate:actions` |
| UI navigation targets | nav source modules | `npm run generate:ui-nav` |
| i18n contract, language module, locale delivery JSON | `frontend/src/i18n/languages.json`, `frontend/src/i18n/locales/` | `npm run generate:i18n` |
| Note presentation registry | system-note source modules | `npm run generate:note-presentation` |
| Vendor browser assets | `scripts/frontend_vendor_assets.mjs` | `npm run generate:vendor` |
| Rust/TS/Kotlin/Swift/C/JSON contract artifacts & golden fixtures (153 files) | `contracts/` | `make contracts` |
| `docs/PACKAGE_MAP.md` | `packages/**/Cargo.toml` | `make package-map` |
| `docs/crate_guides_baseline.json` | crates without an owner guide | `make package-map-baseline` |
| `docs/stale_paths_baseline.json` | stale-path report | `make docs-paths-baseline` |

Checks use the corresponding `check:*` command or `make contracts-check` /
`make package-map-check` / `make docs-paths-check` and fail on stale output.

Generated Rust lives beside its consumer as
`packages/*/src/generated_*.rs` (or `*_generated.rs` where the name predates
the convention) and is produced by `tofu-xtask`, which passes its output
through `rustfmt` before writing. Do not patch a generated Rust file or its
TypeScript consumer by hand.

Product copy is authored only in the source locales
(`frontend/src/i18n/locales/{zh,en}.json`). After adding or editing source
copy, follow [`frontend/src/i18n/AGENTS.md`](frontend/src/i18n/AGENTS.md):
derived locales are translated from both sources with glossary terminology and
an independent review, and `npm run check:i18n` fails until every derived
locale is complete and current.

The source locales also feed a dead-key scan,
`scripts/check_i18n_dead_keys.mjs --fail`, wired into `check:i18n` /
`check:frontend`. It flags catalog keys not referenced anywhere in
`frontend/src` (accounting for dynamic-prefix families such as
`t('swarm.phase.' + phase)` via an allowlist). Run it with `--json` to list
dead keys for a pruning pass.

## Change workflow

1. State the invariant and the current owner.
2. Reproduce the failure at the smallest semantic boundary.
3. Fix the owner, not each symptom site.
4. Delete the superseded path and migrate callers in the same increment.
5. Update the machine-readable contract first, then regenerate consumers.
6. Update the authority document and delete any document made historical.
7. Verify with the test ladder below.

Do not encode incident IDs, dates, screenshots, or one-off production stories
as the architecture. Tests should name the durable outcome and failure
semantics. Git history is the incident archive.

## Test ladder

All 50 first-party crates (49 under `packages/` plus `plugins/tofu-trading`)
live in one unified root Cargo workspace (`Cargo.toml` + `Cargo.lock`):

```bash
# Quick check for core workspace crates
make test

# Smallest relevant test in its owning crate
cargo test --locked --offline -p tofu-core-rs --test engine_resident_serve

# Current generated frontend graph & unit tests
npm run check:frontend
npm run test:unit

# Native HTTP, storage, and process recovery suites
make -k test-api
make -k test-storage
make -k test-chaos

# Formatting, lints, workspace locks, docs/maps/contracts, and full workspace tests
make ci
```

`make -k` continues independent targets after a failure and still returns a
failing exit status. Use `cargo test --locked --offline -p <crate>` for
case-level debugging. Follow the local verification policy in
[docs/RUST_BUILDS.md](docs/RUST_BUILDS.md).

## Documentation lifecycle & automated hygiene gates

Documentation describes the running system. Completed plans, audit snapshots,
incident reports, migration diaries, and duplicated tutorials are deleted after
their still-valid invariants move into an authority document. Git history is
the archive.

Three lightweight structural gates run in `make ci` (no subjective prose or
length policing):

- `make package-map-check` — verifies `docs/PACKAGE_MAP.md` matches live
  `packages/**/Cargo.toml` manifests, every first-party crate has an owner guide,
  and every `pub mod` in remaining mixed-tail crates is named in its `AGENTS.md`.
- `make docs-paths-check` — verifies backticked repository paths in `docs/**/*.md`
  and all tracked `AGENTS.md` files resolve to tracked files/directories, every
  scanned Markdown file has balanced code fences, and `docs/catalog.json` has
  no missing or duplicate entries.
- `make contracts-check` — verifies all 153 generated contract artifacts match
  their machine-readable sources under `contracts/`.

## Before handoff

- Relevant focused tests pass.
- Generated artifacts and contracts are current (`make contracts-check`).
- `make package-map-check` and `make docs-paths-check` pass cleanly.
- No second authority or hidden compatibility branch was introduced.
- Error, cancellation, idempotency, ownership, and rollback behavior remain
  explicit and tested.
- The final report distinguishes verified results from any unrun broad gate.
