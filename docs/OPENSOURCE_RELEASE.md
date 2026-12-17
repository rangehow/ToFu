# Open-Source Release & Sync Workflow

Authority record for how ToFu Studio maintains a clean, permanent, zero-leakage
MIT Open Core repository at `github.com/rangehow/ToFu` alongside commercial
Pro / Research Lab licensing and automated desktop/website releases.

## Problem

Legacy publication relied on `export` regex-rewriting a private snapshot and
reconstructing a rewritten Git DAG. Now that public core has zero internal host
literals (the owning crate's test suite passes with empty debt),
regex rewriting is retired — while local development still generates high-volume
isolated lane merges and internal worker commits that should not pollute public
commit history or require force-pushing `origin/main`.

## Decision

### 1. Single Open-Core authority + linear fast-forward public sync (`scripts/`)

- Local development continues normally in isolated lanes (`scripts/` +
  `scripts/`) on local `main`.
- Publishing a milestone to `github.com/rangehow/ToFu` runs ONE fail-closed command:
  ```bash
  GITHUB_TOKEN=<scoped_pat> cargo run --locked --offline -p tofu-xtask -- --push
  ```
- Before touching the remote, `scripts/` enforces four hard gates:
  1. Required release & website assets exist (`VERSION`, `CHANGELOG.md`, `site/index.html`, `site/lab-brief.html`, `.github/workflows/`).
  2. Tracked tree secret scan blocks any PAT (`ghp_*`), API key (`sk-*`), private PEM block, `.env`, or `issuer_key.json`.
  3. the owning crate's test suite passes with zero internal literals.
  4. the owning crate's test suite verifies `VERSION` matches `CHANGELOG.md`.
- It then builds ONE clean fast-forward commit directly on top of `origin/main`
  (`git commit-tree HEAD^{tree} -p origin/main`) under `rangehow <rangehow@users.noreply.github.com>`
  using an ephemeral `GIT_ASKPASS` script (never writing tokens into `.git/config`)
  and pushes without force-pushing.

### 2. Automatic GitHub Actions release triggers

Once pushed to `origin/main`, GitHub Actions handles all public distribution with
zero manual packaging:

| Trigger | Workflow | Result |
|---|---|---|
| Any edit under `site/**` | `.github/workflows/` | Automatically deploys bilingual landing page (`site/index.html`) and printable Research Lab brief (`site/lab-brief.html`) to GitHub Pages (`https://rangehow.github.io/ToFu/`). |
| Incrementing `VERSION` + adding matching `CHANGELOG.md` section | `.github/workflows/` | Automatically builds macOS `.dmg`, Windows `Setup.exe`, and Linux `.tar.gz` installers and publishes GitHub Release `v<VERSION>`. |

### 3. Commercial separation boundary

- **In public MIT repo (`github.com/rangehow/ToFu`):** core runtime, Studio UI,
  pure-Rust offline verifier (`packages/tofu-front-rs/host/src/licensing/`), `/admin` local issuer
  UI, and marketing site (`site/`). Only the **public** Ed25519 key
  (`TOFU_DISTRIBUTION_PUBLIC_KEYS` at compile time) ships in commercial builds.
  Keep payment credentials, the issuance ledger, account bindings and subscriber
  content off the public site and out of the distribution.
- **Strictly local / never committed:** the operator's Ed25519 signing private
  key (`data/licensing/issuer_key.json`, `0o600`, gitignored).
- **Optional future private repo (`rangehow/tofu-enterprise-overlays`):** holds
  bespoke enterprise SSO / private IM overlays packaged via `tofu.bundles`
  ([`PUBLIC_CORE.md`](PUBLIC_CORE.md)) without forking Open Core.

## Alternatives considered

1. **Force-pushing 2,200+ raw local worker/lane commits to `origin/main`.**
   Rejected: breaks existing clones and pollutes the public commit graph with
   internal automated repair/merge bot commits.
2. **Keeping legacy regex-rewriting `export`.**
   Rejected: unnecessary once internal literal debt reached zero, and risks
   silent behavioral divergence between local code and public releases.

## Verification

- `python3 scripts/ --check`
- `PYTHONPATH=$PWD .venv/bin/python3 -m the test suite -q tests/ tests/`
