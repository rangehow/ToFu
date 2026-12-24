# Open-Source Release & Sync Workflow

Authority record for how ToFu Studio maintains a clean, permanent, zero-leakage
MIT Open Core repository at `github.com/rangehow/ToFu` alongside commercial
Pro / Research Lab licensing and automated Rust/desktop/mobile releases.

## Problem

Legacy publication relied on regex-rewriting a private snapshot and
reconstructing a rewritten Git DAG. Now that public core carries zero internal
host literals or Python-era scaffolding (see [`PUBLIC_CORE.md`](PUBLIC_CORE.md)),
regex rewriting is retired — while local development still happens across
isolated worktrees (`tofu-project-cli land`) that must pass open-core hygiene,
contract, and packaging gates before reaching public `main` or a `v*` release tag.

## Decision

### 1. Single Open-Core authority + verified public release workflow

- Local development runs in isolated Git worktrees landed cleanly onto `main`
  via `tofu-project-cli land <branch> --into <checkout>`
  (`docs/modules/project_integration.md`).
- Publishing to `github.com/rangehow/ToFu` (or mirroring to a public remote in
  a dual-repo setup) runs standard fast-forward Git pushes (`git push origin main`
  and `git push origin v<VERSION>`) or a single linear fast-forward commit
  (`git commit-tree HEAD^{tree} -p origin/main`) when squashing internal lane
  history — never force-pushing `origin/main` and never writing tokens into
  `.git/config`.
- Before pushing or tagging a public release, enforce four fail-closed gates:
  1. Required release, site, and workflow assets exist (`VERSION`, `CHANGELOG.md`,
     `site/index.html`, `site/lab-brief.html`, `.github/workflows/ci.yml`,
     `.github/workflows/release.yml`, `.github/workflows/desktop.yml`,
     `.github/workflows/hot-data.yml`, `.github/workflows/build-android-apk.yml`),
     and `VERSION` matches the top release entry in `CHANGELOG.md`.
  2. Tracked tree hygiene scan blocks secrets (PATs, API keys, private PEM
     blocks, `.env`, `data/licensing/issuer_key.json`) as well as internal
     company/cluster literals and scratch audit directories.
  3. Exported-tree / workspace quality gates pass (`scripts/release_open_gates.sh`,
     `make fmt`, `make clippy`, `make docs-paths-check`, `make contracts-check`,
     `make package-map-check`, `make guardrails-check`, `make test-full`,
     `make test-frontend`, `make test-sdk`).
  4. Packaging and mobile verification fixtures pass (`node --test
     tests/windows_desktop_packaging.test.cjs tests/android_apk_verification.test.cjs`).

### 2. Automated GitHub Actions pipelines

Once pushed to `origin/main` or tagged `v<VERSION>`, GitHub Actions builds,
verifies, and publishes all public distribution artifacts automatically:

| Trigger | Workflow | Result |
|---|---|---|
| Push to `main` / PR | [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) | Runs workspace gates (`check-rust-locks`, `architecture`, `rustfmt`, `package-map`, `docs-paths`, `contracts`), parallel Rust suites, frontend + SDK suites, coverage floor, `packaging-checks` (desktop/APK scripts), and `ios-core` (`swift test --package-path ios`). |
| Tag `v*` / manual dispatch | [`.github/workflows/release.yml`](../.github/workflows/release.yml) | Builds the canonical frontend delta archive once (`frontend` job via `scripts/package_release.sh`), compiles LTO multicall server/CLI archives for Linux (`x86_64`/`aarch64` static musl + `x86_64` gnu), macOS (`arm64`/`x86_64`), and Windows (`x86_64`), assembles/signs `release-manifest.json` + `model-catalog-bundle.json`, renders Homebrew/Scoop descriptors (`scripts/gen_package_manifests.sh`), uploads to GitHub Releases, and mirrors to Cloudflare R2 / S3 when `vars.TOFU_R2_BUCKET` is set. |
| Tag `v*` / desktop path pushes / dispatch | [`.github/workflows/desktop.yml`](../.github/workflows/desktop.yml) | Builds and smoke-verifies native desktop installers/bundles (Linux `.tar.gz`, macOS `.dmg`, Windows Inno Setup `.exe`) via `scripts/build_desktop_bundle.sh` and uploads verified `Tofu-*` assets to GitHub Release `v<VERSION>`. |
| Hot-data changes on `main` / dispatch | [`.github/workflows/hot-data.yml`](../.github/workflows/hot-data.yml) | Builds, Ed25519-signs, verifies, and publishes `model-catalog-bundle.json` to the dedicated `data-v1` prerelease tag (and optional R2 mirror) without cutting a binary release. |
| Android changes / tag `v*` / dispatch | [`.github/workflows/build-android-apk.yml`](../.github/workflows/build-android-apk.yml) | Builds and verifies Android debug/release APKs via `scripts/verify_android_apk.mjs`. |

The static landing page (`site/index.html`) and printable Research Lab brief
(`site/lab-brief.html`) ship with `site/wrangler.toml` and `site/vercel.json`
for static hosting alongside `contracts/commercial_offers_v1.json`
(`site/offers.generated.js`).

### 3. Commercial separation boundary

- **In public MIT repo (`github.com/rangehow/ToFu`):** core Rust runtime,
  Studio UI, pure-Rust offline verifier and `tofu license` operator CLI
  (`packages/tofu-front-rs/host/src/licensing/`), `/admin` local issuer UI, and
  static site (`site/`). Only the **public** Ed25519 key
  (`TOFU_DISTRIBUTION_PUBLIC_KEYS` at compile time, wired via GitHub Repository
  Variable `vars.TOFU_DISTRIBUTION_PUBLIC_KEYS` in `release.yml` and
  `desktop.yml`) ships in commercial builds; source builds without that variable
  remain unrestricted `self_hosted`. Keep payment credentials, the issuance
  ledger, account bindings, and subscriber content off the public site and out
  of the distribution.
- **Strictly local / never committed:** the operator's Ed25519 signing private
  key (`~/.tofu-issuer/licensing/issuer_key.json` or `data/licensing/issuer_key.json`,
  `0o600`, gitignored).
- **Optional private overlay repo:** holds bespoke enterprise SSO / private IM
  overlays packaged via `tofu.bundles` ([`PUBLIC_CORE.md`](PUBLIC_CORE.md))
  without forking Open Core.

## Alternatives considered

1. **Force-pushing raw internal lane/worker history to `origin/main`.**
   Rejected: breaks existing clones and pollutes the public commit graph with
   internal automated repair/merge commits.
2. **Keeping legacy regex-rewriting exports.**
   Rejected: unnecessary once internal literal debt is cleaned at the source,
   and risks silent behavioral divergence between local code and public releases.

## Verification

- `make docs-paths-check`
- `make contracts-check`
- `make package-map-check`
- `make guardrails-check`
- `node --test tests/windows_desktop_packaging.test.cjs tests/android_apk_verification.test.cjs`
- `scripts/release_open_gates.sh <candidate-checkout-dir>`
