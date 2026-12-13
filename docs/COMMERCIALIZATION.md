# ToFu commercialization, product positioning, and China-market go-to-market architecture

Authority record for ToFu's unified product positioning, Self-Hosted vs Commercial
Distribution boundary, Rust-first offline licensing contract
(`packages/tofu-front-rs/host/src/licensing/`, `contracts/commercial_entitlements_v1.schema.json`),
and dual-track **China ToC + ToB** monetization architecture.

## Problem

ToFu already has a deep, unified 40-crate Rust platform (`39` workspace crates under
`packages/` + `plugins/tofu-trading`) with capabilities that single-chat wrappers
cannot replicate: an always-on 2D AI Virtual Office (`#/world`) driven via WeChat /
WeCom / Feishu / QQ / GitHub, an 11-stage zero-hallucination paper and deliverable
pipeline (OpenAlex/Crossref citation verification, numeric provenance gates,
official annual venue LaTeX checks, blind A/B adoption), column-preserving bilingual
PDF translation, editable Morph PPTX and narrated Motion explainer videos, real
logged-in browser automation, multi-subscription overflow routing, multi-device
Resource Fabric, and pure-Rust TofuDB + hybrid BM25/HNSW retrieval.

Four positioning and commercialization defects previously blocked clarity and conversion:

1. **Split personality ("two skins" stitched together).** Public messaging pitched
   "a 2D virtual company" and "an ACL/NeurIPS paper tool" side-by-side at equal
   weight. Developers and solo builders read the academic procurement framing and
   assumed ToFu was a student paper tool; researchers saw Git worktrees, 39 Rust
   crates, and virtual-office jargon and bounced.
2. **Self-hosted source builds were misclassified as restricted "Community Edition".**
   `LicenseStore::status` unconditionally fell back to `CommercialTier::Community`
   whenever no signed license token was stored — even for the repository author and
   developers building from source with no commercial distribution key configured.
   Locking pure-local MIT source features behind client-side preview walls alienates
   self-hosters and fails commercially in China.
3. **Western SaaS pricing copied directly into China ToC.** Pricing a BYOK personal
   tier at `¥129/mo` (`¥899/yr`) ignored Chinese individual willingness to pay in a
   market flooded with free/¥20 chatbots, while hiding China's highest-converting
   personal payment path: low-friction **on-demand sprint credit packs (`¥19/¥49`)**
   plus **affordable zero-config annual convenience (`¥199` early bird / `¥99` student)**.
4. **Blended ToC and ToB sales motions.** Individual software, credit top-ups,
   university lab direct procurement, and enterprise intranet overlays were mixed on
   the same surface instead of separated into clean, stage-appropriate funnels.

## Decision

### 1. Unified single-sentence positioning (no split personality)

**ToFu —「数据不出本地、交付逐项可溯源」的 24/7 私有 AI 团队工作台**
(*Local-First AI Workforce & Verified Deliverable Platform*)

> **One-line pitch (ZH):** 不把数据交出去，不让 AI 瞎编——把你的电脑与现有算力，变成一支在微信 / 企微 / 飞书里随时派活、交付物逐项可溯源的 24/7 私有 AI 团队。
> **One-line pitch (EN):** Keep your data local and your deliverables verifiable — turn your machines and existing AI subscriptions into a 24/7 private AI team commanded from WeChat, WeCom, Feishu, or desktop.

All capabilities now sit in **one coherent two-layer product hierarchy** instead of a
flat feature supermarket:

| Layer | Role in positioning | Core capabilities |
|---|---|---|
| **Core Platform (What ToFu is)** | **Execution Sovereignty** — your own always-on private AI team | Global Router → Project Leads → isolated Git-worktree Workers (`#/world`), WeChat/WeCom/Feishu/QQ/GitHub remote command, real logged-in browser bridge, multi-subscription overflow routing (domestic Coding Plans + global subscriptions), multi-device Resource Fabric, pure-Rust single-binary local runtime (`TofuDB` + `tofu-sql-authority`) |
| **Flagship Vertical Packs (What ToFu ships)** | **Verified Deliverables** — hard-gated, auditable outputs | **Academic & Research Studio** (11-stage zero-hallucination paper pipeline, OpenAlex/Crossref PID audit, numeric provenance, bilingual PDF relayout), **Executive & Consulting Deliverables** (verified research reports, editable Morph PPTX, narrated Motion explainer videos, podcasts) |

Engineering architecture facts (unified Rust workspace, TofuDB WAL/B+Tree, zero
Python dependency) are positioned as **ToB trust & deployment advantages** (single
offline binary for air-gapped university clusters and domestic信创 Linux intranets),
not ToC hero headlines.

### 2. Self-Hosted vs Commercial Distribution boundary

The repository keeps a clean, honest separation between **source self-hosting** and
**official commercial distributions**:

- **Source checkout / Self-Hosted (`SelfHosted`, default when `TOFU_LICENSE_PUBLIC_KEYS` is unset):**
  - Evaluates to `tier: "self_hosted"`, `status: "self_hosted"`, `max_devices: null`
    (unlimited), and **all local features `AccessDecision::Allowed`**.
  - Never brands the project author, contributors, or self-hosting developers as
    "Community Edition", never caps local workstations to 1, and never pops export
    paywalls — even after initializing an operator Ed25519 issuer key in `/admin`
    (`data/licensing/issuer_key.json` + `public_keys.json`).
  - Explicitly activating a signed token still verifies and displays that commercial
    tier for end-to-end testing; removing the stored token cleanly returns to
    `SelfHosted`.
- **Official Commercial Distribution (`TOFU_LICENSE_PUBLIC_KEYS` set at build/deploy time):**
  - Enforces Ed25519 offline tier evaluation (`community` / `pro` / `lab` / `enterprise`).
  - Commercial value is anchored in **managed convenience, continuous updates,
    cloud relay/tunneling, institutional governance, and private overlays** — never
    artificial hostility against open-source users.

### 3. China-market monetization architecture: ToC vs ToB

In the Chinese application market, **pure chat is free** and **client-side paywalls on
MIT source code do not convert**. Monetization splits into two clear tracks that feed
each other via bottom-up PLG:

#### Track 1 — China ToC: How to sell to individuals (省心 + 按需冲刺，低门槛破冰)

Chinese individual buyers (graduate researchers, medical/academic staff, indie
developers, solo consultants, knowledge creators) resist high BYOK subscriptions
(`¥129/mo`), but convert reliably on **two concrete impulses**:
1. **Zero-setup convenience (买省心):** no server purchase, no ICP domain/webhook
   setup, no Rust compilation, no broken API proxy — scan WeChat/WeCom/Feishu to
   command home/office machines immediately, with pre-packaged desktop updates and
   maintained venue/slide templates.
2. **Deadline-driven sprint packs (买结果、不绑年费):** before a conference deadline,
   thesis defense, or quarterly executive deck, users gladly pay `¥19` or `¥49` once
   to finish a verified deliverable with zero key configuration.

| ToC SKU | China Pricing | Global Pricing | What the buyer actually pays for |
|---|---|---|---|
| **开源自建版 (`SelfHosted`)** | **¥0 永久完整** | **$0 forever** | GitHub MIT source build, unrestricted local runtime & SDK — growth engine for stars, tutorials, and word-of-mouth |
| **按需冲刺加油包 (Credit Sprint Packs)** | **¥19 体验 / ¥49 论文冲刺 / ¥199 深度交付** | **$5 / $15 / $49** | **Primary ToC ice-breaker.** Zero API-key setup via built-in `packages/tofu-business-domains/` wallet + WeChat Pay / Alipay / redeem codes; ready for compliant domestic models + multimodal rendering |
| **个人省心版 (`Studio Pro`)** | **¥39/月 · ¥299/年（早鸟 ¥199/年 · 学生认证 ¥99/年）** | **$19/mo · $149/yr（Early Bird $99/yr）** | Official one-click desktop installer & auto-update, zero-config WeChat/WeCom/Feishu cloud relay, encrypted multi-device tunneling (up to 5 machines), maintained annual venue & slide recipes, clean publication exports & SHA-256 receipts, BYOK zero token markup |

**China ToC acquisition & conversion funnel:**
- **Top of funnel (Xiaohongshu / Bilibili / Zhihu / WeChat Channels):** never lead
  with crate counts. Ship visual before/after demos on two viral hooks:
  1. *Remote AI team hook:* commanding a 2D local AI office from WeChat while away
     from your desk and receiving finished code/reports/decks.
  2. *Zero-hallucination deadline hook:* side-by-side raw chatbot (fabricated
     citations & wrong table numbers) vs ToFu hard-gated LaTeX + bilingual PDF +
     defense Morph PPTX.
- **Checkout & fulfillment:** automated code-pool delivery on Afdian / WeChat Shop /
  built-in Alipay & WeChat Pay wallet (`packages/tofu-business-domains/`) + `/admin`
  batch CSV minting for immediate 24/7 fulfillment.

#### Track 2 — China ToB: How to sell to institutions & companies (合规、专票、私有化、免折腾)

Chinese institutions and enterprises do not buy SaaS subscriptions casually; they buy
**data sovereignty, intranet compliance, turnkey deployment, formal VAT invoices
(增值税专票), and budget-compliant procurement packages**. ToFu's pure-Rust,
zero-Python single binary is a decisive deployment advantage on university GPU
clusters and domestic Linux intranets (麒麟 / 统信 / Ubuntu / CentOS).

| ToB Tier | Target Buyer | China Pricing (Budget-Aligned) | Global Pricing | Core Commercial Deliverable |
|---|---|---|---|---|
| **Tier 1: 高校课题组 / 重点实验室版 (`Research Lab`)** | University PIs, AI/CS/Medical labs, hospital research departments | **¥19,800/年**（25 席 · 折合 ¥66/人/月）<br>院系版 **¥49,800/年**（100 席）<br>增购席位 ¥590/席/年 | **$2,900/yr** (25 seats, +$89/seat/yr) | **Sized directly inside China's small-amount direct-procurement threshold (免招投标直采红线)** for research grants (科研经费 / 软件与技术服务费). Air-gapped Ed25519 offline license, unlimited lab GPU/SSH nodes, multi-user PostgreSQL isolation, shared local DeepSeek/Qwen & venue corpora, SHA-256 academic provenance ledger, 1-page printable procurement brief (`site/lab-brief.html`), VAT invoice & onboarding assistance |
| **Tier 2: 团队私有版 (`Team Private`)** | Tech R&D teams, investment research, consulting & legal boutiques (30–100 seats) | **¥58,000/年起**（或标准买断 + 20%/年维保） | **$8,900/yr+** | Private intranet deployment, native **WeCom (企业微信) / Feishu (飞书)** command-room integration, unified internal model gateway & cost/audit ledger, role-scoped workspaces, pure-Rust single-binary offline delivery |
| **Tier 3: 企业定制 Overlay 版 (`Enterprise Overlay`)** | Mid-to-large enterprises, institutes, regulated teams | **¥120,000–¥300,000/项目起** | Custom annual contract | Bespoke private overlays delivered via `tofu.bundles` ([`PUBLIC_CORE.md`](PUBLIC_CORE.md)): internal SSO/LDAP, DingTalk/private IM adapters, internal knowledge-base/MCP connectors, domestic信创 Linux offline packaging, SLA & acceptance support — zero fork of core |

**China ToB sales motion (bottom-up PLG → top-down direct procurement):**
1. **Bottom-up seeding in universities:** students adopt the free/student edition for
   group-meeting PDF translation, defense decks, and pre-submission citation audits.
2. **Frictionless PI conversion:** once a PI sees zero-hallucination audits and
   on-premise GPU consolidation, send the 1-page reimbursement spec
   ([`site/lab-brief.html`](../site/lab-brief.html)) + a 14-day 25-seat offline pilot
   key minted in 1 click from `/admin`.
3. **Enterprise expansion:** convert engineering/consulting teams already running
   WeCom/Feishu into private deployments using single-binary offline install +
   `tofu.bundles` overlays without touching core.

### 4. Rust-first offline licensing authority (`packages/tofu-front-rs/host/src/licensing/`)

Commercial tier evaluation, cryptographic license verification, owner-scoped
persistence, and HTTP routes live exclusively in Rust with schema authority at
`contracts/commercial_entitlements_v1.schema.json`:

- **Cryptographic format:** `tofu.license.v1.<base64url_payload>.<base64url_ed25519_sig>`
  verified offline with `ring::signature::ED25519` over a domain-separated signing
  input (`tofu.license.v1\n<base64url_payload>`).
- **Distribution enforcement boundary (`packages/tofu-front-rs/host/src/licensing/store.rs`):**
  - `LicenseStore::from_env` reads `TOFU_LICENSE_PUBLIC_KEYS`.
  - When `static_public_keys` is empty (source build / self-hosted host), owners with
    no stored license evaluate to `CommercialTier::SelfHosted` /
    `LicenseStatus::SelfHosted` (`max_devices: None`, all features `Allowed`).
  - When `static_public_keys` is non-empty (commercial distribution), owners with no
    stored license evaluate to `CommercialTier::Community` /
    `LicenseStatus::CommunityDefault`, while valid tokens activate `pro` / `lab` /
    `enterprise` with a deadline-safe `grace_period` window (`[expires_at, grace_until]`).
- **Owner-scoped atomic persistence & O(1) exact-invalidation cache**
  (`store.rs`, `devices.rs`, `ledger.rs`, `admin.rs`):
  - Per-owner files under `<data_dir>/licensing/` (`0o600`, atomic temp + `sync_all` + `rename`).
  - O(1) memory cache keyed by exact file `(mtime, len)` stamps and `valid_through_unix`
    (zero polling, zero tuning knobs — AGENTS.md principle 5).
  - Tamper-evident SHA-256 export provenance ledger & `tofu.studio-certificate/v1`.
- **Native Rust HTTP API** (`packages/tofu-front-rs/host/src/routes/licensing.rs`):
  mounted lazily via `OnceLock<Arc<LicenseStore>>` at:
  - `GET/HEAD /api/v4/licensing/status` — entitlement report, `commercial_enforced`,
    and canonical USD/CNY plan catalog (`ETag` / `304`).
  - `GET/HEAD /api/v4/licensing/check?feature=<name>` — single-feature verdict (`ETag` / `304`).
  - `POST/DELETE /api/v4/licensing/activate` — fail-closed offline verification (`422`
    on bad/forged/expired/revoked tokens) or clean reset to host default.
  - `GET/HEAD/POST/DELETE /api/v4/licensing/devices` — workstation seats (`409` on cap).
  - `POST /api/v4/licensing/export-gate`, `GET/HEAD /api/v4/licensing/ledger`,
    `GET/HEAD /api/v4/licensing/certificate` — export policy + provenance receipts.
  - `GET/POST /api/v4/licensing/admin/{overview,init-key,mint,revoke,unrevoke}` —
    admin-scoped zero-code issuer console (`/admin`, `frontend/src/admin/studio-console.ts`).
- **Multi-user safe & hardware-policy compliant:** explicit `owner_user_id` +
  `tenant_id` on every evaluation ([`ENTERPRISE_EVOLUTION.md`](ENTERPRISE_EVOLUTION.md)),
  zero CPU/RAM/RSS limits ([`RESOURCE_CONTROL.md`](RESOURCE_CONTROL.md)).

### 5. First-minute UX & conversion surfaces

- **Office World (`#/world`)** (`frontend/src/features/world/app.ts`, `hud.ts`):
  clean empty state for activating the AI Office, Paper Studio, or Subscriptions;
  HUD shows a quiet `Self-Hosted` pill on self-hosted builds and `Studio · PRO/LAB/ENT`
  on licensed commercial deployments.
- **Classic Welcome Launchpad (`#welcome`)** (`frontend/src/application-shell/studio-launchpad.ts`,
  `frontend/src/surfaces/studio-launchpad/view.ts`): lazy shortcuts into Office,
  Paper, Deliverables, and Subscriptions without disturbing existing drafts.
- **Lazy Export Gate** (`frontend/src/features/licensing/upgrade-gate.ts`): zero bytes
  on first paint; self-hosted and Pro/Lab/Enterprise users export cleanly immediately
  with a SHA-256 receipt toast; commercial free-tier users retain preview export or
  in-place offline Ed25519 unlock.
- **Settings → Edition & License** (`frontend/src/features/settings/edition.ts`,
  `frontend/src/settings-panels/edition.html`): shows current edition (`自建完整版`
  on source builds), license vault, live plan catalog, device seats, export ledger,
  and Lab quote estimator.
- **Public bilingual web & institutional procurement kit:** `site/index.html` (unified
  positioning, China ToC + ToB pricing toggle, interactive Lab estimator) and
  `site/lab-brief.html` (1-page printable university direct-procurement brief) plus
  `deploy/DEPLOY_GUIDE.md` and `deploy/docker-compose.commercial.yml`.

### 6. 90-day China-market execution roadmap

- **Weeks 1–2 (Fix positioning & unlock first ToC revenue):** ship unified positioning
  on GitHub & `site/index.html`, open `¥19/¥49` credit sprint packs + `¥199` Pro
  early-bird code pool (Afdian/WeChat), and publish 2 high-contrast demo videos on
  Bilibili & Xiaohongshu.
- **Weeks 3–6 (Validate ToB Tier-1 — University Labs):** seed 5–10 PhD/postdoc
  champions via student edition + 14-day offline lab pilots; deliver `site/lab-brief.html`
  to PIs targeting the first 2–3 `¥19,800/yr` direct-procurement annual deals.
- **Weeks 7–12 (Scale relay convenience & Tier-2 private teams):** harden managed
  WeChat/WeCom/Feishu cloud relay & encrypted device tunneling as the sticky ToC
  renewal moat, and package repeatable `tofu.bundles` enterprise private overlays
  (WeCom/Feishu + SSO + domestic Linux single-binary kit) for `¥58,000+` ToB deals.

## Alternatives considered

1. **Locking MIT source builds behind client-side Community paywalls.** Rejected:
   brands the author and contributors as restricted users, is trivially bypassed in
   open source, and triggers backlash in the Chinese developer community.
2. **Pure developer SDK monetization.** Rejected: compressed toward zero by
   vendor-subsidized coding CLIs and OSS agent frameworks.
3. **High-priced BYOK personal SaaS (`¥129/mo`) in China.** Rejected: mismatched with
   Chinese ToC willingness to pay; replaced with `¥19/¥49` sprint packs + `¥39/mo`
   (`¥199/yr` early bird, `¥99/yr` student) convenience packaging + high-margin ToB
   private deployments.
4. **Online-only DRM checks.** Rejected: breaks offline desktop workflows and
   air-gapped university/enterprise intranets.

## Verification

- Rust licensing authority, Self-Hosted default, Ed25519 signing/grace/revocation,
  workstation seats, export ledger, and admin routes:
  `cargo test --locked --offline -p tofu-front-host licensing`
- Server route wiring & authz:
  `cargo test --locked --offline -p tofu-server --test storage_backed_route licensing`
- Frontend Edition panel, Export Gate, World HUD, i18n, styles, and bundle check:
  `npm run check:i18n && npm run check:styles && npm run typecheck && npx vitest run frontend/src/features/settings/edition.test.ts frontend/src/features/licensing/upgrade-gate.test.ts frontend/src/features/world/app.test.ts`
- Contracts & doc integrity:
  `make contracts-check && make docs-paths-check && make package-map-check`
