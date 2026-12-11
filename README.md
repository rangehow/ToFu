> **Rust-only runtime (2026-12-04).** The Python application, Python test
> oracle, Python reverse-proxy, and Python build tooling have been removed. The
> unified workspace comprises **39 Rust crates** (`Cargo.toml`) with zero
> `libtofu_db.so` FFI bridge and zero transitive `tofu-db` client dependencies.
> The serving entrypoint is `tofu-server`; the operator CLI is `tofu`; the
> lifecycle manager is `tofu-manager`. See `docs/ARCHITECTURE.md`.

<p align="center">
  <img src="https://raw.githubusercontent.com/rangehow/ToFu/main/static/icons/tofu-welcome.svg" width="140" height="160" alt="Tofu logo" /><br/>
  <img src="https://raw.githubusercontent.com/rangehow/ToFu/main/static/icons/tofu-brand-title.svg" width="280" height="78" alt="Tofu" /><br/>
  <sub>Your 24/7 Local AI Office &amp; Zero-Hallucination Research Studio — plus one production agent kernel you can embed anywhere.</sub>
</p>

<p align="center">
  <a href="https://github.com/rangehow/ToFu/blob/main/README_CN.md">中文</a> ·
  <a href="https://github.com/rangehow/ToFu/blob/main/site/index.html">Landing Page</a> ·
  <a href="https://github.com/rangehow/ToFu/blob/main/docs/COMMERCIALIZATION.md">Editions &amp; Licensing</a> ·
  <a href="https://github.com/rangehow/ToFu/blob/main/docs/DEVELOPER_RUNTIME.md">Developer runtime</a> ·
  <a href="https://github.com/rangehow/ToFu/blob/main/docs/README.md">Documentation</a> ·
  <a href="https://github.com/rangehow/ToFu/blob/main/CONTRIBUTING.md">Development</a>
</p>

# Tofu Studio

**Turn your computer and every AI subscription you already pay for into a live 24/7 AI Office and a hard-gated deliverable studio — 100% local-first.**

Most AI tools stop at a chat box that invents citations, hallucinates numbers, and leaves you copy-pasting across vendor subscriptions. **Tofu** combines an always-on **2D AI Virtual Office** you command from WeChat, Feishu, QQ, or desktop with **deterministic, machine-gated production pipelines** for papers, bilingual PDFs, Morph slides, and explainer videos.

## Flagship capabilities

| Engine | What it does | Why it matters |
|---|---|---|
| **Live 2D AI Virtual Office (`#/world`)** | Global Router (Chief of Staff) → Project Leads → isolated Git-worktree Workers + Watchdog, visualized on a live 2D studio floor | Assign work from WeChat / Feishu / QQ / GitHub and review decisions & deliverables instead of babysitting chat logs |
| **Zero-Hallucination Paper & Research Studio** | 11-stage checkpointed pipeline for ACL / EMNLP / ICLR / NeurIPS / ICML (`docs/DOCUMENT_PIPELINE.md`) | Machine gates enforce **zero invented numbers** (traced to source files), **PID-verified OpenAlex/Crossref citations**, official annual LaTeX templates, and **blind A/B** revision adoption |
| **Verified Deliverable Recipes** | Column-preserving bilingual PDF translation, editable Morph PPTX, Paper Podcasts, and narrated Motion explainer videos | Drop one PDF or brief and ship publication-ready deliverables across every format |
| **Multi-Subscription Overflow Routing** | Unifies ChatGPT Codex, Claude, Gemini/Antigravity, Kimi, and Coding Plans with companion API credits ("API 增金") | Deterministic tier routing (`primary → companion API credits → BYO`) squeezes full value out of subscriptions you already own |
| **Logged-in Browser Bridge & Multi-Device Fabric** | Chrome/Edge extension operates inside your real logged-in tabs; Resource Fabric pairs laptops, workstations, and lab GPU servers | Reach intranet/paywalled pages and route heavy runs across machines with zero-trust `tofu://` workspaces |
| **TofuDB & Pure-Rust Hybrid Index** | Personal default Rust storage authority (`packages/tofu-db`) with native gram-posting search projection, plus standalone zero-unsafe BM25+HNSW library crate (`packages/tofu-harness-index`) | Crash-safe WAL, B+Tree entities, certified O(delta) context continuations, native gram-posting full-text search, and a standalone Unicode/CJK BM25 + pure-Rust HNSW vector ANN library with zero C-SQLite in the default path |

## Editions (Open Core + Commercial)

| Edition | Best for | Highlights |
|---|---|---|
| **Community (MIT Open Core)** | Personal exploration & developers | Full local workspace, native Rust runtime & TypeScript SDK, `tofu-search`, standard 2D Office view, full paper audit summaries & preview exports |
| **Studio Pro** | Researchers, PhDs, indie builders & solo founders | Watermark-free LaTeX/PDF/PPTX/HD video exports, multi-subscription overflow routing, zero-config WeChat/Feishu/Telegram cloud relay, up to 5 Resource Fabric devices (BYOK — no token markup; offline Ed25519 license) |
| **Research Lab & Team** | University labs & R&D teams (10–50 seats) | Air-gapped / intranet deployment on lab GPU clusters, multi-user PostgreSQL authority, unlimited nodes, shared venue templates & private overlays |

See [Commercialization & Licensing](docs/COMMERCIALIZATION.md) and the bilingual product landing page at [`site/index.html`](site/index.html). Offline license minting & verification live in [`packages/tofu-front-rs/host/src/licensing/`](packages/tofu-front-rs/host/src/licensing/).

---

## Use the native API

Install the workspace with [the native installer](docs/INSTALL.md), then
configure a model under **Settings → Providers**. The browser and API clients
use the same server and selected storage authority.

The [TypeScript SDK](clients/typescript/README.md) consumes the v4 API.

```ts
import { Tofu } from '@rangehow/tofu-sdk';

const tofu = new Tofu({
  baseUrl: 'http://127.0.0.1:15000',
  apiKey: process.env.TOFU_API_KEY,
});

const result = await tofu.agents.run({
  messages: [{ role: 'user', content: 'Summarize this issue' }],
  trajectory: 'summary',
});
console.log(result.content);
```

`agents.start` returns a task ID and location. `agents.stream` follows the
task's replay cursor. The [headless API reference](docs/contracts/HEADLESS_API.md)
defines credentials, model selection, and streaming. Use
`GET /api/v4/meta` to verify the server's API major.

## Native Storage & Hybrid Search Index

Tofu ships a pure-Rust storage and retrieval stack inside the unified 39-crate workspace (with zero Python reverse-proxy, zero `libtofu_db.so` shared library, and zero transitive `tofu-db` dependency in client crates):

| Crate | Package | Responsibility |
|---|---|---|
| Native storage authority | [`packages/tofu-db`](packages/tofu-db/AGENTS.md) | Personal default storage.v2 engine: checksummed `CONTROL` slots, buffered WAL barrier, COW B+Tree entities, 9-domain Transaction IR, native gram-posting search projection, certified context continuations, online GC/backup, and crash recovery |
| SQL storage authority | [`packages/tofu-sql-authority`](packages/tofu-sql-authority/AGENTS.md) | Storage.v1 SQL sidecar for explicit SQLite override and multi-user PostgreSQL deployments behind the same semantic contract |
| Hybrid memory index | [`packages/tofu-harness-index`](packages/tofu-harness-index/README.md) | Standalone zero-unsafe (`#![forbid(unsafe_code)]`) library crate providing transactional COW-KV Unicode/CJK Okapi BM25 + pure-Rust HNSW vector ANN + reciprocal rank fusion |

See [`docs/STORAGE_TOFUDB.md`](docs/STORAGE_TOFUDB.md) and [`docs/TOFUDB_HARNESS_DATABASE.md`](docs/TOFUDB_HARNESS_DATABASE.md) for architecture and design invariants.

## Run the full workspace

The full product adds conversations, browser UI, durable storage, accounts,
papers and media libraries, scheduling, and operational controls.

| Platform | Start |
|---|---|
| Linux / macOS (one-liner) | `curl -fsSL https://raw.githubusercontent.com/rangehow/ToFu/main/install.sh \| bash` (signed atomic slot install; update anytime with `tofu update`). |
| Windows (PowerShell one-liner) | `irm https://raw.githubusercontent.com/rangehow/ToFu/main/install.ps1 \| iex` or download the portable ZIP from the [latest release](https://github.com/rangehow/ToFu/releases/latest). |
| macOS Desktop | Download `Tofu-<ver>-macos-arm64.dmg` or `Tofu-<ver>-macos-x86_64.dmg` from the [latest release](https://github.com/rangehow/ToFu/releases/latest). |
| Android | Install [tofu-android.apk](https://github.com/rangehow/tofu-android/releases/latest/download/tofu-android.apk). |
| Source / full Docker | `git clone https://github.com/rangehow/ToFu.git && cd ToFu && docker compose up -d` |

**History reset (v0.19.2).** `main` was republished as a fresh history with a
new root commit; the old `master` branch and the old version tags were removed.
A checkout made before v0.19.2 cannot fast-forward (`git pull --ff-only` and
the in-app updater report diverged history). Re-clone once, keeping your
`data/` directory (and `.env` if you use one):

```bash
mv ToFu ToFu.old && git clone https://github.com/rangehow/ToFu.git && cd ToFu
mv ../ToFu.old/data ./data   # keeps conversations and settings
```

After that, updates are the usual `git pull --ff-only` (or the in-app updater);
fetch release tags with `git fetch --tags`.

On Linux and macOS, `bash install.sh --no-update` builds and starts the native
application from an existing checkout. The [source installation guide](docs/INSTALL.md)
lists the build prerequisites. You can start before configuring a provider key.

Open <http://localhost:15000> and configure a provider under **Settings →
Providers**, or use the existing `LLM_BASE_URL`, `LLM_API_KEYS`, and `LLM_MODEL`
deployment variables. TofuDB is the personal default for new and existing
installations; an existing SQLite authority keeps serving until the certified
import moves it, `TOFU_PERSONAL_STORAGE_BACKEND=sqlite` remains an explicit
override, and PostgreSQL is an explicit distributed alternative behind the same
storage contract. After the first
login, install the browser extension below — every browser-facing feature
depends on it. The Kubernetes
package remains a single-replica preview; its enforced activation and scaling
boundary is documented in the
[distributed rollout runbook](docs/runbooks/EPIC_D_SCALE_ROLLOUT_RUNBOOK.md#preview-safety-boundary).

## Browser Extension

Install the companion extension once after your first login. It is the bridge
that lets the agent work inside your real browser instead of a blank, logged-out
fetch, and it unlocks capabilities the server alone cannot provide:

- **Browser control**: navigate, read, scroll, click, and fill pages in a real
  tab the agent leases from your browser.
- **Pages behind login and verification**: tasks run in your logged-in session,
  so pages that block server-side fetchers — sign-in walls, CAPTCHA or anti-bot
  checks, paywalled or intranet-only pages — remain reachable.
- **Web debugging evidence**: DevTools Bridge, console reads, network capture,
  and screenshots give the agent direct evidence from the page under test.
- **Cookie-gated file transfer**: a URL that needs your browser cookies streams
  through the extension into bounded server staging.

The same unpacked build supports Chrome and Edge. The welcome screen shows a
one-click **Install browser extension** card until a browser client connects;
it opens the canonical install/upgrade dialog, which detects which supported
browser is available and opens that browser's own extensions page when Tofu
and the browser run on the same machine. The same dialog is also reachable
from **Settings → Search & Web Access → Install or upgrade extension**.

For a manual local install, enable Developer mode on `chrome://extensions` in
Chrome or `edge://extensions` in Edge, then load the repository's
`browser_extension/` directory as an unpacked extension. If the browser runs on
a different machine from Tofu, use **Download extension ZIP** in the same
install dialog instead; a remote browser cannot read the server's filesystem.

## Develop and release

Requirements are **Rust 1.85+** (unified 39-crate root Cargo workspace in [`Cargo.toml`](Cargo.toml) + single [`Cargo.lock`](Cargo.lock)) and **Node.js 22** (pinned in [`.node-version`](.node-version) and [`package.json`](package.json)).

```bash
# Build all production Rust binaries into target/release/
make build-native

# Fast core Rust workspace tests
make test

# Frontend dependencies, generated-asset checks, and unit tests
npm ci
npm run check:frontend
npm run test:unit

# Full CI gate: fmt, unified lock check, package-map, docs-paths, contracts (153 files), full workspace tests
make ci
```

`vX.Y.Z` tags build and verify the native Rust binaries, desktop packages, and
`@rangehow/tofu-sdk` ([`clients/typescript/`](clients/typescript/)) before
publishing them. Package versions are kept equal to
[`VERSION`](https://github.com/rangehow/ToFu/blob/main/VERSION).

The [documentation map](https://github.com/rangehow/ToFu/blob/main/docs/README.md)
identifies the current contract and owner for every subsystem. Repository
development rules live in
[AGENTS.md](https://github.com/rangehow/ToFu/blob/main/AGENTS.md).

## Project Structure

| Area | Source |
|---|---|
| Native process lifecycle and installation | [tofu-manager](packages/tofu-manager/) and [tofu-cli](packages/tofu-cli/) |
| Server composition and HTTP/SSE/WebSocket routes | [tofu-server](packages/tofu-server/) and [tofu-front-rs/host](packages/tofu-front-rs/host/) |
| Resident task execution and Turn engine | [tofu-server execution host](packages/tofu-server/src/execution_host/) and [tofu-core-rs](packages/tofu-core-rs/) |
| Durable state and hybrid search | [TofuDB](packages/tofu-db/), [SQL authority](packages/tofu-sql-authority/), and [tofu-harness-index](packages/tofu-harness-index/) |
| Browser and API client | [frontend](frontend/src/) and [TypeScript SDK](clients/typescript/) |
| Wire contracts and runnable verification | [contracts](contracts/), [tofu-xtask](packages/tofu-xtask/), and [Rust build guide](docs/RUST_BUILDS.md) |

See the [documentation map](docs/README.md) and [package map](docs/PACKAGE_MAP.md) for all subsystem owners.

## Security

- The full application centralizes authentication and authorization at its
  middleware boundary and passes explicit owner identity into repositories.
- Provider endpoints are validated against the outbound egress policy.
- Do not put API keys in command-line arguments or committed environment files;
  treat the encrypted Provider file and its key as one secret when backing up.

See [API contract](https://github.com/rangehow/ToFu/blob/main/docs/contracts/API_CONTRACT.md),
[identity](https://github.com/rangehow/ToFu/blob/main/docs/IDENTITY.md), and
[reliability](https://github.com/rangehow/ToFu/blob/main/docs/runbooks/RELIABILITY_RUNBOOK.md).

## License

MIT. See [LICENSE](https://github.com/rangehow/ToFu/blob/main/LICENSE).
