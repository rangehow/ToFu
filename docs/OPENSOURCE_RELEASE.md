# Open-Source Release & Sync Workflow

Authority record for how ToFu Studio maintains a clean, permanent, zero-leakage
MIT Open Core repository at `github.com/rangehow/ToFu` alongside commercial
Pro / Research Lab licensing and automated desktop/website releases.

## Problem

Legacy publication relied on `export.py` regex-rewriting a private snapshot and
reconstructing a rewritten Git DAG. Now that public core has zero internal host
literals (`tests/meta/test_public_core_boundary.py` passes with empty debt),
regex rewriting is retired — while local development still generates high-volume
isolated lane merges and internal worker commits that should not pollute public
commit history or require force-pushing `origin/main`.

## Decision

### 1. Single Open-Core authority + linear fast-forward public sync (`scripts/oss_publish.py`)

- Local development continues normally in isolated lanes (`scripts/lane.py` +
  `scripts/git_land.py`) on local `main`.
- Publishing a milestone to `github.com/rangehow/ToFu` runs ONE fail-closed command:
  ```bash
  GITHUB_TOKEN=<scoped_pat> python3 scripts/oss_publish.py --push
  ```
- Before touching the remote, `scripts/oss_publish.py` enforces four hard gates:
  1. Required release & website assets exist (`VERSION`, `CHANGELOG.md`, `site/index.html`, `site/lab-brief.html`, `.github/workflows/deploy-site.yml`).
  2. Tracked tree secret scan blocks any PAT (`ghp_*`), API key (`sk-*`), private PEM block, `.env`, or `issuer_key.json`.
  3. `tests/meta/test_public_core_boundary.py` passes with zero internal literals.
  4. `tests/release/test_release_changelog_gate.py` verifies `VERSION` matches `CHANGELOG.md`.
- It then builds ONE clean fast-forward commit directly on top of `origin/main`
  (`git commit-tree HEAD^{tree} -p origin/main`) under `rangehow <rangehow@users.noreply.github.com>`
  using an ephemeral `GIT_ASKPASS` script (never writing tokens into `.git/config`)
  and pushes without force-pushing.

### 2. Automatic GitHub Actions release triggers

Once pushed to `origin/main`, GitHub Actions handles all public distribution with
zero manual packaging:

| Trigger | Workflow | Result |
|---|---|---|
| Any edit under `site/**` | `.github/workflows/deploy-site.yml` | Automatically deploys bilingual landing page (`site/index.html`) and printable Research Lab brief (`site/lab-brief.html`) to GitHub Pages (`https://rangehow.github.io/ToFu/`). |
| Incrementing `VERSION` + adding matching `CHANGELOG.md` section | `.github/workflows/build-desktop.yml` | Automatically builds macOS `.dmg`, Windows `Setup.exe`, and Linux `.tar.gz` installers and publishes GitHub Release `v<VERSION>`. |

### 3. Commercial separation boundary

- **In public MIT repo (`github.com/rangehow/ToFu`):** core runtime, Studio UI,
  pure-Rust offline verifier (`packages/tofu-licensing/`), `/admin` local issuer
  UI, and marketing site (`site/`). Only the **public** Ed25519 key
  (`TOFU_LICENSE_PUBLIC_KEYS`) ever ships in release environments.
- **Strictly local / never committed:** the operator's Ed25519 signing private
  key (`data/licensing/issuer_key.json`, `0o600`, gitignored).
- **Optional future private repo (`rangehow/tofu-enterprise-overlays`):** holds
  bespoke enterprise SSO / private IM overlays packaged via `tofu.bundles`
  ([`PUBLIC_CORE.md`](PUBLIC_CORE.md)) without forking Open Core.

## Alternatives considered

1. **Force-pushing 2,200+ raw local worker/lane commits to `origin/main`.**
   Rejected: breaks existing clones and pollutes the public commit graph with
   internal automated repair/merge bot commits.
2. **Keeping legacy regex-rewriting `export.py`.**
   Rejected: unnecessary once internal literal debt reached zero, and risks
   silent behavioral divergence between local code and public releases.

## Verification

- `python3 scripts/oss_publish.py --check`
- `PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q tests/meta/test_public_core_boundary.py tests/release/test_release_changelog_gate.py`
