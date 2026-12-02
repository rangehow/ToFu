# ToFu commercialization and productization architecture

Authority record for ToFu's commercial positioning, Open Core vs Pro/Lab/Enterprise
packaging boundary, Rust-first offline licensing and entitlements contract
(`packages/tofu-licensing/`, `contracts/commercial_entitlements_v1.schema.json`),
first-minute Studio conversion surfaces, and 90-day go-to-market execution.

## Problem

ToFu already has production-grade capabilities that outperform single-chat wrappers
by a generation: a 2D live AI Virtual Office (`#/world`), an 11-stage
zero-hallucination paper and document pipeline with OpenAlex citation verification
and numeric provenance gates, layout-preserving PDF translation, Morph PPTX and
explainer video pipelines, multi-subscription aggregation with companion API credit
overflow, real-browser automation, multi-device Resource Fabric, and an existing
wallet/ledger/Stripe/Alipay/redeem-code billing foundation.

Historically, four structural defects blocked commercial conversion:

1. **Inverted public positioning.** `README.md` / `README_CN.md` framed ToFu as a
   stateless Python developer SDK (`pip install tofu-agent`), competing head-on in
   the lowest-willingness-to-pay developer market instead of leading with its
   distinctive Studio experience and verified deliverables.
2. **Dead first-minute surfaces.** A brand-new user landing on `#/world` saw an
   empty room with static copy and no action buttons; switching to `#welcome` showed
   six generic chat pills that hid ToFu's flagship capabilities.
3. **No commercial entitlement authority.** `lib/billing/` handled token-relay
   wallets, but desktop and self-hosted Pro / Research Lab deployments lacked an
   offline-verifiable license and tier-entitlement boundary.
4. **Unbounded engineering drift.** Rewriting working Python paths into Rust
   consumed schedule without advancing activation, retention, or revenue.

## Decision

### 1. Dual-engine product positioning (A + B)

ToFu commercializes as **ToFu Studio — Your 24/7 Local AI Office & Zero-Hallucination
Deliverable Studio**:

- **Acquisition engine (viral outer shell):** the live 2D AI Virtual Office
  (`#/world`), WeChat/Feishu/QQ/GitHub remote command via the Global Router,
  multi-subscription aggregation (ChatGPT, Claude, Gemini/Antigravity, Kimi +
  companion API credit overflow), and logged-in browser automation. High visual
  shareability keeps customer acquisition cost near zero.
- **Primary revenue wedge (first cash-flow engine):** the **Paper & Research
  Studio** (`lib/longform/documents/`, `lib/paper/`, `lib/research/`,
  `lib/pdf_translate/`, `lib/slides/`, `lib/motion_video/`). Academic researchers,
  PhD students, faculty, and R&D teams worldwide share one English-first, high-urgency
  workflow where hallucinated numbers or fabricated citations are fatal — a vertical
  frontier model vendors will not maintain per venue year.
- **Expansion & high-ACV ceiling:** solo/creator/consulting deliverable workflows
  (verified reports, Morph PPTX, explainer videos), **Research Lab / Team Private
  Editions** deployed on university GPU servers (annual institutional budgets), and
  vertical plugins (`plugins/tofu-trading/` pattern) + private enterprise overlays
  ([`PUBLIC_CORE.md`](PUBLIC_CORE.md)).

### 2. Open Core vs Commercial boundary

| Layer | Distribution | Contents |
|---|---|---|
| **Community (Open Core)** | Public repository (MIT) | `tofu-agent` runtime & SDKs, `tofu-search`, single-node workspace, local chat, single-provider routing, **full audit summaries & watermarked/limited previews** of deliverable pipelines |
| **Pro Studio** | Commercial license (`$29/mo`, `$199/yr` · `¥129/mo`, `¥899/yr`; launch Early Bird `$199` / `¥799`) | Clean watermark-free export across Paper/PDF/Slides/Video pipelines, full Office World customization, multi-subscription overflow routing, zero-config WeChat/Feishu/Telegram cloud relay, up to 5 Resource Fabric devices (BYOK = >90% software margin) |
| **Zero-Config Credit Packs (optional add-on)** | Top-up packs (`$15/$49/$99` · `¥49/¥199/¥499`) via existing `lib/billing/` wallet + Stripe/Alipay/redeem codes | Instant model access for non-technical users with no API key setup |
| **Research Lab / Team** | Annual license (`$2,900–$5,900/yr` · `¥19,800–¥49,800/yr`) | Air-gapped / intranet multi-user deployment (`AuthContext` + PostgreSQL), unlimited GPU/SSH Resource Fabric nodes, shared lab templates & citation corpora, 10–50 seats, priority support |
| **Enterprise Overlay** | Annual contract (`¥50k–¥300k/yr` or custom USD) | Private IM/SSO/gateway overlay bundle (`tofu.bundles`), custom compliance & SLA |

### 3. Rust-first offline licensing authority (`packages/tofu-licensing/` & `tofu-front-host`)

Per the 2026-11-30 Rust-first backend decision, commercial tier evaluation,
cryptographic license verification, owner-scoped persistence, and HTTP routes
live exclusively in Rust with schema authority at
`contracts/commercial_entitlements_v1.schema.json`:

- **Cryptographic format:** `tofu.license.v1.<base64url_payload>.<base64url_ed25519_sig>`
  verified offline with `ring::signature::ED25519` over a domain-separated signing
  input (`tofu.license.v1\n<base64url_payload>`).
- **Offline-first with explicit grace period:** desktop users and air-gapped
  university lab servers verify entitlements with zero phone-home requirement.
  Expired tokens remain active inside `[expires_at, grace_until]` with status
  `grace_period` so work in progress is never interrupted mid-deadline; past
  `grace_until`, evaluation fails closed to `community` preview entitlements.
- **Owner-scoped atomic persistence & O(1) exact-invalidation cache**
  (`packages/tofu-licensing/src/store.rs`, `LicenseStore`): stores each owner's
  signed token at `<data_dir>/licensing/owners/<owner_id>.json` (`0o600` on Unix,
  atomic temp-file + `sync_all` + `rename`) and loads trusted Ed25519 public keys
  from `TOFU_LICENSE_PUBLIC_KEYS` and `<data_dir>/licensing/public_keys.json`
  (plus `<data_dir>/licensing/revoked.json`). Evaluated `EntitlementReport`
  values are cached per `(owner_user_id, tenant_id)` keyed by exact file stamps
  `(owner_stamp, keys_stamp, revoked_stamp)` and `valid_through_unix`
  (`expires_at` / `grace_until` / `u64::MAX`), eliminating disk reads and
  Ed25519 re-verification on hot reads while invalidating immediately on any file
  change or grace/expiry boundary without tuning knobs.
- **Workstation seat enforcement (`packages/tofu-licensing/src/devices.rs`):**
  owner-scoped atomic `<data_dir>/licensing/devices/<owner_id>.json` (`0o600`),
  enforcing `max_devices` (`Community: 1`, `Pro: 5`, `Lab/Enterprise: unlimited`)
  with idempotent workstation heartbeats, fail-closed `409 device_seat_limit_reached`,
  and 1-click seat revocation.
- **Tamper-evident Deliverable Provenance Ledger & Studio Certificate
  (`packages/tofu-licensing/src/ledger.rs`):** append-only owner ledger
  `<data_dir>/licensing/ledger/<owner_id>.jsonl` with O(1) file-stamp-cached
  counters (`total_exports`, `clean_exports`, `preview_exports`, `by_kind`,
  `recent`) and `ring::digest::SHA256` provenance receipts plus machine-verifiable
  `tofu.studio-certificate/v1` certificates.
- **Native Rust HTTP API** (`packages/tofu-front-rs/host/src/routes/licensing.rs`):
  lazily initialized via `OnceLock<Arc<LicenseStore>>` on `NativeRoutes` (zero
  startup tax) and mounted at:
  - `GET/HEAD /api/v4/licensing/status` — owner-scoped full entitlement report +
    canonical USD/CNY plan catalog with deterministic `ETag` and `304 Not Modified`.
  - `GET/HEAD /api/v4/licensing/check?feature=<name>` — single-feature entitlement
    verdict with `ETag` / `304 Not Modified`.
  - `POST /api/v4/licensing/activate` — strict JSON `{ "token": "..." }`, rejects
    invalid/forged/mismatched/expired tokens fail-closed with RFC 7807 `422`
    problem codes before persisting.
  - `DELETE /api/v4/licensing/activate` — removes the owner's stored token and
    returns cleanly to `community`.
  - `GET/HEAD/POST/DELETE /api/v4/licensing/devices` — list, enroll/heartbeat
    (`409` on seat limit), and revoke workstation seats (`ETag` / `304`).
  - `POST /api/v4/licensing/export-gate` — authoritative export policy decision
    (`clean_export` vs `preview_only`) + atomic SHA-256 ledger receipt recording.
  - `GET/HEAD /api/v4/licensing/ledger` & `GET/HEAD /api/v4/licensing/certificate` —
    O(1) cached verified deliverable ledger and Studio Provenance Certificate
    (`ETag` / `304`).
- **Multi-user safe:** every payload and store lookup binds an explicit
  `subject.owner_user_id` and optional `subject.tenant_id`, plus `seats` and
  `max_devices` (preserving [`ENTERPRISE_EVOLUTION.md`](ENTERPRISE_EVOLUTION.md)).
- **No hardware-based limits:** commercial entitlements are explicit license policy,
  never CPU/RAM/RSS probes (preserving [`RESOURCE_CONTROL.md`](RESOURCE_CONTROL.md)).
- **Immediate fulfillment CLI:** `tofu-license` (`keygen`, `mint`, `mint-batch`,
  `verify`, `entitlements`, `quote`) lets the owner mint single or batch signed
  licenses and generate deterministic institutional Lab quotes immediately for
  Paddle, Stripe, Creem, university POs, or domestic redeem-code orders.

### 4. First-minute conversion & Studio Edition architecture

- **Office World (`#/world`) empty state & Studio Edition HUD**
  (`frontend/src/features/world/app.ts`, `hud.ts`, `world.ts`): clean empty state
  offers direct one-click actions to activate the AI Office (Global Router), open
  Paper & Research Studio, or connect existing AI subscriptions, while the walnut
  HUD displays a live Studio Edition pill jumping directly to `Settings → Edition`.
- **Classic Welcome Studio Launchpad (`#welcome`)** (`index.html`,
  `frontend/src/application-shell/studio-launchpad.ts`,
  `frontend/src/styles/application/40-welcome-studio-launchpad.css`): surfaces the
  four flagship commercial entry points (AI Virtual Office, Paper & Research Studio,
  Deliverable Starter, Multi-Subscription & Devices) with numbered editorial tags,
  glide affordances, and a direct Edition & License jump strip (`jumpToSetting('edition')`),
  lazy-loaded so it adds zero eager startup weight.
- **Lazy Artisanal Deliverable Export & Inline Unlock Gate**
  (`frontend/src/features/licensing/upgrade-gate.ts`, deferred
  `frontend/src/styles/application/41-commercial-gate.css`): wired on demand into
  Paper Studio bilingual PDF export (`frontend/src/features/paper/fulltext.ts`)
  and Slides Morph Editor export (`frontend/src/features/slides/view.ts`,
  `controller.ts`). Pro/Lab owners receive immediate clean export with a SHA-256
  provenance toast; Community users can continue with free preview or paste an
  offline Ed25519 license in-place without leaving their document (0 bytes added
  to `main.ts` or `static/styles.css`).
- **Settings → Edition & License (`edition`) commercial cockpit**
  (`frontend/src/features/settings/edition.ts`,
  `frontend/src/settings-panels/edition.html`,
  `frontend/src/styles/settings/17-edition-license.css`,
  `frontend/src/api/endpoint-registry/licensing.ts`): displays an editorial
  membership certificate hero, offline Ed25519 license activation vault, live
  USD/CNY 3-tier pricing gallery, 10-feature entitlement matrix, verified
  deliverable ledger with provenance certificate copy, active workstation seat
  manager, and an interactive Research Lab grant-quote builder. Lives strictly
  inside the lazy `settings` Vite chunk (zero bytes added to first-paint `main.ts`).
- **Startup first-paint optimization:** moving the `highlight.js` `sql` grammar
  from eager `frontend/src/vendor-runtime.ts` to the shared lazy chunk
  `frontend/src/hljs-lazy-langs.ts` reduced `frontend/src/main.ts` from
  `628.3 KiB` to `626.1 KiB` gzip (keeping strict `enforce` mode under the
  `628 KiB` ceiling while preserving on-demand SQL highlighting).
- **Zero-code Commercial Operations Console (`/admin`)**
  (`packages/tofu-licensing/src/admin.rs`,
  `packages/tofu-front-rs/host/src/routes/licensing.rs`,
  `frontend/src/admin/studio-console.ts`, `static/admin.html`):
  pure-Rust admin-scoped routes (`/api/v4/licensing/admin/{overview,init-key,mint,revoke,unrevoke}`)
  that let a solo founder initialize/rotate Ed25519 signing keys, mint single or
  batch (`1..=100`) Pro/Lab/Trial licenses, copy bilingual WeChat/email delivery
  scripts, export CSV code pools, monitor estimated ARR, and revoke/restore keys
  with zero CLI or coding required.
- **Zero-code Deployment Kit:** GitHub Pages auto-deploy workflow
  (`.github/workflows/deploy-site.yml`), Vercel/Cloudflare Pages configs
  (`site/vercel.json`, `site/wrangler.toml`), and 1-command HTTPS self-hosted /
  university lab cluster stack (`deploy/docker-compose.commercial.yml`,
  `deploy/Caddyfile`, `deploy/DEPLOY_GUIDE.md`).
- **Public web conversion & institutional sales kit:** standalone deployable
  bilingual landing page at `site/index.html` (EN/ZH + USD/CNY toggle, interactive
  4-tab Studio Showcase, Zero-Hallucination Diff Inspector, interactive Research
  Lab quote calculator) paired with a print-ready 1-page university procurement
  specification sheet at `site/lab-brief.html` and Studio-first `README.md` /
  `README_CN.md`.

## Alternatives considered

1. **Pure developer SDK monetization (`tofu-agent`).** Rejected: competes directly
   with vendor-subsidized coding CLIs and OSS agent frameworks where developer
   willingness to pay is compressed toward zero.
2. **Hosted multi-tenant generic chat SaaS as primary model.** Rejected: high upfront
   GPU/token burn, regulatory friction, and thin gross margins versus BYOK software
   licensing + optional credit top-ups (>85% blended margin).
3. **Pure-Python licensing module.** Rejected: violates the 2026-11-30 Rust-first
   backend rule; Rust + `ring` compiles to a single offline-verified library and CLI
   reusable by native desktop, server, and `tofu-cli`.
4. **Online-only DRM license checks.** Rejected: breaks offline desktop usage and
   air-gapped university lab clusters, creating support burden and buyer resistance.

## Verification

- Rust authority, `LicenseStore` O(1) cache & Ed25519 signing/verification/grace/tamper tests:
  `cargo test --offline -p tofu-licensing`
- Pure-Rust `tofu-front-host` `/api/v4/licensing/*` route tests (401 fail-closed, ETag/304, activate/deactivate, cross-owner isolation):
  `cargo test --manifest-path packages/tofu-front-rs/host/Cargo.toml --offline routes::licensing`
- Settings Edition & License panel, Setting-Jump, Studio Launchpad, Vendor lazy grammar, and Office World unit tests:
  `npx vitest run frontend/src/features/settings/edition.test.ts frontend/src/features/settings/setting-jump.test.ts frontend/src/application-shell/studio-launchpad.test.ts frontend/src/vendor-runtime.test.ts frontend/src/features/world/app.test.ts`
- Settings panels parity & hardware-policy meta gates:
  `PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q tests/frontend/test_settings_panels_parity.py tests/meta/test_hardware_never_limits_work.py`
- Strict production bundle budget (`<= 628 KiB` gzip) + Playwright Chromium boot canary:
  `npm run build:frontend`
