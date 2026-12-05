> **Rust-only runtime (2026-12-04).** The Python application, Python test
> oracle and Python build tooling have been removed. The serving entrypoint is
> `tofu-server`; the operator CLI is `tofu`; the lifecycle manager is
> `tofu-manager`. See `docs/ARCHITECTURE.md`.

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
| **TofuDB & Standalone `tofu-harness-db` (Pure-Rust Agent Harness Database)** | Personal default Rust authority (`packages/tofu-db`, 392/392 ops) plus standalone 3-layer pure-Rust stack (`tofu-engine` + `tofu-harness-index` + `tofu-harness-db`, Python/TS SDKs) | O(1) COW writable branches, BLAKE3-certified O(delta) context continuations, zero-rework crash frontier recovery, and branch-isolated BM25+HNSW memory — zero C-SQLite |

## Editions (Open Core + Commercial)

| Edition | Best for | Highlights |
|---|---|---|
| **Community (MIT Open Core)** | Personal exploration & developers | Full local workspace, `tofu-agent` runtime & SDKs, `tofu-search`, standard 2D Office view, full paper audit summaries & preview exports |
| **Studio Pro** | Researchers, PhDs, indie builders & solo founders | Watermark-free LaTeX/PDF/PPTX/HD video exports, multi-subscription overflow routing, zero-config WeChat/Feishu/Telegram cloud relay, up to 5 Resource Fabric devices (BYOK — no token markup; offline Ed25519 license) |
| **Research Lab & Team** | University labs & R&D teams (10–50 seats) | Air-gapped / intranet deployment on lab GPU clusters, multi-user PostgreSQL authority, unlimited nodes, shared venue templates & private overlays |

See [Commercialization & Licensing](docs/COMMERCIALIZATION.md) and the bilingual product landing page at [`site/index.html`](site/index.html). Offline license minting & verification live in the Rust crate [`packages/tofu-licensing/`](packages/tofu-licensing/).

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

## Standalone Agent Harness Database (`tofu-harness-db`)

Need durable, branchable, crash-safe agent execution state outside the full Tofu workspace (for LangGraph, Claude Agent SDK, Vercel AI SDK, or custom harnesses)? Tofu ships a standalone, dual-licensed (`MIT OR Apache-2.0`), **100% pure-Rust** three-layer Agent Harness Database stack with zero C-SQLite or sidecar vector-DB dependencies:

| Layer / SDK | Package | Responsibility |
|---|---|---|
| Storage kernel | [`packages/tofu-engine`](packages/tofu-engine/README.md) | `#![forbid(unsafe_code)]` COW B+Tree, `TWB1` single-`fdatasync` WAL, Leader-Follower Group Commit, per-block/frame random-nonce AES-256-GCM, `ReadOnlyShadowVfs`, and 12-seed / 72-crash DST |
| Hybrid memory index | [`packages/tofu-harness-index`](packages/tofu-harness-index/README.md) | Transactional COW-KV Unicode/CJK Okapi BM25 + pure-Rust HNSW vector ANN + RRF — forks and merges in O(1) with branches |
| Agent Harness DB | [`packages/tofu-harness-db`](packages/tofu-harness-db/README.md) | Execution DAG, O(1) writable COW branches, structural diff & 3-way semantic merge, certified O(delta) context cursors, idempotent tool ledgers, `recover_frontier()`, time-travel checkpoints, HTTP/JSON/SSE server, CLI, and C-ABI |
| TypeScript / Node SDK | [`packages/tofu-harness-ts`](packages/tofu-harness-ts/README.md) | Zero-dependency `@tofu/harness-db` client (Node 20+/22+), managed Rust server launcher, and scoped SSE streaming |

Matched-durability (`Durability::Strict`) `--release` benchmarks on `ext4` HDD against tuned SQLite `3.46.0` (`WAL + synchronous=FULL + 64 MiB cache + FTS5`) and `sync_data` JSONL — including explicit negative controls (1-worker HDD commit `0.81×`, cold open P99, 2k small-corpus hybrid query P50, and raw unhashed 50k bulk load) — are published in [`benchmarks/harness_db_bench/RESULTS.md`](benchmarks/harness_db_bench/RESULTS.md) (50k-step certified continuation `0.020 ms` / **3,559×** vs SQLite & **7,440×** vs JSONL; 256 branches `1.17 MB` / **470×–617×** smaller & `0.121 ms` structural diff; 8-worker Strict writes **5.02×** throughput / **56.3×** lower P99; real `SIGKILL` zero-loss recovery in `2.92 ms` with 100% tool-receipt reuse). See [`docs/TOFUDB_HARNESS_DATABASE.md`](docs/TOFUDB_HARNESS_DATABASE.md) for the full architecture and evidence ledger.

## Run the full workspace

The full product adds conversations, browser UI, durable storage, accounts,
papers and media libraries, scheduling, and operational controls.

| Platform | Start |
|---|---|
| Windows | Download `Tofu-Setup-*-win64.exe` from the [latest release](https://github.com/rangehow/ToFu/releases/latest). |
| macOS | Download `Tofu-<ver>-macos-arm64.dmg` or `Tofu-<ver>-macos-x86_64.dmg` from the [latest release](https://github.com/rangehow/ToFu/releases/latest). |
| Linux | Run `bash install.sh` in a source checkout. |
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

Requirements are Python 3.12 and a compatible Node.js runtime. Use the version
line in [`.node-version`](.node-version) for repository builds; supported
versions are declared in [`package.json`](package.json). `npm ci` rejects
incompatible project or dependency engine requirements.

```bash
uv sync --frozen --extra dev
npm ci
npm run check:frontend
uv run make test-unit
```

`vX.Y.Z` tags build and verify `tofu-agent`, `tofu-sdk`,
`@rangehow/tofu-sdk`, and the multi-platform `tofu-agent` OCI target before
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
| Resident task execution and Turn engine | [tofu-execution-host](packages/tofu-execution-host/) and [tofu-core-rs](packages/tofu-core-rs/) |
| Durable state | [TofuDB](packages/tofu-db/) and [SQL authority](packages/tofu-sql-authority/) |
| Browser and API client | [frontend](frontend/src/) and [TypeScript SDK](clients/typescript/) |
| Wire contracts and runnable verification | [contracts](contracts/) and [Rust build guide](docs/RUST_BUILDS.md) |

See the [documentation map](docs/README.md) for subsystem owners.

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
