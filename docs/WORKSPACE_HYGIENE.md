# Workspace hygiene

The repository is a source checkout, not a Python virtualenv or a scratch
directory. This page records what is source, what is retained data, what is
live user state, and where local residue was archived. It complements
[`README.md`](README.md) "Source, generated output and retained data".

## Source

Edit these trees:

- `packages/` — first-party Rust crates (see [`PACKAGE_MAP.md`](PACKAGE_MAP.md));
- `frontend/src/` — browser source and co-located TypeScript tests;
- `contracts/` — machine-readable wire and storage contracts;
- `docs/` — current-state authorities;
- `clients/` — public SDKs;
- the owning crate's test suite — retained cross-crate fixtures and Node harnesses;
- `scripts/` — generators and build/release tooling;
- `designs/`, `evaluations/`, `benchmarks/` — design/evaluation inputs.

`static/`, `frontend/src/runtime/app-runtime.js`, `frontend/src/**/*.generated.ts`
and `contracts/api_endpoint_index_v1.json` are generated outputs. Change their
source and run the named generator.

## Retained runtime data under `lib/`

`lib/` is no longer a Python package. The tracked files under it are retained
runtime data:

- `lib/model_info/` — model facts, media facts and token-unit facts;
- `lib/design_sys/` — design-system bibles;
- `lib/longform/` — venue/style/calibration data;
- `lib/token_counter/` — tokenizer vocabularies;
- `lib/motion_video/`, `lib/site_packs/`, `lib/skills/`, `lib/tools/` — retained
  assets or data used by their Rust owners.

Do not delete these to "clean up Python". Do not add a new Python module under
`lib/`.

## Live undo store

lib/.project_sessions/ is the current per-project undo/redo store used by
`packages/tofu-project/src/file_write_journal.rs`. It is durable user state, not
Python residue. It is intentionally gitignored and must not be moved, deleted
or committed. A project root gets its own `project_sessions` history directory;
the repository checkout is one such project.

## Local caches

These are reconstructible and may be deleted at any time:

- `__pycache__/`, `*.pyc`, `scripts/`, the owning crate's test suite;
- `.the test suite_cache/`, `.ruff_cache/`, `.hypothesis/`;
- `tofu_agent.egg-info/`;
- Rust `target/` and `packages/*/target/`;
- `node_modules/` (reinstall from the lockfile).

`make clean-caches` removes the Python-era caches only; it never touches
lib/.project_sessions, `data/`, `logs/`, `uploads/`, `output/` or a Rust
target directory. A Rust target is large and shared; delete it only when no
concurrent build is using it.

## Archive from 2026-12-07

The Python retirement left a local-only residue around the tracked data. On
2026-12-07 the following were moved to `data/legacy/2026-12-07/` (gitignored,
same filesystem):

- `venv/` — the retired Python virtualenv (former `.venv`);
- `root-scratch/` — `task.md`, `analyzer.py`, `sla_audit.{py,json}`,
  `sla_dashboard.csv`, `latency_chart.png`, and the two
  `ToFu-current-architecture-src-2026-12-04-*.zip` exports.

Also removed: 2,754 ignored `.pyc` files and 368 empty Python-era directories
under `lib/`, `packages/tofu-front-rs/host/src/routes/`, `packages/tofu-manager/`, `packages/tofu-agent-runtime/`, `packages/tofu-db/`,
`packages/tofu-execution-host/` and `packages/tofu-cli/`. lib/.project_sessions was kept.

Restore a moved item with:

mv data/legacy/2026-12-07/venv .venv
mv data/legacy/2026-12-07/root-scratch/<name> .
```

The archive is local to this checkout and is not part of Git. A fresh clone
does not contain it.

## Recurring check

git status --short                 # source changes only
git ls-files --others --ignored --exclude-standard 'lib/**' | grep -v '^lib/.project_sessions/'
```

The second command should print nothing outside the live undo store. If it
prints Python files, they are residue; move them to the archive or delete them
after confirming they are not a current tool's input.
