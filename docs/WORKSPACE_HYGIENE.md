# Workspace hygiene

The repository is a Rust + TypeScript source checkout, not a Python virtualenv
or a scratch directory. This page records what is source, what is retained data,
what is live user state, and what local caches are safe to clean. It complements
[`README.md`](README.md) "Source, generated output and retained data".

## Source

Edit these trees:

- `packages/` — 49 first-party Rust crates in the unified root Cargo workspace (see [`PACKAGE_MAP.md`](PACKAGE_MAP.md));
- `plugins/` — optional first-party plugin crate (`plugins/tofu-trading/`);
- `frontend/src/` — browser source and co-located TypeScript tests;
- `contracts/` — machine-readable wire and storage contracts;
- `docs/` — current-state authorities;
- `clients/` — public TypeScript SDK (`clients/typescript/`);
- `tests/` — retained cross-crate fixtures and Node test harnesses;
- `scripts/` — Node frontend generators/guards and shell build/release helpers.

`static/`, `frontend/src/runtime/app-runtime.js`, `frontend/src/**/*.generated.ts`,
`packages/*/src/generated_*.rs`, and `contracts/api_endpoint_index_v1.json` are
generated outputs. Change their source and run the named generator (`make contracts`
or the `npm run generate:*` scripts).

## Retained runtime data under `lib/`

`lib/` is no longer a Python package. Tracked files under it are retained
runtime data and C/SQL assets consumed by Rust owners:

- `lib/model_info/` — model facts, media facts, inference defaults, and token-unit facts;
- `lib/design_sys/` — design-system bibles;
- `lib/motion_video/` — motion guide contracts and GSAP vendor asset;
- `lib/site_packs/`, `lib/skills/`, `lib/repo_map/` — retained pack/skill metadata and license;
- `lib/storage_authority_sql/` — PostgreSQL `tofu_worker_clock` C extension and SQL control files.

Do not delete these tracked assets, and do not add Python modules under `lib/`.

## Live undo store

The untracked `.project_sessions/` directory under `lib/` is the live per-project
undo/redo store used by `packages/tofu-project/src/file_write_journal.rs`. It is
durable user state (intentionally gitignored) and must not be moved, deleted, or
committed.

## Local caches

Reconstructible build and cache directories:

- Rust unified `target/` (never per-crate `packages/*/target/` or `Cargo.lock`);
- `node_modules/` (reinstall from `package-lock.json`);
- Stray Python-era caches (`__pycache__/`, `.pytest_cache/`, `.ruff_cache/`,
  `.hypothesis/`, `tofu_agent.egg-info/`).

`make clean-caches` removes stray Python-era caches only; it never touches the
live undo store, `data/`, `logs/`, `uploads/`, `output/`, or `target/`.

## Recurring checks

```sh
git status --short
make check-rust-locks
make package-map-check
make docs-paths-check
make contracts-check
```
