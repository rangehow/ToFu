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

## Choose your integration boundary (Workspace or Developer Runtime)

Tofu is also a complete, embeddable agent runtime with model routing, streaming,
web search and fetch, MCP, code/project tools, document and media tooling,
retries, compaction, cancellation, and typed events. You do not need to clone
this repository to use that runtime in another product.

Choose the boundary that matches your product:

| Use Tofu as… | Install | Your application supplies | State |
|---|---|---|---|
| An embedded Python runtime | `pip install tofu-agent` | Provider once, then messages | Process memory |
| A language-neutral sidecar | `tofu-agent serve` or the OCI image | Tofu URL/token only | Runs in memory; encrypted Provider file |
| A remote Python/TypeScript service | `tofu-sdk` / `@rangehow/tofu-sdk` | Tofu URL/token only | Chosen by the server |
| The full AI workspace | Installer or source checkout | Provider in Settings or env | TofuDB (default) / SQLite / PostgreSQL + UI |

The first three options do not start the full Tofu application frontend and
require no database. They execute the same `lib.tasks_pkg` orchestrator as the
full application—not a smaller second agent loop. The sidecar adds only a tiny
static `/setup` control plane for no-code default-model configuration.

**Other computers:** install the Tofu desktop app from [Releases](https://github.com/rangehow/ToFu/releases/latest) on each computer, then join your server with its pairing link; the `tofu-agent` package below is the AI runtime SDK. You can also use the full workspace in a browser connected to your Tofu server.

## Install with a coding agent

Paste this line into Codex, Claude Code, OpenCode, or any other coding agent
that can run shell commands:

```text
Install Tofu on this machine: fetch https://raw.githubusercontent.com/rangehow/ToFu/main/docs/AGENT_INSTALL.md with curl and follow it.
```

The agent installs and starts the full workspace on Linux or macOS with the
same `install.sh` as [Run the full workspace](#run-the-full-workspace), waits
for its verification, and tells you the URL to open. No API key is involved:
add a model provider afterwards in **Settings → Providers**. Pasting the line
again later updates the installation. The agent follows
[docs/AGENT_INSTALL.md](docs/AGENT_INSTALL.md).

## Start Tofu Agent in 60 seconds

Install and start the runtime. A fresh installation does not require Provider
environment variables:

```bash
pip install tofu-agent
tofu-agent serve
```

Open <http://127.0.0.1:15001/setup>. Choose an OpenAI, OpenRouter, DeepSeek,
local-model, or custom template; enter the endpoint and key; discover and
select a model; then send one minimal real test and save. The Provider is
applied to new runs immediately and restored after a restart.

After that, applications send messages only:

```bash
curl http://127.0.0.1:15001/api/v1/agent/run \
  -H 'Content-Type: application/json' \
  -d '{"messages":[{"role":"user","content":"Hello"}]}'
```

On a fresh installation, `tofu-agent doctor` reporting `ready: false` is the
normal configurable state, not an installation failure. Readiness changes to
HTTP 200 after the Provider is saved.

## Embed in a Python process

Embedded callers configure a complete `tofu.model-routing/v2` access envelope,
including model selection and separately supplied credential secrets. See the
[model-routing contract](docs/DEVELOPER_RUNTIME.md#model-routing-ownership).
Set that JSON object as `TOFU_AGENT_MODEL_ROUTING`, then:

```python
from tofu_agent import AgentRuntime, ModelRoutingConfig

access = ModelRoutingConfig.from_env(required=True)
with AgentRuntime.local(model_routing=access) as agent:
    result = agent.run(
        [{"role": "user", "content": "Research this issue and propose a fix"}],
        config={"tools": ["search", "fetch"], "thinking": "high"},
    )

print(result.content)
print(result.usage)
```

Access is configured once; subsequent calls can omit model configuration.
`run_async`, `stream`, `stream_async`, `start`, task replay, abort, custom tools,
and request-level `model_routing` overrides are available. Local compatible
engines use the same v2 connection and model contract. Use the sidecar and a
remote SDK when the operator should manage model access outside application code.

## Deploy the sidecar

The CLI loads `.env`, validates a redacted configuration, and serves the
database-free HTTP/SSE boundary:

```bash
tofu-agent doctor
tofu-agent serve                         # loopback-only development default
```

Remote binds are default-deny. Set a bearer token before exposing the process:

```bash
TOFU_AGENT_HOST=0.0.0.0 \
TOFU_AGENT_TOKEN='replace-with-a-secret' \
tofu-agent serve
```

Or run the release image without cloning the repository:

```bash
docker run --rm --name tofu-agent \
  -p 127.0.0.1:15001:15001 \
  -e TOFU_AGENT_TOKEN='replace-with-a-secret' \
  -v tofu-agent-config:/home/tofu/.config/tofu-agent \
  ghcr.io/rangehow/tofu-agent:0.17.0
```

Open `/setup` and enter the sidecar token to configure the model. The named
volume retains both the encrypted configuration and its key across container
replacement. The image contains the installed wheel, agent dependencies, and
small setup page only: no source checkout, full Tofu application bundle,
application data, SQLAlchemy, or database driver.

## Let the server own the model

This is the recommended product integration. The operator configures endpoint,
API key, and model once in `/setup`. Every downstream application then needs
only:

```text
TOFU_BASE_URL=https://tofu-agent.internal
TOFU_API_KEY=<sidecar bearer token>
```

Unattended deployments can still use environment variables:

```text
TOFU_AGENT_MODEL_ROUTING       # Complete v2 access envelope as JSON
TOFU_AGENT_MODEL_ROUTING_FILE  # CLI path to a complete v2 envelope file
```

Command-line arguments take precedence over environment variables, which take
precedence over the saved `/setup` configuration. When env or CLI owns the
Provider, the panel is explicitly read-only so it cannot pretend to save a
value that startup configuration would override. No model name is required in
application code, so an operator can replace or upgrade the model without
redeploying each consumer.

The default path is `~/.config/tofu-agent/provider.json`; override it with
`TOFU_AGENT_CONFIG_PATH`. API keys and custom-header values are Fernet-encrypted
and never returned to the page or API. By default the encryption key is the
adjacent `.provider.json.key`; `TOFU_AGENT_CONFIG_KEY` can inject it instead.
Move the configuration and key together when migrating a server, or save the
Provider again on the new host.

If a caller must bring its own endpoint, pass exactly one request-level block;
`endpoint` is an alias for `base_url`:

```json
{
  "messages": [{"role": "user", "content": "Hello"}],
  "provider": {
    "endpoint": "https://models.example/v1",
    "api_key": "sk-...",
    "model": "model-name"
  }
}
```

Provider secrets use redacting value types, are never returned in results or
capabilities, and one-shot provider slots are disposed at terminal settlement.

## Use the remote SDKs

Python, sync or async:

```bash
pip install tofu-sdk
```

```python
from tofu_sdk import AsyncTofu

async with AsyncTofu(
    base_url="https://tofu-agent.internal",
    api_key="sidecar-token",
) as tofu:
    result = await tofu.agents.run(
        messages=[{"role": "user", "content": "Summarize this repository"}],
        config={"tools": ["search", "fetch"]},
    )
    print(result["content"])
```

TypeScript/JavaScript (Node 18+, browsers, workers, Deno, and Bun):

```bash
npm install @rangehow/tofu-sdk
```

```ts
import { Tofu } from '@rangehow/tofu-sdk';

const tofu = new Tofu({
  baseUrl: 'https://tofu-agent.internal',
  apiKey: 'sidecar-token',
});

const result = await tofu.agents.run({
  messages: [{ role: 'user', content: 'Summarize this repository' }],
  config: { tools: ['search', 'fetch'] },
});
console.log(result.content);
```

Both SDKs generate a stable idempotency key for retried runs. `agents.start`
returns HTTP 202 immediately; `agents.stream` submits once and resumes the task
stream from the last absolute event sequence after a transport drop.

## Single-shot runs (harness integration)

Eval harnesses and CI jobs that cannot manage a long-lived sidecar use the
single-shot contract: one process, one task, one JSON result.

```bash
tofu-agent run --model-routing-file model-routing.json \
  --task-file /tmp/task.txt --cwd /work/repo \
  --timeout-s 7200 --trajectory tofu-native --output result.json
```

- `--task` / `--task-file`: the instruction (file wins). `--cwd` exposes a
  project root to the agent tools; `run_command` and the file tools resolve
  against it.
- `--tools`: comma-separated tool tags or `'*'`; the default keeps the
  storage-free policy, under which project-file and shell tools are already
  enabled and durable memory/scheduler stay off.
- `--trajectory`: embed a flattened trajectory (`sharegpt`, `openai-finetune`,
  `anthropic`, `tofu-native`, `atif`) in the result. `atif` is ATIF v1.3
  (Agent Trajectory Interchange Format), the shape harbor/terminal-bench
  trajectory viewers consume.
- Exit codes: `0` done, `2` configuration error, `3` timeout, `4` permanent
  agent error, `5` aborted, `6` retriable upstream error (rate-limit /
  gateway outage / network after the in-run retry budgets — a harness may
  rerun the trial). The result JSON carries `ok`, `status`,
  `finish_reason`, `content`, `usage`, `n_tool_rounds`, and `error`; the
  `error` envelope carries `kind` and `retryable` for attribution.

Unattended semantics: write tools (file edits, `run_command`) execute
without human approval because no client is attending; tools in the
always-confirm partition (scheduling, durable memory, ...) fail closed
instead of blocking.

The default `pip install tofu-agent` is the slim headless runtime: the LLM
loop, tools, network, and MCP — sized for eval containers. Document/media
parsing (PDF, Office formats, web extraction) is lazy-imported by the
features that need it and lives in `pip install tofu-agent[full]`; the full
workspace installer pulls that extra automatically.
## Headless state contract

The lightweight runtime deliberately has one simple guarantee:

- Runs, idempotency records, and replay events live in bounded process memory.
- They can be resumed after a network disconnect while that process is alive.
- They do not survive a process restart and never silently create a database.
- The managed Provider saved by `/setup` is the only intentionally durable
  sidecar configuration. Its standalone encrypted file does not persist tasks,
  messages, or conversations.
- Durable memory, knowledge bases, cross-conversation state, and long-lived
  scheduling therefore stay on the full application; network, project-file,
  MCP, custom, media, and in-process orchestration tools remain available.
- Use the full application when durable conversations, cross-process workers,
  billing, accounts, or long-lived scheduling are required.

Inspect the exact installed contract at `GET /api/v1/capabilities`. See the
[developer runtime guide](https://github.com/rangehow/ToFu/blob/main/docs/DEVELOPER_RUNTIME.md)
and [headless API reference](https://github.com/rangehow/ToFu/blob/main/docs/contracts/HEADLESS_API.md)
for request/event details.

## Standalone Agent Harness Database (`tofu-harness-db`)

Need durable, branchable, crash-safe agent execution state outside the full Tofu workspace (for LangGraph, Claude Agent SDK, Vercel AI SDK, or custom harnesses)? Tofu ships a standalone, dual-licensed (`MIT OR Apache-2.0`), **100% pure-Rust** three-layer Agent Harness Database stack with zero C-SQLite or sidecar vector-DB dependencies:

| Layer / SDK | Package | Responsibility |
|---|---|---|
| Storage kernel | [`packages/tofu-engine`](packages/tofu-engine/README.md) | `#![forbid(unsafe_code)]` COW B+Tree, `TWB1` single-`fdatasync` WAL, Leader-Follower Group Commit, per-block/frame random-nonce AES-256-GCM, `ReadOnlyShadowVfs`, and 12-seed / 72-crash DST |
| Hybrid memory index | [`packages/tofu-harness-index`](packages/tofu-harness-index/README.md) | Transactional COW-KV Unicode/CJK Okapi BM25 + pure-Rust HNSW vector ANN + RRF — forks and merges in O(1) with branches |
| Agent Harness DB | [`packages/tofu-harness-db`](packages/tofu-harness-db/README.md) | Execution DAG, O(1) writable COW branches, structural diff & 3-way semantic merge, certified O(delta) context cursors, idempotent tool ledgers, `recover_frontier()`, time-travel checkpoints, HTTP/JSON/SSE server, CLI, and C-ABI |
| Python SDK | [`packages/tofu-harness-py`](packages/tofu-harness-py/README.md) | GIL-releasing PyO3 (`abi3-py310`) native extension, `AsyncHarnessDB`, LangGraph `TofuHarnessSaver`, and Agent SDK `TofuAgentSession` |
| TypeScript / Node SDK | [`packages/tofu-harness-ts`](packages/tofu-harness-ts/README.md) | Zero-dependency `@tofu/harness-db` client (Node 20+/22+), managed Rust server launcher, and scoped SSE streaming |

Matched-durability (`Durability::Strict`) `--release` benchmarks on `ext4` HDD against tuned SQLite `3.46.0` (`WAL + synchronous=FULL + 64 MiB cache + FTS5`) and `sync_data` JSONL — including explicit negative controls (1-worker HDD commit `0.81×`, cold open P99, 2k small-corpus hybrid query P50, and raw unhashed 50k bulk load) — are published in [`benchmarks/harness_db_bench/RESULTS.md`](benchmarks/harness_db_bench/RESULTS.md) (50k-step certified continuation `0.020 ms` / **3,559×** vs SQLite & **7,440×** vs JSONL; 256 branches `1.17 MB` / **470×–617×** smaller & `0.121 ms` structural diff; 8-worker Strict writes **5.02×** throughput / **56.3×** lower P99; real `SIGKILL` zero-loss recovery in `2.92 ms` with 100% tool-receipt reuse). See [`docs/TOFUDB_HARNESS_DATABASE.md`](docs/TOFUDB_HARNESS_DATABASE.md) for the full architecture and evidence ledger.

## Run the full workspace

The full product adds conversations, browser UI, durable storage, accounts,
papers and media libraries, scheduling, and operational controls.

| Platform | Start |
|---|---|
| Windows | Download `Tofu-Setup-*-win64.exe` from the [latest release](https://github.com/rangehow/ToFu/releases/latest). |
| macOS | Download `Tofu-<ver>-macos-arm64.dmg` or `Tofu-<ver>-macos-x86_64.dmg` from the [latest release](https://github.com/rangehow/ToFu/releases/latest), or use `install.sh`. |
| Linux | `curl -fsSL https://raw.githubusercontent.com/rangehow/ToFu/main/install.sh \| bash` |
| Coding agent | Paste the [one-line prompt](#install-with-a-coding-agent) into Codex, Claude Code, OpenCode, or another agent (Linux/macOS). |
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

For an existing checkout, run `bash install.sh --no-update`. Agents can use
`bash install.sh --non-interactive --no-update --result-json /tmp/tofu-install-result.json`
(use a new receipt path each run); add `--no-launch` for setup only. No provider
key is needed to start. See [installation and automatic recovery](docs/INSTALL.md)
for safe reruns, secret-file input, mirrors, and machine-readable outcomes.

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

This is the maintained first-hop map for the distributable Agent runtime and
its integration boundaries. The full subsystem catalogue lives in
`docs/README.md`.

```text
├── tofu_agent/
│   ├── __init__.py
│   ├── cli.py
│   ├── models.py
│   ├── runtime.py
│   ├── server.py
│   ├── provider_setup.py
│   ├── provider_store.py
│   └── setup_ui/
│       ├── index.html
│       ├── setup.css
│       └── setup.js
├── clients/
│   ├── python/
│   │   └── tofu_sdk/
│   └── typescript/
│       └── src/
├── lib/
│   ├── llm/
│   ├── llm_dispatch/
│   ├── tasks_pkg/
│   │   ├── compaction/
│   │   ├── handlers/
│   │   └── orchestrator/
│   ├── byo/
│   └── provider/
├── packages/
│   └── tofu-search/       # standalone search/fetch distribution
├── plugins/
│   └── tofu-trading/      # optional entry-point application plugin
├── docs/
│   ├── README.md            # first-hop documentation map
│   ├── contracts/           # machine-readable behavior contracts (API, events, tools)
│   ├── proposals/           # design records (problem/decision/alternatives)
│   ├── runbooks/            # operational procedures
│   └── DEVELOPER_RUNTIME.md
├── tests/             # domain-grouped suites mirroring lib/ (tests/<domain>/test_*.py)
│   ├── agent_core/
│   ├── server/
│   ├── tasks_pkg/
│   └── ...            # see tests/README.md for the full domain map
├── scripts/
│   └── check_developer_runtime_artifacts.py
├── frontend/
├── routes/
├── server.py
├── serverctl.py    # exec shim -> tofu ctl
├── Dockerfile
├── pyproject.toml
└── MANIFEST.in
```

## Security

- Tokenless headless mode is loopback-only; a non-loopback CLI bind is refused.
- `/setup` assets may load publicly, but the APIs that read, test, or mutate the
  Provider use the same bearer token as Agent APIs; cross-site setup requests
  are rejected.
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
