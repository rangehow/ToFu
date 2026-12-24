<p align="center">
  <img src="static/icons/tofu-welcome.svg" width="140" height="160" alt="Tofu logo" /><br/>
  <img src="static/icons/tofu-brand-title.svg" width="280" height="78" alt="Tofu" /><br/>
  <sub><strong>Tofu v0.20.0</strong> — Local-First 24/7 Private AI Workforce, Multi-Device Resource Fabric &amp; Verified Deliverable Platform.<br/>100% Pure-Rust Single-Binary Runtime (42 Crates · Zero Python Dependencies).</sub>
</p>

<p align="center">
  <a href="README_CN.md">简体中文</a> ·
  <a href="#multi-end-clients--resource-fabric">Multi-End Clients</a> ·
  <a href="#capability--authorization-management">Capability Authorization</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="site/index.html">Landing Page</a> ·
  <a href="docs/README.md">Documentation</a> ·
  <a href="CHANGELOG.md">Changelog</a>
</p>

# Tofu

**Run a sovereign AI workspace on your own machines — orchestrate desktop, server, browser, and mobile clients under explicit capability authorization, and ship source-traced papers, decks, and code.**

> **Privacy note:** Cloud models, external search services, and messaging channels send payloads to their configured providers. Review your provider, network, and capability authorization settings before processing sensitive material.

## What's New in v0.20.0

- **100% Pure-Rust Runtime (42-Crate Workspace):** Complete cutover off Python — single unified Cargo workspace (`tofu-server`, `tofu-manager`, `tofu`, `tofu-node`, `tofu-db`, `tofu-fabric`) with Ed25519-signed atomic slot updates (`tofu update` / `rollback`) and zero-restart **Hot-Data Catalog Sync** (models, pricing, templates, MCPs, skills).
- **Multi-End Client Ecosystem & Resource Fabric:** Unified **Multi-Client Center** (`Settings → Connections → Clients`) spanning native **Windows / macOS / Linux** desktop apps (`tofu://pair` one-click pairing, system tray, shared folders), **Web / PWA** with 1-click Magic Login QR (Cloudflare Tunnel / Tailscale / FRP / LAN), **Chrome / Edge Browser Extension** (Skydive v2 WebSocket + CDP + per-origin secret isolation), **Android & iOS** clients, **Headless CLI** (`tofu run` / `tofu node`), and **TypeScript SDK** (`@rangehow/tofu-sdk`).
- **Centralized Capability & Authorization Management:** Unified **Capability & Authorization** cockpit (`Settings → Capabilities → Capability & Authorization`) governing two-ended device permissions (`Home Ceiling ∩ Device Switch`), Autonomous Worker & Resource Charter (`desktop_nodes` / `personal_browser_domains` allowlists), browser read/write domain boundaries, OS Landlock/Seatbelt sandbox posture, and scoped API/mobile tokens.
- **2D AI Office, Academic Paper Studio & Autonomous Figure Workshop:** Redesigned Company Map & Project Studio Rooms (`#/world`), parallel Git-worktree swarms, 11-stage CCF-A paper pipeline (numeric provenance + OpenAlex/Crossref PID verification + annual ACL/EMNLP/ICLR/NeurIPS/ICML kits), and 4-stage Autonomous Figure Workshop with dual-channel visual jury and editable vector PPTX export.

---

## Multi-End Clients & Resource Fabric

Every conversation has one **Home** server (durable state, credentials, approvals, agent loop). All other computers, lab GPU servers, and browsers join as equal outbound-only **Nodes** — zero inbound ports, working behind NAT, corporate proxies, and SSO gateways.

| Client | Platform & Form | Capabilities & Onboarding |
|---|---|---|
| **Desktop App** (`Tofu` / `Tofu.exe`) | Windows (`.exe` installer & portable `.zip`), macOS (`.dmg` Apple Silicon / Intel), Linux (`.tar.gz` / `.deb`) | Bundled local server (`tofu-server` + `tofu-db`), standalone native window, system tray, `tofu://pair` one-click Resource Fabric join, shared folder manager, Skydive v2 desktop control |
| **Web & PWA** | Any modern desktop / mobile browser | Full workspace + **Multi-Client Center** (`Settings → Connections → Clients`) with LAN/Public QR, 1-click passwordless Magic Login Links (Cloudflare Quick/Named Tunnel, Tailscale, FRP), and Add-to-Home-Screen PWA |
| **Browser Extension** (`Tofu Browser Bridge` v5.10) | Chrome / Edge (MV3, minimal 12 permissions) | Works inside your real logged-in tabs (intranets, paywalls, cookie-gated downloads), DevTools Bridge, console/network capture, multi-server switcher with per-origin isolated bridge secrets |
| **Android Client** (`android/`, v0.20.0) | Native Kotlin + Jetpack Compose + WebView | Multi-Home profile switcher, `tofu://connect` QR scan, encrypted credential vault, remote `tofu-manager` start/stop, optional on-device **Local Kernel** (proot + TofuDB) |
| **iOS Client** (`ios/`, v0.20.0) | Native SwiftUI + WKWebView (`TofuClientCore`) | Multi-Home profiles, Keychain secret store, `tofu://connect` onboarding, interactive SSO & reauth coordinator (build from source via `ios/project.yml`) |
| **Headless Node & CLI** (`tofu` / `tofu node`) | Linux (`musl` / `gnu`, `x86_64` / `aarch64`), macOS, Windows | `tofu run` autonomous CLI with OS Landlock/Seatbelt sandbox, `tofu node --join '<link>'` for GPU servers/containers, `tofu conv` supervision primitives |
| **TypeScript SDK** (`@rangehow/tofu-sdk`) | Node.js 18+ / ESM | Typed v4 API client for agents, streaming replay cursors, conversation supervision, knowledge, research, office, MCP, `/v1/responses`, and webhooks |

See [Desktop Clients](docs/DESKTOP_CLIENTS.md), [Multi-Device Topology](docs/MULTI_DEVICE_NETWORK_DESIGN.md), [Resource Fabric](docs/modules/resource_fabric.md), [Android](android/README.md), and [iOS](ios/README.md).

---

## Capability & Authorization Management

Tofu treats **observation as never being authorization** — every execution boundary is fail-closed, auditable, and manageable from **Settings → Capabilities → Capability & Authorization** (and locally on each node):

| Authorization Layer | Enforcement Model | Where Managed |
|---|---|---|
| **Device & Node Tiers** | Two-ended intersection: `Effective = Home Ceiling ∩ Device Switch` across `read`, `write`, `exec`, `gui`, `egress`, `codex_login` | Fleet Capability Matrix in Settings, per-device Drawer, Desktop Tray, `tofu://pair` consent dialog, `tofu node config set-permissions` |
| **Shared Folders (`share_roots`)** | Device-enforced canonical path confinement on every tier (no `~`, `..`, or symlink escape) | Desktop Tray → Shared Folders, `tofu://pair` dialog, `tofu node config {list-roots, add-root, remove-root}` |
| **Autonomous Worker & Resource Charter** | Explicit supply strategy (`free_first` / `balanced` / `quality_first` / `local_private`), worker grants (`compute`, `storage`, `network`, `isolated_browser`), and allowlists for `desktop_nodes` & `personal_browser_domains` | Capability & Authorization → Worker Charter & `#/resources` Supply Atlas (CAS-protected) |
| **Cross-Node Network & Services** | Four-way bidirectional authorization (`P_home ∩ P_node ∩ P_resource ∩ P_task`), single-hop (`max_hops = 1`), zero transitive forwarding | Resource Fabric approvals (`tofu://service/<id>`, `tofu node forward`), Capability & Authorization → Web & Network Boundaries |
| **Browser & Web Access** | Per-domain read denials, durable per-profile write grants, operator URL/glob blocklists (`search.skip_domains`), minimal 12-permission MV3 extension | Capability & Authorization → Browser Boundaries & `Settings → Capabilities → Search` |
| **OS Sandbox & Attended Control** | Linux Landlock / macOS Seatbelt workspace confinement (`os_sandbox.rs`, excluding `$HOME/.ssh`, `.aws`, `.gnupg`, etc.) + per-conversation attended Computer Control consent with hardware `Esc-Esc` human takeover abort | Live OS Sandbox Posture in Capability & Authorization, per-chat composer consent, CLI `--sandbox auto\|workspace\|none` |
| **Access Tokens & Commercial Licensing** | Owner-scoped PATs & expiring mobile login tokens (`DELETE /api/v4/keys/:id`); pure-Rust offline Ed25519 licensing (`SelfHosted` MIT builds run unrestricted by default) | Capability & Authorization → Access Tokens, `Settings → System → Edition`, `/admin` (private mode) |

---

## Core Platform & Flagship Studios

| Layer | Capability | Highlights |
|---|---|---|
| **Private Execution** | **24/7 Virtual AI Team & IM Command (`#/world`)** | Global Router → Project Leads → isolated Git-worktree Workers in a 2D Company Map & Project Studio Rooms; dispatch from WeChat / WeCom / Feishu / QQ / GitHub Repo Watch and review only decisions & deliverables |
| **Private Execution** | **CLI-Grade Agent Loop & Multi-Subscription Overflow** | Post-edit LSP 3.17 self-correction, Time-Machine checkpoint diff/rewind, smart quota/429 failover across OAuth (Codex/Claude/Gemini/Colab), domestic Coding Plans, and BYO API keys, plus signed Hot-Data Catalog Sync |
| **Verified Deliverables** | **Academic Paper Studio & Autonomous Figure Workshop** ([`docs/DOCUMENT_PIPELINE.md`](docs/DOCUMENT_PIPELINE.md)) | 11-stage checkpointed pipeline enforcing **numeric provenance checks**, **OpenAlex/Crossref PID citations**, official annual ACL/EMNLP/ICLR/NeurIPS/ICML templates, and 4-stage visual-jury Figure Workshop exporting SVG + editable PPTX |
| **Verified Deliverables** | **Multi-Format Deliverable Studio** | Turn one PDF or research brief into column-preserving bilingual translated PDFs, editable Morph PPTX decks, paper podcasts, and narrated Cinema AV explainer videos |
| **Native Rust Storage** | **TofuDB + Hybrid BM25/HNSW Index** | Default `storage.v2` engine ([`packages/tofu-db`](packages/tofu-db/AGENTS.md)) with checksummed `CONTROL` slots, WAL barrier, COW B+Tree, native gram-posting full-text search, `#![forbid(unsafe_code)]` BM25+HNSW ([`packages/tofu-harness-index`](packages/tofu-harness-index/README.md)), and drop-in SQLite/PostgreSQL ([`packages/tofu-sql-authority`](packages/tofu-sql-authority/AGENTS.md)) |

---

## Quick Start

| Platform | Install & Run |
|---|---|
| **Linux / macOS (one-liner)** | `curl -fsSL https://raw.githubusercontent.com/rangehow/ToFu/main/install.sh \| bash` *(Ed25519-signed atomic slots; upgrade anytime with `tofu update`, rollback with `tofu update rollback`)* |
| **Windows (PowerShell one-liner)** | `irm https://raw.githubusercontent.com/rangehow/ToFu/main/install.ps1 \| iex` or download `Tofu-<ver>-windows-x86_64.exe` from [GitHub Releases](https://github.com/rangehow/ToFu/releases/latest) |
| **macOS Desktop** | Download `Tofu-<ver>-macos-arm64.dmg` (Apple Silicon) or `Tofu-<ver>-macos-x86_64.dmg` (Intel) from [GitHub Releases](https://github.com/rangehow/ToFu/releases/latest) |
| **Linux Desktop** | Download `Tofu-<ver>-linux-x86_64.tar.gz` or `aarch64.tar.gz` from [GitHub Releases](https://github.com/rangehow/ToFu/releases/latest), extract, and run `./install.sh --autostart` |
| **Docker** | `git clone https://github.com/rangehow/ToFu.git && cd ToFu && docker compose up -d` |
| **From Source** | `git clone https://github.com/rangehow/ToFu.git && cd ToFu && bash install.sh --no-update` (see [Source Install Guide](docs/INSTALL.md)) |

Open <http://localhost:15000> and configure a model under **Settings → Models → Providers** (or pass `LLM_BASE_URL`, `LLM_API_KEYS`, and `LLM_MODEL` in `.env`). Then visit **Settings → Connections → Clients** to pair your desktop, mobile phone, or browser extension, and **Settings → Capabilities → Capability & Authorization** to inspect and tune permissions.

### Companion Browser Extension

Install **Tofu Browser Bridge** (`browser_extension/`) from the welcome card or **Settings → Connections → Clients** so Tofu can research logged-in pages, capture DevTools console/network evidence, and transfer cookie-gated files. For manual unpacked installation, enable Developer Mode on `chrome://extensions` (Chrome) or `edge://extensions` (Edge) and load `browser_extension/` — or use **Download extension ZIP** for remote browsers.

---

## Native API & TypeScript SDK

The [TypeScript SDK](clients/typescript/README.md) (`@rangehow/tofu-sdk` v0.20.0) talks directly to the v4 API (same server and storage authority as the web UI):

```ts
import { Tofu } from '@rangehow/tofu-sdk';

const tofu = new Tofu({
  baseUrl: 'http://127.0.0.1:15000',
  apiKey: process.env.TOFU_API_KEY,
});

const result = await tofu.agents.run({
  messages: [{ role: 'user', content: 'Summarize this repository architecture' }],
  trajectory: 'summary',
});
console.log(result.content);
```

`agents.start` returns a task ID and location; `agents.stream` resumes cleanly from absolute event cursors without replaying tool side effects. See the [Headless API Reference](docs/contracts/HEADLESS_API.md) and check `GET /api/v4/meta` for API major compatibility.

---

## Self-Hosted MIT Guarantee & Commercial Editions

> **Open-source guarantee:** Building and self-hosting from this MIT repository runs in **`SelfHosted` (unrestricted)** mode by default — all local capabilities unlocked, unlimited devices, zero paywalls. Commercial builds pin verification keys at compile time via `TOFU_DISTRIBUTION_PUBLIC_KEYS`. See [Commercialization & Licensing](docs/COMMERCIALIZATION.md).

| Edition | Best for | Pricing (Global / China) | Highlights |
|---|---|---|---|
| **Self-Hosted (MIT Source)** | Developers, researchers & contributors building from source | **$0 / ¥0 forever** | Unrestricted local workspace, unlimited devices, pure-Rust runtime & TypeScript SDK |
| **Studio Pro** | Individuals delivering presentations, proposals & research briefs | Early bird $99 / ¥199/yr · Standard $149 / ¥299/yr · 30 days $19 / ¥39 · Verified students ¥99/yr | Commercial build with setup assistance, offline Ed25519 activation, up to 5 devices, clean exports (bring your own models) |
| **Research Lab** | Labs and university departments | $2,900 / ¥19,800/yr (25 seats) · $7,200 / ¥49,800/yr (100 seats) | 14-day pilot for 25 seats and a [printable budget brief](site/lab-brief.html) |
| **Private Team Deployment** | R&D and consulting teams | From $8,900 / ¥58,000/yr | Scoped model gateways, SSO sign-in, and messaging integrations per deployment |

[Ask about plans or a pilot](mailto:rangehow@foxmail.com) · [Merchant setup](deploy/DEPLOY_GUIDE.md) · [Bilingual Landing Page](site/index.html). Prices are estimates; confirm invoicing and service scope before purchasing.

---

## Develop, Verify & Project Structure

Requirements: **Rust 1.85+** (unified **42-crate** root Cargo workspace in [`Cargo.toml`](Cargo.toml) + single [`Cargo.lock`](Cargo.lock)) and **Node.js 22** (pinned in [`.node-version`](.node-version)).

```bash
# Build all native Rust production binaries into target/release/
make build-native

# Fast core Rust workspace tests
make test

# Frontend checks (i18n, style tokens, UI nav, typecheck, Vite build) & unit tests
npm ci
npm run check:frontend
npm run test:unit

# Isolated live server & SIGTERM restart smoke verification
make verify-live

# Full CI gate: fmt, lock check, package-map, docs-paths, contracts (173 files), full tests
make ci
```

| Area | Primary Source |
|---|---|
| Native lifecycle, CLI & Desktop launcher | [`packages/tofu-manager`](packages/tofu-manager/) · [`packages/tofu-cli`](packages/tofu-cli/) |
| HTTP/SSE/WebSocket front door & Licensing | [`packages/tofu-server`](packages/tofu-server/) · [`packages/tofu-front-rs/host`](packages/tofu-front-rs/host/) |
| Agent execution loop & domain tools | [`packages/tofu-server/src/execution_host`](packages/tofu-server/src/execution_host/) · [`packages/tofu-core-rs`](packages/tofu-core-rs/) |
| Multi-device nodes, Browser bridge & Resource Fabric | [`packages/tofu-node`](packages/tofu-node/) · [`packages/tofu-browser`](packages/tofu-browser/) · [`packages/tofu-resource-fabric`](packages/tofu-resource-fabric/) |
| Durable storage & hybrid search | [`packages/tofu-db`](packages/tofu-db/) · [`packages/tofu-sql-authority`](packages/tofu-sql-authority/) · [`packages/tofu-harness-index`](packages/tofu-harness-index/) |
| Paper, Research & Media studios | [`packages/tofu-paper`](packages/tofu-paper/) · [`packages/tofu-research`](packages/tofu-research/) · [`packages/tofu-media-studio`](packages/tofu-media-studio/) |
| Web UI, Extension, Mobile & SDK | [`frontend/src`](frontend/src/) · [`browser_extension`](browser_extension/) · [`android`](android/) · [`ios`](ios/) · [`clients/typescript`](clients/typescript/) |
| Contracts, verification & guides | [`contracts`](contracts/) · [`packages/tofu-xtask`](packages/tofu-xtask/) · [`docs/README.md`](docs/README.md) · [`docs/PACKAGE_MAP.md`](docs/PACKAGE_MAP.md) |

## Security

- Authentication and authorization are centralized at a default-deny middleware boundary with explicit owner/tenant identity passed through every repository and storage operation.
- Provider endpoints and outbound HTTP traffic are validated through the shared egress authority ([`docs/NETWORK.md`](docs/NETWORK.md)); sensitive host credential paths are excluded from shell sandboxes.
- Never place API keys in CLI arguments or committed `.env` files; back up encrypted provider vaults and their keys together.

See [API Contract](docs/contracts/API_CONTRACT.md), [Identity](docs/IDENTITY.md), and [Reliability Runbook](docs/runbooks/RELIABILITY_RUNBOOK.md).

## License

MIT — see [LICENSE](LICENSE).
