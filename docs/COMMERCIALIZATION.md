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

### 3. Rust-first offline licensing authority (`packages/tofu-licensing/`)

Per the 2026-11-30 Rust-first backend decision, commercial tier evaluation and
cryptographic license verification live in `packages/tofu-licensing/` with schema
authority at `contracts/commercial_entitlements_v1.schema.json`:

- **Cryptographic format:** `tofu.license.v1.<base64url_payload>.<base64url_ed25519_sig>`
  verified offline with `ring::signature::ED25519` over a domain-separated signing
  input (`tofu.license.v1\n<base64url_payload>`).
- **Offline-first with explicit grace period:** desktop users and air-gapped
  university lab servers verify entitlements with zero phone-home requirement.
  Expired tokens remain active inside `[expires_at, grace_until]` with status
  `grace_period` so work in progress is never interrupted mid-deadline; past
  `grace_until`, evaluation fails closed to `community` preview entitlements.
- **Multi-user safe:** every payload binds an explicit `subject.owner_user_id` and
  optional `subject.tenant_id`, plus `seats` and `max_devices` (preserving
  [`ENTERPRISE_EVOLUTION.md`](ENTERPRISE_EVOLUTION.md)).
- **No hardware-based limits:** commercial entitlements are explicit license policy,
  never CPU/RAM/RSS probes (preserving [`RESOURCE_CONTROL.md`](RESOURCE_CONTROL.md)).
- **Immediate fulfillment CLI:** `tofu-license` (`keygen`, `mint`, `verify`,
  `entitlements`) lets the owner mint signed licenses immediately for Paddle,
  Stripe, Creem, institutional invoices, or domestic redeem-code orders.

### 4. First-minute conversion architecture

- **Office World (`#/world`) empty state** (`frontend/src/features/world/app.ts`,
  `world.ts`): instead of a dead text notice, clean empty state offers direct
  one-click actions to activate the AI Office (Global Router), open Paper & Research
  Studio, or connect existing AI subscriptions. Load failures retain the explicit
  Retry path without hiding diagnostics.
- **Classic Welcome Studio Launchpad (`#welcome`)** (`index.html`,
  `frontend/src/application-shell/studio-launchpad.ts`,
  `frontend/src/styles/application/40-welcome-studio-launchpad.css`): surfaces the
  four flagship commercial entry points (AI Virtual Office, Paper & Research Studio,
  Deliverable Starter, Multi-Subscription & Devices) using shared design-system
  tokens across all themes and locales.
- **Public web conversion funnel:** standalone deployable bilingual landing page at
  `site/index.html` (EN/ZH + USD/CNY toggle, pricing ladder, verification proof)
  paired with Studio-first `README.md` and `README_CN.md`.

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

- Rust authority & Ed25519 signing/verification/grace/tamper/entitlement tests:
  `cargo test --offline -p tofu-licensing`
- Office World launchpad & failure-path tests:
  `npx vitest run frontend/src/features/world/app.test.ts`
- Studio Launchpad unit tests + full frontend/i18n/token/action gates:
  `npm run check:frontend`
