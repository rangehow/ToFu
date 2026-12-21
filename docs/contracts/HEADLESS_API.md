# Tofu Headless API Guide

> Tofu's full backend is a fully featured agent foundation. This document is
> the canonical reference for **API-only callers** of that full application —
> SDKs, CLIs, n8n/Zapier nodes, custom backends, evaluation harnesses, and
> scripts.

Install the native application with [the workspace installer](../INSTALL.md).
The installed server supports headless HTTP and SSE through the same v4 routes
and selected storage authority as the browser. The examples below use that
server. Instructions for the retired, separately packaged Python runtime are
retained only where needed to read historical evidence.

The [TypeScript SDK](../../clients/typescript/README.md) consumes the native
runtime envelope with the authenticated owner's credential.

If you only want to drop Tofu into an OpenAI- or Anthropic-SDK app,
skip to the [Compatibility adapters](#compatibility-adapters) section
— it's a one-liner.

---

## 1. Surfaces at a glance

| Surface             | Path prefix     | Best for                                       |
|---------------------|-----------------|------------------------------------------------|
| **Tofu v4 bootstrap** | `/api/v4/meta`, `/api/v4/openapi.json` | Version negotiation and the canonical v4 contract |
| **Tofu native v4**  | `/api/v4/*`     | Full feature surface (the retired `/api/v1` and `/api/v3` majors return 426) |
| **OpenAI compat**   | `/v1/...`       | Existing code using `openai` / `langchain-openai` / OpenWebUI / LangChain / Cline / Aider / Continue.dev |
| **Anthropic compat**| `/v1/messages`  | Existing code using the Anthropic SDK / Claude Code-style tools |
| **Browser transports** | `/api/...`   | Streaming, uploads, redirects, and binary assets used by the UI |

Self-describing endpoints:

* `GET /api/v4/meta` — API/schema/server build and minimum client builds
* `GET /api/v4/openapi.json` — canonical, generated v4 OpenAPI 3.1 contract
* `GET /api/openapi.json`  — full OpenAPI 3.1 spec
* `GET /api/openapi.yaml`  — same, YAML
* `GET /api/docs`          — interactive **Swagger UI**
* `GET /api/redoc`         — alternative ReDoc viewer
* `GET /api/v4/capabilities` — runtime model/tool/agent registry

New clients probe `/api/v4/meta` before performing operations. The canonical
contract is in `cutover` (`activeByDefault: true`): the release assembly
defaults `ACTIVE_API_MAJOR` to 4, `API_V4_ENABLED` is on, and the full product
surface is served under `/api/v4` — every route carries identical behaviour
wrapped in the `{data, meta}` envelope. The web and TypeScript clients
consume v4. Old `/api/v1` and `/api/v3` calls return 426 with the v4 metadata
URL.

---

## 2. Authentication

One credential, with transports suited to each client:

| Use case            | How                                        |
|---------------------|--------------------------------------------|
| Browser / UI        | API key installed as the HttpOnly `tofu_session` cookie by the first `?token=` visit |
| Programmatic / CI   | **Bearer API key** — `Authorization: Bearer tofu_live_…` |

API keys are issued by the admin (Settings → API Keys, or the CLI
`tofu keys create …`). Every key has:

* a **prefix** (e.g. `tofu_live_a3f2c1`) — public, shown in the UI
* a **scope set** drawn from the closed enum below
* per-key **rate limits** (RPM and tokens-per-day; either may be 0 = unlimited)
* optional **expiration**

### 2.1 Issuing a key (admin)

```bash
curl -X POST https://your-tofu/api/v4/keys \
  -H "Authorization: Bearer tofu_admin_…" \
  -H "Content-Type: application/json" \
  -d '{
    "name": "build-bot",
    "scopes": ["chat","tasks","agents:translate"],
    "rate_limit_rpm": 60,
    "rate_limit_tpd": 1000000
  }'
```

The plaintext token is in the response's `token` field — **shown only
once.** After that, only its SHA-256 hash is stored.

### 2.2 Scope vocabulary

| Scope                | Grants                                                  |
|----------------------|---------------------------------------------------------|
| `chat`               | `/api/v4/chat/completions`, `/v1/chat/completions`, `/v1/messages` |
| `tasks`              | All `/api/v4/tasks/*`                                  |
| `conversations`      | All `/api/v4/conversations/*`                          |
| `files`              | All `/api/v4/files/*` (uploads, attachments)           |
| `agents:paper`       | Paper report / translate                               |
| `agents:translate`   | Generic translation                                    |
| `agents:swarm`       | Swarm orchestration                                    |
| `agents:scheduler`   | Cron / proactive agent                                 |
| `agents:memory`      | Memory layer                                           |
| `agents:browser`     | Server-side fetch                                      |
| `agents:trading`     | Trading                                                |
| `agents:image`       | Image generation                                       |
| `agents:mcp`         | Outbound MCP client management                         |
| `agents:run`         | `/api/v4/agent/run` (single-call agent runtime)        |
| `mcp:serve`          | Unified ToFu MCP Streamable HTTP server (`/mcp`)       |
| `mcp:memory`         | Optional fine-grained MCP domain scope: Owner/Project Memory |
| `mcp:knowledge`      | Optional fine-grained MCP domain scope: Knowledge Studio |
| `mcp:research`       | Optional fine-grained MCP domain scope: Paper/Research Pipeline |
| `mcp:office`         | Optional fine-grained MCP domain scope: Office Board   |
| `mcp:search`         | Optional fine-grained MCP domain scope: Pure-Rust Search |
| `mcp:conv`           | Optional fine-grained MCP domain scope: Conv-Supervision 5 primitives |
| `providers`          | Owner model-routing and ProviderAccess management       |
| `webhooks`           | Outbound signed webhook subscriptions & delivery history |
| `capabilities`       | (public)                                               |
| `usage`              | Per-key analytics                                      |
| `admin`              | Implies every other scope; can manage keys/webhooks    |

### 2.3 Rate limit headers

Every authenticated response with configured key limits carries (`packages/tofu-front-rs/host/src/rate_limit.rs`):

```
X-RateLimit-Limit-Requests:      60
X-RateLimit-Remaining-Requests:  58
X-RateLimit-Reset-Requests:      42s
X-RateLimit-Limit-Tokens:        1000000
X-RateLimit-Remaining-Tokens:    998213
X-RateLimit-Reset-Tokens:        31200s
```

HTTP `429 Too Many Requests` also carries `Retry-After: <seconds>`.

### 2.4 Opt-in CORS (`TOFU_CORS_ORIGINS`)

Cross-origin browser requests to `/api/*`, `/v1/*`, and `/mcp` are denied by default (emitting zero `Access-Control-*` headers). Operators may set `TOFU_CORS_ORIGINS` (comma-separated origins such as `https://app.example.com,http://localhost:3000`, or `*`) to enable pre-auth `OPTIONS` preflight and CORS response headers (`packages/tofu-front-rs/host/src/cors.rs`).

### 2.5 Unified OpenAPI 3.1 & Offline Interactive Docs

* `GET /api/v4/openapi.json` serves the complete unified OpenAPI 3.1 specification (all published `/api/v4/*`, `/v1/*`, and `/mcp` routes merged with v4 contract metadata and schemas).
* `GET /api/docs` and `GET /api/redoc` serve 100% offline, self-contained HTML/CSS/JS interactive explorers with zero external CDN dependencies (suitable for air-gapped or campus intranet environments).

### 2.6 Unified ToFu MCP Server (`/mcp` & `tofu mcp-serve`)

External agents (Claude Code, Cursor, Codex CLI, Antigravity) can connect directly to ToFu's unified `rmcp`-based MCP server over either transport:

* **Streamable HTTP (`POST`/`GET`/`DELETE /mcp`)**: Bearer PAT authenticated (`mcp:serve` scope, plus optional domain restrictions via `mcp:memory`, `mcp:knowledge`, `mcp:research`, `mcp:office`, `mcp:search`, `mcp:conv`). Supports `?profile=all|memory|knowledge|research|office|search|conv`.
* **Stdio CLI (`tofu mcp-serve --profile <all|memory|knowledge|research|office|search|conv>`)**: Runs pure-Rust search (`packages/tofu-search/rust/src/mcp_server.rs`) and repo-native Project Memory (`tofu project-memory mcp`) directly in-process, while bridging live server domains (`knowledge`, `research`, `office`, `conv`, Owner Memory) over `/mcp`.

---

## 3. Native v4 API

> **Wire envelope:** every v4 success response wraps the payload in
> `{data, meta}` (`meta.requestId`, `meta.serverTimeMs`); generic errors use
> RFC 7807 `application/problem+json` (`type`/`title`/`status`/`detail`/`code`
> plus branchable extension fields). The examples below show the **unwrapped
> domain payload** — what the SDKs and the web transport hand back after
> peeling one envelope layer — so `{"ok": true, ...}` bodies below arrive on
> the wire as `{"data": {"ok": true, ...}, "meta": {...}}`.

### 3.1 `POST /api/v4/chat/completions`

The headless analog of the UI's `/api/chat/start` + `/stream`. Reuses
the same orchestrator — every Tofu capability (tool use, thinking,
fallback chain, MCP, project tools, memory, scheduler) is
available via `config`, except the lanes that need a saved conversation
(background commands, timers, local sub-agents; see "No saved
conversation" below).

The native blocking provider completion selects the configured owner model
through the canonical routing catalog. It resolves the bound credential,
deployment headers and provider wire model before dispatch. SQLite supports
standalone blocking requests with no conversation label when its sidecar
advertises the checkpoint capability. Admission and terminal settlement each
commit the owned task row and its event together. Blocking completions and
blocking Agent calls require the provider's terminal completion evidence. An
upstream success status with a missing completion reason or an error payload
returns 502 and records a terminal task error. A completed task's Proof
and event replay remain available to its owner after an API restart. With the
SQLite streaming capability, the same standalone task journal also tracks an
OpenAI provider stream. Its ordered deltas and terminal event remain replayable
if the caller disconnects. Stop acknowledges the stored cancellation request,
and the relay settles the task as aborted. Cold replay retains the committed
partial result and aborted event. Conversation-bound requests require separate
storage support.

**Body**

```jsonc
{
  // Required native identity. Provider preference is separate from identity.
  "model": {"creator_id": "anthropic", "model_id": "claude-opus-4-7"},
  "routing": {"preferred_provider_id": "provider-anthropic"}, // optional
  "messages": [
    {"role":"system","content":"…"},
    {"role":"user","content":"Hi"}
  ],
  "tools": [...],                                       // optional, OpenAI-shaped
  "tool_choice": "auto",                                // optional
  "response_format": {"type": "json_object"},           // optional; forwarded to the engine (JSON mode)
  "temperature": 1.0,
  "max_tokens": 32768,
  "stream": false,                                      // true → SSE
  "config": {                                           // Tofu-specific, see /capabilities
    "thinkingDepth": "high",
    "searchMode": "multi",
    "fetchEnabled": true,
    "memoryEnabled": true,
    "projectPath": "",
    "agentBackend": "builtin",
    "mcpEnabled": true,
    "tools": {
      "toolSearch": "local",
      "programmaticCalling": "off",
      "nativeExposure": "full"
    },
    "responses": {
      "transport": "sse",
      "reasoningMode": "standard",
      "verbosity": "medium",
      "imageDetail": "auto"
    },
    "orchestration": {
      "multiAgent": "full"
    },
    "disableModelFallback": false
  },
  "conversation_id": "my-headless-job-001",             // optional
  "idempotency_key": "uuid-or-anything-stable",          // optional, replays cached response
  "timeout_s": 600
}
```

**MCP scope decision.** MCP tools are search-only (owner decision 2026-11-13,
[tools_execution.md](../modules/tools_execution.md#mcp-boundary)). A headless
request, `tools: "*"` and the lean prompt profile included, sends no MCP name,
schema or text; connected tools are found with `search_tools` and run with
`execute_tools`. MCP assembly reads no conversation state, so a headless job
label never reaches stored conversation declarations. `mcp: false` /
`mcpEnabled: false` still withholds MCP entirely.

**No saved conversation.** `conversation_id` (or the minted `api-…`,
`agent-…`, `compat-openai-…` / `compat-anthropic-…` label) only names the job.
`/api/v1/chat/completions`, `/api/v1/agent/run` and the OpenAI/Anthropic
compatible agent paths create their task with `saved_conversation=False`, so
nothing the model starts may outlive the response:

- a shell command still running after `AUTO_BACKGROUND_AFTER_S` (120 s) moves
  to the background and returns a `bg_*` handle; its result reaches the model
  at the next round boundary and `poll` waits for it. A handed-off command
  still running when the response ends is stopped;
- `run_command(background=true)`, `timer_create` and an agent
  `schedule_create` targeting `current` or the request's own label are refused
  before anything runs, with a typed `no_saved_conversation` tool error whose
  `nextAction` names the in-request alternative;
- local sub-agents cannot run: their lineage registers in, and their results
  report into, a saved conversation. A `spawn_agents` call (reachable through
  caller-supplied schemas) and `manage_agents` `assign` are refused the same
  way, before any agent is created or reserved;
- the tool surface says the same: `timer_create` is not offered, nor is any
  tool whose every call registers in, reads from or reports into the request's
  own saved conversation: the swarm family (`spawn_agents`,
  `get_agent_result`, `send_agent_message`, `get_agent_messages`,
  `set_approval_delegate`), the retained-agent family (`manage_agents`,
  `list_agents`), working facts (`read_working_facts`, `record_working_fact`) and the project
  mailbox (`send_project_message`, `get_project_messages`,
  `consider_project_message`). A server-assembled tool surface therefore never
  resolves the multi-agent backend to `local_swarm`. Each family declares those
  names in `ToolSpec.saved_conversation_tools`, and the registry withholds them
  before routing or Tool Search see them, so they are absent from both the wire
  and the executable catalog; routed exposure is not the gate, because
  searchable families bypass it. The working-facts context block is not
  composed either. Owner- and task-scoped neighbours stay offered:
  `schedule_*`/`timer_manage` (command, python and prompt jobs, or agent turns
  in an existing conversation), the task's isolated-workspace
  `integration_checkpoint`/`integration_submit`, and reads of other owned
  conversations. The `run_command`
  description states the handoff and where its result arrives, and its
  `background` parameter that it is unavailable; `poll` describes only `bg_*`
  command handles and tasks in other conversations, `kill` only `bg_*` command
  handles; and the agent-schedule target hint omits `current`.

Decision record. Problem: the task ran under a label that is never created,
yet commands were handed to the background after 60 s and the model was told
their completion "will be shown in the conversation"; the completion settled
as undeliverable and the model lost the result. Decision: one marker, written
only at task creation and read through `packages/tofu-tasks/`
by the handoff gate, the tool handlers and tool assembly. Swarm workers inside
a saved conversation and ordinary conversations are unchanged. Alternatives
rejected: keying on `_inline_messages` (swarm workers carry it inside a real
parent conversation); silently running `background=true` in the foreground (a
server or watcher started that way would hang the request, and the requested
semantics would change unseen); keeping explicit background with poll-only
retrieval as for empty-conversation tasks (the response ends when the model
stops calling tools, orphaning the process and its result). Direct relays
(`/api/v1/chat/stream-direct`, and compatible requests that declare `tools`)
execute no server tool, so they never reach a deferred lane. Specs:
the owning crate's test suite.

The native v4 direct relay requires a completed upstream transport, a successful
HTTP status and a provider terminal event. A refusal or truncated stream emits a JSON error event before
the final `[DONE]` delimiter.

With a canonical routing catalog, `/api/v4/chat/stream-direct` resolves a
structured selection, a model name or a catalog default and sends the
deployment's wire model ID. Existing flat catalogs still accept names and
defaults.
Free requests require an eligible loopback provider with local identity and
explicit zero USD input, output, cache-read and cache-write rates.
When billing is enabled, a wallet-backed caller can also use a priced
OpenAI-compatible loopback route with a verified output limit. The server
reserves funds before opening SSE and requests explicit usage from the provider.
Reusing an admitted `Idempotency-Key` returns 409 without another provider call.
Incomplete usage keeps the original hold and emits `billing_pending_usage`
before the stream delimiter. The server returns 503 before opening SSE when
it cannot verify an eligible route or admit the wallet hold.

Handoff decision record (owner decision 2026-11-03). Problem: keeping every
command in the foreground let one command (a server started without
detaching, an interactive program, a hung build) hold the request until its
deadline, with no way for the model to inspect, stop or work around it.
Decision: a request's task hands off after `AUTO_BACKGROUND_AFTER_S` like every
other composition (`completion_delivery` returns `run`). The command registry
is the result lane: `background_commands.take_run_completions` injects a
finished result once at the task's next round boundary, never after `poll`
already showed it, and a blocking `poll` also returns when another of the
task's commands finishes. `poll` and `kill` are offered for `bg_*` handles, and
a handed-off command reads as aborted once its task is terminal, so it stops
when the response ends. Explicit `background=true` stays refused: a command
the model detaches on purpose is meant to outlive the response. Alternatives
rejected: keeping the foreground (the problem above); a per-command timeout
(destroys running work; models cannot predict durations); publishing into a
synthetic conversation row (the label owns no row, and inventing one weakens
ownership). Specs: the owning crate's test suite.

Sub-agent decision record. Problem: `spawn_agents` stayed offered, so the
request received a launch receipt promising that completions "arrive
automatically", while every worker failed within 0.1 s with `Conversation not
found` because child registration needs the saved conversation the request
does not have. Decision: until sub-agents get their own owner lifecycle for
requests without a saved conversation, the swarm family is withheld and a
stray launch is refused with the typed `no_saved_conversation` error and the
next action to do the work directly in the request. Alternatives rejected:
supporting workers with storage-free lineage (a new owner lifecycle for
results, cancellation and delivery that outlives the response, out of scope
here); offering `spawn_agents` with an "unavailable" description (its context
guidance and routing would still advertise the local Swarm backend, and a tool
whose only outcome is refusal invites a wasted round).

`tools.toolSearch`, `tools.programmaticCalling`, and
`orchestration.multiAgent` apply to every tool-capable provider. They are the
same values the browser settings page offers; an invalid or retired value
normalizes to the default.

- `tools.toolSearch`: `local` (default) defers the declared-searchable
  residual catalog behind Tofu's own `search_tools` + `execute_tools` pair;
  `off` sends every schema directly. Provider-hosted Tool Search is never
  selected; the retired `auto` and `native` values mean `local`.
- `tools.programmaticCalling`: `on` (default) offers programs on every
  tool-capable route, as verified native OpenAI PTC where reviewed
  eligibility allows and otherwise as local JavaScript (`execute_program`);
  `off` withholds them. The retired `auto` means `on`.
- `orchestration.multiAgent`: `full` (default) offers local Swarm workers
  with the parent's authority catalog, minus the leaf-worker denylist;
  `read_only` is an API-only analysis lane. Multi-agent orchestration is
  permanently enabled and has no browser control: the retired `auto`/`off`
  values mean `full`, and the retired `responses.multiAgent` alias is
  ignored. Accepted workers have no concurrency ceiling, so
  `maxConcurrentAgents` and `responses.maxConcurrentSubagents` are ignored.

The headless task routes above have no saved conversation and therefore no
local Swarm backend; only a verified native multi-agent implementation can
serve them. PTC and Multi-agent can be active in the same request because they
solve different task shapes. The `responses.*` controls remain limited to `protocol: responses`
with an effective `responses_profile` of `openai`. See
[Tool Search and direct execution](TOOL_SEARCH_EXECUTION_GATEWAY.md) and the
[OpenAI Responses feature policy](OPENAI_RESPONSES_FEATURES.md).

> **⚠️ Automatic model fallback (important for pinned-model callers).**
> The server admin can configure a global *fallback model* (Settings →
> model defaults). When set, a transient error on your requested model
> causes Tofu to **silently re-run that round on the fallback model** —
> so a request pinned to a structured `model` can return output from a different
> model. The done event / task snapshot expose this via
> `fallbackModel` / `fallbackFrom` / `fallbackReason`, so always inspect
> them if model identity matters. For reproducible runs, benchmarks, or
> evals where you must measure ONLY the requested model, set
> `config.disableModelFallback: true`: the round then surfaces the
> primary error (envelope `context: "fallback-disabled"`) instead of
> switching. The fallback *target* itself is admin-only; this flag is
> the per-request opt-out. Whether a deployment has a fallback model is
> not exposed in `/capabilities` (it's a server secret), so treat the
> opt-out as the safe default for deterministic pipelines.

**Sync response** (`stream:false`):

```jsonc
{
  "ok": true,
  "id": "chatcmpl-…",
  "object": "chat.completion",
  "created": 1701000000,
  "model": "claude-opus-4-7",
  "choices": [{
    "index": 0,
    "message": {"role":"assistant","content":"…","reasoning_content":"…"},
    "finish_reason": "stop"
  }],
  "usage": {"prompt_tokens": 412, "completion_tokens": 1536, "total_tokens": 1948},
  "task_id": "abc123…"
}
```

**Streaming response** (`stream:true`): SSE stream of OpenAI-shaped
`chat.completion.chunk` frames, plus Tofu-native event envelopes
attached as a `tofu` field on chunks for non-text events
(phase, tool_call, snapshots).

Terminal success is evidence-based. A provider stream cut first emits a
`phase` event explaining that the cut partial reply is discarded while Tofu
resends the same request (bounded retries). Compatible streams emit answer
text only at completion, so discarded prose never reaches them. If recovery
is exhausted,
sync mode returns an HTTP error and stream mode emits an `error` object followed
by `[DONE]`; neither mode fabricates `finish_reason: "stop"`. OpenAI- and
Anthropic-compatible endpoints follow the same verdict, using their respective
error channels instead of `stop` / `end_turn`.

The native OpenAI-compatible provider relay requires an upstream `finish_reason`
before marking its task complete. It commits the terminal checkpoint before
forwarding the finish chunk. An HTTP success followed by EOF without that
evidence settles as a task error.

Problem: terminal compatibility projection drifted between the normal event path
and a connection made after completion; late streams omitted finish metadata,
usage and tool handoff. Decision: each compatibility adapter owns one terminal
frame projection for both observations, behind the shared verified Turn verdict.
A failed verdict retains its error channel and waiter cleanup; it never gains a
success frame. OpenAI emits exactly one terminal chunk followed by `[DONE]`;
Anthropic emits `message_delta` followed by `message_stop`, including when no
terminal event remains in the replay page. A done event without a finish field
uses verified task evidence. Content and tool calls remain narration-free.
Alternatives rejected: independent late-response branches reproduce the drift;
replaying raw task deltas would leak intermediate narration; changing execution
or billing state to repair a wire projection would create a second authority.

Anthropic terminal markers use the protocol's
[stop-reason vocabulary](https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons):
internal `context_length` projects to `model_context_window_exceeded`, `max_turns`
to `pause_turn`, other output/budget truncation (`length`, `max_tokens`,
`budget_exceeded`, `incomplete`) to `max_tokens`, and `content_filter` to `refusal`.
Unknown reasons cannot default to `end_turn`. Existing explicit interruption
projection remains unchanged. These are adapter mappings of Tofu's verified
evidence; they do not alter provider retry, continuation or settlement policy.
Specifications: the owning crate's test suite and neighboring
OpenAI/Anthropic compatibility tests.

### 3.2 Generic task lifecycle — `/api/v4/tasks/*`

Once you have a `task_id` (from chat completions, paper, translate,
swarm, etc.), you can drive it uniformly:

```
GET    /api/v4/tasks                 — list (filter by kind, status)
GET    /api/v4/tasks/{id}            — current state (event cursor summary only)
GET    /api/v4/tasks/{id}/events?cursor=N — bounded long-poll cursor replay
GET    /api/v4/tasks/{id}/stream     — SSE replay-from-cursor
POST   /api/v4/tasks/{id}/abort      — graceful stop
DELETE /api/v4/tasks/{id}            — drop a terminal task (admin)
```

Deleting active work requests owner cancellation and returns `409 task_active`;
retry deletion after its terminal frame. It never drops registry/resource
authority underneath a live provider or tool dispatch. A terminal task whose
event or durable row is still settling similarly returns `409 task_settling`.

Cursor-based replay means the consumer can disconnect and reconnect
without losing events. Replay pages are bounded to 128 events and roughly
1 MiB of event JSON (a single larger event remains lossless). Continue with
`next_cursor` until `caught_up=true`; `done` and terminal result fields are
published on that caught-up page. The state endpoint deliberately omits event
bodies and exposes `event_replay.{retained_count,base_cursor,next_cursor}`
instead, so status refreshes never retransmit the replay window.

Chat tasks retain a short process-local late-poller window, then these three
per-task read endpoints fall back to the owner-scoped `task_results` row and
durable event log. A restart or terminal-registry eviction therefore does not
turn a known chat task into 404; a missing or foreign-owner ID remains 404.
Durable sequences can be sparse because provider-ingress deltas are allowed to
remain memory-local, so clients must always advance to the returned
`next_cursor` rather than adding the event count. Intermediate cold pages read
only compact status/clock metadata; the cumulative `content` / `thinking` is
loaded and emitted once on the caught-up terminal page. The list endpoint is a
bounded recent/live registry view, not a durable task-history listing.

Task state and cursor replay also accept `view=durable`. This explicitly reads
the owner-scoped committed chat task and event log even while a live task exists;
an absent committed row returns 404 and never falls back to memory. The default
`view=current` retains live-first behavior. State responses expose
`readSource: live | durable`; repeated or unknown `view` values return 400.
This changes the read projection, never the configured storage backend.
The committed result retains `streamState` alongside `finishReason`, so cold
readers preserve native stream-failure verdicts even when transport is done.
For a conversation attempt that has not settled, the durable state is read from
the committed Turn and attempt its task row names:
- `content`, `thinking` and `updated_at`, and the Turn-owned public fields,
  from the Turn projection;
- `status` from the attempt.

The same holds for a task row restart recovery retired (`interrupted`) while
its attempt is still its Turn's current attempt: recovery settles that Turn
from its durable projection and only flips the row's status, so `content`,
`thinking` and the Turn-owned fields come from that settled projection and
`finished_at` from the row; the cold replay's terminal frame carries the same
content. Once a resume has superseded that attempt, its row is read as stored.

A running checkpoint therefore never decides what a reader sees, and the
response shape is unchanged. Tasks their own attempt settled and tasks without
a conversation are read from their committed row as before
(the owning crate's test suite). A task without a
conversation writes that row once per round, at the round end: a crash between
a round's provider return and its round end drops that round's narration from
its cold row, and `code_exec`'s fenced boundary still writes before code runs
([sampled checkpoints](../modules/task_engine.md#persistence-discipline)).

Problem: a live terminal response alone cannot certify persistent settlement.
Decision: expose the existing durable query with explicit read provenance and
unchanged ownership checks. Alternatives rejected: evicting a live task to test
persistence, restarting a shared application, or reading its database directly.

Terminal task-result metadata exposes
`toolOrchestrationDecisions[]` as a bounded, provider-neutral trace. Each row
separates the selected semantic lanes from their resolved backend
(`programmaticBackend: native_openai | local | off` and
`multiAgentBackend: native_openai | local_swarm | off`). This is offer/routing
telemetry, not adoption evidence: use `programRuns[]` for programs that really
executed, `caller.type=multi_agent` for native worker tool calls, and persisted
`spawn_agents` handles for local Swarm execution.

### 3.3 Capabilities — `/api/v4/capabilities`

Runtime-derived registry of **this** deployment's models, tools,
agents, presets, backends, and config schema. Public; no auth needed.
Use it for client auto-config.

```jsonc
{
  "ok": true,
  "tofu_version": "1.x.x",
  "api_version": "v1",
  "features": {"trading_enabled": false, …},
  "models": [
    {"id":"claude-opus-4-7", "provider":"openrouter", "thinking":true,
     "vision":true, "capabilities":["text","vision","thinking"], …}
  ],
  "tools":  [{"name":"web_search", "group":"search", "description":"…"}],
  "agents": [{"id":"paper.report", "path":"/api/v4/agents/paper/report", "scope":"agents:paper"}],
  "presets": ["off","medium","high","xhigh","max"],
  "backends": ["builtin","codex","claude_code"],
  "scopes":   ["chat","tasks", …, "admin"],
  "config_schema": {…}
}
```

### 3.4 Agents — `/api/v4/agents/*`

Stable façades over higher-level features. Each is scope-gated.

| Endpoint                                | Scope             | Purpose                                |
|----------------------------------------|-------------------|----------------------------------------|
| POST `/agents/paper/report`            | `agents:paper`    | Long-form paper report task            |
| POST `/agents/paper/translate`         | `agents:paper`    | Whole-paper text translation           |
| POST `/agents/translate`               | `agents:translate`| Generic chunked translation            |
| POST `/agents/memory/search`           | `agents:memory`   | Memory similarity search               |
| POST `/agents/browser/fetch`           | `agents:browser`  | Server-side URL fetch (with PDF/HTML)  |
| POST `/agents/image-gen`               | `agents:image`    | Image generation                       |
| GET  `/agents/swarm/status/{task_id}`  | `agents:swarm`    | Swarm sub-agents                       |
| POST `/agents/swarm/abort/{task_id}`   | `agents:swarm`    | Stop a swarm                           |

Paper translation accepts at most 1,000,000 `paper_text` characters (HTTP 413
beyond the limit), produces at most 128 semantic slices, and has a two-hour
task deadline. `force=true` requests fresh slices; an explicit `model` is
strictly pinned. A task becomes `done` only after every validated slice is
confirmed in the owner-scoped artifact repository.

Provider credential rejection detection covers HTTP `401`, or a `400`/`403`/
`422` response whose structured error identifies an invalid/expired API key or
credential (for example Google's `400 INVALID_ARGUMENT` "Please pass a valid
API key"); `402`, `429`, `5xx`, redirects and ordinary `400 INVALID_ARGUMENT`
payload validation errors are excluded. On the synchronous
`POST /api/v4/translate` route, such a rejection records a translate-scoped
provider entry in the owner route-health table, continues to the next candidate
within the same request, skips that provider on later synchronous or
asynchronous chunks/requests, and returns HTTP 503 problem code
`provider_unavailable` only when no healthy candidate remains. The asynchronous
`POST /api/v4/translate/start` and `POST /api/v4/agents/translate` routes share
that owner route-health table with synchronous requests, so a provider rejected
in either path is skipped by both, but they still acknowledge work with HTTP
200 and report terminal failure through the durable task record rather than
returning the synchronous 503 problem. `POST /api/v4/agents/paper/translate`
(the paper pipeline) does not share this translate-route rejection/health
contract. The translate entry uses an independent translate-only health scope,
not the canonical `credential` scope, so other routing consumers are
unaffected.

### 3.5 Webhooks — `/api/v4/webhooks/*`

Subscribe a URL to signed event delivery from the same `PushHub` (`packages/tofu-front-rs/host/src/push/hub.rs`) and outbound delivery engine (`packages/tofu-front-rs/host/src/webhooks_engine.rs`) that power real-time task, deliverable, approval, and chat events.

Endpoints (all require scope `webhooks` or `admin`):

* `GET /api/v4/webhooks` — list owner subscriptions (signing secret omitted)
* `POST /api/v4/webhooks` — create subscription (returns signing `secret` once)
* `PATCH /api/v4/webhooks/{sub_id}` — update `url`, `channel`, `task_id`, `event_types`, `disabled`, or `rotate_secret: true`
* `DELETE /api/v4/webhooks/{sub_id}` — delete subscription
* `POST /api/v4/webhooks/{sub_id}/test` — synchronously send a signed `webhook.test` probe and record the delivery receipt
* `GET /api/v4/webhooks/{sub_id}/deliveries` — list recorded delivery receipts (`?limit=N`)

```bash
tofu webhooks create --url https://my.app/hook --channel chat --events done,approval_required
tofu webhooks test wh_…
tofu webhooks deliveries wh_… --limit 10
```

Every delivered POST includes:
```
X-Tofu-Timestamp: 1701000000
X-Tofu-Signature: v1=<hex hmac-sha256 of "{timestamp}.{body}">
X-Tofu-Subscription-Id: wh_…
X-Tofu-Delivery: whd_…
X-Tofu-Event: done
```

Verify using the per-subscription `secret` (returned once on creation or secret rotation). Subscriptions (`webhooks.subscriptions.v1`) and bounded evict-only delivery receipts (`webhooks.deliveries.v1`) live in pluggable `record.*` storage (TofuDB or SQL Sidecar) keyed by explicit `owner_id`, with an in-memory per-owner subscription cache invalidated directly on CRUD writes (zero hot-path disk I/O on `PushHub` events; legacy `<config_dir>/webhooks.json` entries are imported lazily once on CRUD). The `PushHub` webhook observer is demand-driven (enabled only while at least one enabled subscription exists across owners, or fail-safe during unrefreshed/failed hydration) and bounded by the existing `TOFU_PUSH_EVENT_QUEUE_CAPACITY` retention limit (dropping overflow frames with a warning and atomic counter rather than blocking publishers); cold per-owner storage loads are offloaded so they never stall the observer loop, and delivery/retry tasks cancel cleanly on shutdown. Outbound delivery re-validates fail-closed SSRF rules via `http_client::validate_public_fetch_url_async` on every attempt (DNS errors, loopback, RFC1918, link-local, and cloud metadata IPs fail closed; `TOFU_WEBHOOK_ALLOW_HOSTS` may opt in explicit intranet/local hosts), and retries transient HTTP `429`, `5xx`, and network/timeout failures using the shared `tofu_storage_client::DEFAULT_TRANSIENT_DELAYS_S` schedule (`[1.0, 2.0, 4.0]` s; 4 total attempts) while honoring `Retry-After` headers (capped by `tofu_storage_client::policy::LIVE_AUTHORITY_RETRY_BUDGET_SECONDS`) and reusing the same `X-Tofu-Delivery` idempotency ID.

Note on memory endpoints: `GET /api/v4/memory/search` and `POST /api/v4/memory/{memory_id}/promote` require explicit `agents:memory` scope alongside the rest of `/api/v4/memory/*`.

### 3.6 Real-time push — `WS /api/push`

If you want a single WebSocket multiplexing every channel/task, this
is the same socket the UI uses. Send `{"action":"subscribe", "channel":"chat", "taskId":"…"}`
and the server pushes every event for that task. `packages/tofu-front-rs/host/src/push/hub.rs`
is the sole `PushHub` owner.

### 3.6.1 Streaming event contract — the frontend↔backend sync interface

> **If you are building your own frontend, this is the section you read.**
> The agent runtime emits a fixed vocabulary of JSON events. They flow over
> the `/api/v4/tasks/{id}/stream` replay stream and the `/api/push` WebSocket —
> the same events, regardless of transport.

The vocabulary is **declared, versioned, and machine-discoverable**. The
single source of truth is `packages/tofu-core-rs/src/engine/`;
it is served as the `events` block of `GET /api/v4/capabilities`, so a client
can auto-configure without hardcoding:

> **Contributing to the backend?** If you are *emitting* events (not consuming
> them), see [`EVENTS.md`](EVENTS.md) — the required `build_event` / `EventType`
> discipline, how to add a new event type, and the drift guards. Raw
> `{'type': ...}` dict literals are forbidden.

```jsonc
GET /api/v4/capabilities
→ { …, "events": {
    "contract_version": 1,
    "transports": {
      "sse": ["/api/v4/tasks/<task_id>/stream"],
      "websocket": "/api/push",
      "cursor_replay": "/api/v4/tasks/<task_id>/events?cursor=N"
    },
    "terminal_types": ["done"],
    "interaction_types": ["approval_required","custom_tool_call",
                          "human_guidance_request","stdin_request",
                          "write_approval_request"],
    "categories": {
      "lifecycle": [{"type":"phase","purpose":"…","terminal":false,
                     "requires_response":false,"fields":{…},"since":1}, …],
      "content":   [{"type":"delta", …}],
      "tool":      [{"type":"tool_start", …}, …],
      …
    }
  } }
```

**Every event** is a JSON object with a `type` field plus the fields listed in
its spec. The categories and the most important events:

| Category | Events | Notes |
|----------|--------|-------|
| `lifecycle` | `state`, `phase`, `done`, `error` | `state` is the full snapshot sent first on (re)connect; `done` is the **only terminal** event |
| `content` | `delta` | Incremental assistant output (`content` and/or `thinking`) — append to the live bubble |
| `tool` | `tool_start`, `tool_progress`, `tool_result`, `tool_complete`, `tool_compacted` | Keyed by `toolCallId` + `roundNum` |
| `context` | `round_usage`, `round_committed`, `messages_snapshot`, `compaction`, `compaction_done`, `compaction_resume`, `compaction_request_size`, `memory_prefetch`, `project_external_edit` | Token accounting, durable checkpoints, context-window mgmt |
| `interaction` | `human_guidance_request`, `write_approval_request`, `approval_required`, `stdin_request`, `stdin_resolved`, `custom_tool_call` | **Require a client response** before the task proceeds (see below) |
| `flow` | `flow_iteration`, `flow_planner_done`, `flow_critic_msg`, `flow_new_turn`, `flow_complete` | FlowExecutor chat projection |
| `swarm` | `swarm_phase`, `swarm_inbox_inject`, `swarm_agent_phase`, `swarm_agent_progress`, `swarm_agent_complete`, `swarm_agent_error`, `swarm_agent_tool_call` | Multi-agent orchestration |
| `autopilot` | `autopilot_vu_event`, `autopilot_vu_done`, `autopilot_vu_cancel` | Autonomous-loop value units |
| `artifact` / `scheduler` / `transport` | `artifact`, `timer_poll_check`, `sse_timeout`, `ping` | `ping` (WS keepalive) and `sse_timeout` are transport signals — ignore them |

**Minimal consumer** — the only events a basic frontend MUST handle:

```
state      → render the snapshot (messages, tool rounds)
delta      → append .content / .thinking to the current assistant message
phase      → optional: show a status spinner
tool_start → optional: show "running <toolName>"
tool_complete → optional: show the tool result
done       → finalize; if .error present, render the failure. STOP.
```

**Ordering & guarantees:**

- A stream begins with a `state` snapshot, then a mix of `phase` / `delta` /
  tool events, and ends with **exactly one** terminal `done` (its `error`
  field is set on failure; non-fatal issues arrive as inline `error` events).
- `tool_start` precedes the `tool_result` / `tool_complete` carrying the same
  `toolCallId`.
- Python and TypeScript SDKs enforce the generated `x-tofu-sdk-streaming`
  budgets in `contracts/api_v4.yaml`: 16 MiB per UTF-8 line and event, counting
  fields/comments and normalized LF delimiters. Overflow closes the response
  and raises a non-retryable local `stream_resource_exhausted` / 413 error;
  it never reconnects repeatedly to the same oversized event. Async reads
  dispatch available complete frames immediately; they do not wait to fill a
  transport chunk. Stream completion, generator close and cancellation release
  the owned response. These parser bounds do not cap the total stream lifetime.
- Every durable event on the SSE/replay stream carries a monotonic `seq`;
  reconnect via `/api/v4/tasks/{id}/events?cursor=<last_seq+1>` (or `/stream`).
  SDKs retain the largest valid integer sequence and do not advance for
  missing, boolean or malformed values. A decimal SSE `id` supplies `seq` only
  when the JSON payload has no `seq`. Named terminal frames end replay without
  an extra status request.

**SDK ownership decision.** Problem: monolithic client files duplicated event
parsing and mixed public methods with response lifetimes; a borrowed HTTPX pool
could override the SDK's credentials. Decision: public facades assemble explicit
protocol, transport, stream and resource owners. Python readers share one event
decoder; both languages consume the same stream fixtures and generated byte
budgets. Complete blank-line-delimited frames dispatch JSON objects, multiple
`data:` lines are joined, and unfinished EOF frames are discarded according to
[SSE interpretation](https://html.spec.whatwg.org/multipage/server-sent-events.html#event-stream-interpretation).
SDK-specific credentials, user agent and timeout apply per HTTPX request; only
an internally created pool is closed by the SDK. Error bodies remain intact,
with canonical kind and retry metadata projected by the protocol owner.
Alternatives rejected: separate sync/async event semantics permit replay drift;
mutating a shared client's defaults leaks configuration across SDK instances;
closing a borrowed pool breaks its other consumers. Wire schemas and public
resource methods remain unchanged. Owner map: `clients/AGENTS.md`.

The Rust task-backed completion and agent routes admit a task by committing its
owner-scoped checkpoint with the first `start` event. During streaming, each
replayable delta commits before the corresponding live frame is sent. The
terminal task state and its `done`, `error`, or `aborted` event commit in one
storage transaction. A conflicting event sequence rolls back the checkpoint.
Task lookup and replay use the same owner and task ID returned by the route.

**Interaction events** pause the task until the client replies. Each carries a
correlation id you echo back to the matching endpoint:

| Event | Correlation id | Reply via |
|-------|----------------|-----------|
| `human_guidance_request` | `guidanceId` | `POST /api/v4/chat/human-response` — `{guidanceId, response}` |
| `stdin_request` | `stdinId` | `POST /api/v4/chat/stdin-response` — `{stdinId, input, eof?}` |
| `write_approval_request` | `approvalId` | `POST /api/v4/project/write-approval` — `{approvalId, approved}` |
| `custom_tool_call` | `callId` | `POST /api/v4/tasks/{id}/tool_result` — `{call_id, content, is_error?}` |

`custom_tool_call` is emitted only for request-scoped client-mode tools
([CUSTOM_TOOLS.md](../CUSTOM_TOOLS.md)); it also carries `roundNum`,
`toolCallId`, `toolName` and `arguments`.

A `stdin_resolved` event clears a pending `stdin_request` prompt. The
`approval_required` event is a generic gate emitted by mode-based external
backends; resolve it through the same write-approval endpoint.

**Versioning:** `contract_version` bumps only on a *breaking* change to an
existing event's shape (a field removed/renamed/retyped). New event types and
new optional fields are additive and do **not** bump it. Clients should ignore
unknown FIELDS freely; an unknown event TYPE means the server is newer than
your vocabulary — informational types (`phase`, `tool_progress`, `presence`,
`sse_timeout`, `ping`) may be ignored, but a reconstruction that skipped
durable types must not be presented as authoritative: resync from the
snapshot instead (see docs/contracts/EVENTS.md §Versioning). A server-side drift test
(the owning crate's test suite) guarantees the registry stays in lockstep with
what the runtime actually emits and what the bundled frontend consumes.

### 3.7 Model routing and ProviderAccess

> The owner configures service access once, so ordinary callers supply only a
> Tofu URL, token, and structured Model identity. One-run access uses the same
> complete v2 aggregate; inline endpoint/key/model blocks do not exist.

The persistent authority and runtime request are separate layers:

#### 3.7.1 Persistent model routing — `/api/v4/model-routing`

The owner-scoped [`tofu.model-routing/v2`](../../contracts/model_routing_v2.schema.json)
aggregate is the sole model/provider authority. It separates official model
identity, ProviderAccess, Connection, encrypted Credential metadata, Offering,
and Deployment. Every write is revision-CAS; callers never encode a provider
inside a model string, and plaintext credentials never enter the aggregate.

| Endpoint | Scope | Purpose |
|---|---|---|
| `GET /api/v4/model-routing` | `providers` | Read the redacted owner aggregate and revision |
| `PUT /api/v4/model-routing` | `providers` | CAS-replace the complete aggregate |
| `GET/POST /api/v4/providers` | `providers` | List/create ProviderAccess bundles |
| `POST /api/v4/providers/probe` | `providers` | Probe an endpoint and return a secret-free ProviderAccess draft without persisting it |
| `GET/PATCH/DELETE /api/v4/providers/{provider_id}` | `providers` | Read/CAS-replace/delete one bundle |
| `PUT /api/v4/model-routing/credentials/{credential_id}/secret` | `providers` | Replace one encrypted secret outside the aggregate |
| `POST /api/v4/model-routing/migration/{plan,commit}` | `providers` | Preview/commit the one-way legacy migration |

Native chat selects an official model with
`{"creator_id":"…","model_id":"…"}` and may add
`routing.preferred_provider_id`. A provider-scoped pending identity uses
`{"provider_id":"…","offering_id":"…"}`. The dispatcher computes a
bounded candidate set, mints request-scoped slots, records a route snapshot,
and disposes the slots on completion.

Non-chat model calls follow the same rule. Image, audio/transcription, TTS, and
`POST /v1/embeddings` list or mint only routes visible to the authenticated
owner. A model string never authorizes access to another owner's provider, and
an unavailable v2 route cannot fall back to process-global environment keys.

#### 3.7.2 Single-call agent runtime — `POST /api/v4/agent/run`

Submit a headless request against a configured provider. Omit `model` to use
the owner's configured default, or supply an exact model identity.

```json
{
  "messages": [{"role": "user", "content": "Summarize these notes"}],
  "model": {"provider_id": "example-provider", "offering_id": "example-offering"},
  "routing": {"preferred_provider_id": "example-provider"},
  "trajectory": "summary",
  "stream": false
}
```

A structured selection resolves the exact owner-scoped model. The direct
headless route supports `preferred_provider_id` for routing. TofuDB and
SQLite support standalone text requests against explicitly free local
inference. The catalog must contain the selected deployment with a
loopback connection, local identity and explicit zero rates for input,
output, cache reads and cache writes. An unavailable selection enters the
normal request or task error path.

Blocking success carries `task_id`, `status`, `content`, `output`, `model`,
`provider_id`, `finish_reason`, and `usage`. Use `none`, `summary`, `full`, or
`atif` for `trajectory`. When requested, the blocking response includes a
`trajectory` object (`ATIF-v1.7` for `"atif"`, or `mode` + `steps` for
`"summary"` / `"full"`). Provider credentials come from the configured owner
catalog.

**Unified built-in agent loop (`AgentRunner` + `workspace` / `profile`).**
When a `POST /api/v4/agent/run` or `POST /api/v4/chat/completions` request
supplies a local `workspace` directory (or selects a built-in coding
`profile`: `"minimal"`, `"coding"`, or `"full"`) without external `custom__`
client tools, the server routes execution directly through the single
authoritative `tofu-core-rs::engine::agent_runner::AgentRunner`
(`TaskExecutionPort::run_headless_agent`) instead of degrading to a single bare
HTTP completion with a synthetic 1-step trajectory. Built-in tools execute in
real multi-round loops inside `workspace` with session-scoped
`read_before_edit`, scratch-file output offloading, optional
`reasoning_effort` (`off|none|minimal|low|medium|high|xhigh|max`), and real
multi-step `trajectory: "atif"` (`ATIF-v1.7`, Harbor `0.28.0+` strict schema)
export. Missing or non-directory `workspace` paths fail closed with HTTP `400`
(`invalid_workspace`). Responses also include Turn-1 cleanliness telemetry
(`wire_tools`, `system_prompt_bytes`, `tool_schema_bytes`). Headless
conversations created through `POST /api/v4/conversations` (and `conversation_create`)
converge on the same `ToolProfile` / `DEFAULT_HEADLESS_MAX_TOKENS` (`16384`)
defaults (`presentationSurface: "headless"`, `toolProfile: "minimal"` unless
overridden) and preserve all persisted settings (`workspace`, `toolProfile`,
`systemPrompt`, `disabledTools`, `reasoningEffort`, `maxTokens`) across
`POST /api/v4/conversations/{id}/intervene` follow-up turns. Requests with
`custom__` client tools continue using `ClientOnlyToolPort` and
`POST /api/v4/tasks/{id}/tool_result`.

Set `"async": true` or send `Prefer: respond-async` to receive HTTP 202
with `task_id`, `status` and `location`. The response also sets `Location`
and `X-Tofu-Task-Id`. Follow the task's v4 stream and replay cursor. An
accepted task records an error if the provider fails to return terminal
completion evidence.

With an authenticated wallet and enabled billing, standalone asynchronous
text requests with a structured selection and empty or absent `tools` use
the native metered session. In scoped session paths, an identical request
with the same `Idempotency-Key` reopens its task. The wallet confirms
settlement before the task reports success.

Requests with a top-level catalog of explicit `custom__` client tools require
streaming or asynchronous admission. Streaming returns `X-Tofu-Task-Id` and
the task's canonical SSE events. Asynchronous admission returns the task
location and the same events via its `/stream` endpoint. Send the
`custom_tool_call` event's `callId` to
`POST /api/v4/tasks/{id}/tool_result` as `call_id`, together with `content`.
The session resumes the provider using the result and writes the terminal
record and event together. Structured model and provider-offering selections
use the owner's model-routing authority. A plain model ID or an omitted model
uses the existing direct route selector on TofuDB when wallet billing is
inactive. Wallet-backed client tools require a standalone request with no
tenant or conversation label. SQLite also requires its owner-scoped sidecar
capability for client tools. TofuDB binds wallet-backed tasks to the selected
storage tenant.
With an authenticated wallet and enabled billing, both authorities accept a
structured selection for paid OpenAI Chat Completions or Anthropic Messages
from a local identity on a loopback provider. All four USD rates must be
explicit. TofuDB also
accepts authorized explicit-zero deployments in this scope. SQLite keeps its
loopback requirement for zero-price deployments.
The session keeps the selected deployment and revalidates its exact price
before authorizing each physical request. Each verified round settles before
the next client-tool handoff or successful terminal event. If actual usage
cannot be established, the task reports `billing_pending_usage` and the
wallet retains that round’s hold. Reusing the same `Idempotency-Key` with the
same request returns the existing task and sets `Idempotency-Replay: true`.
A changed request with the same key returns 409. Terminal results and ordered events
remain available after restart. Each replay page for a scoped standalone Headless
task reads the task status, event bounds and events in one storage snapshot.
Any full terminal payload is read from the task version recorded in that snapshot.
Pending client interactions require their live execution process on both authorities.

ATIF uses the ordered working message history when tool exchanges are present:
assistant messages remain agent steps and tool results become observations on
their matching call step, never user prompts. It does not append the same
`toolRounds` and final response again. If only input messages were retained,
native `toolName/toolCallId/toolArgs/toolContent` rounds use the shared causal
replay projector; legacy `tool_calls/results` rows remain readable. Missing or
orphan results are never fabricated as successful execution. Standalone orphan
observations are explicitly marked with their original role/call ID. Equal calls
in separate occurrences remain separate. This is a normalized working-context
export, not byte-exact provider traffic.

**Compacted runs keep every round.** Compaction replaces the working view with
a summary plus a retained tail, so an export built only from that view lost the
folded rounds (12 of 88 TB2.1 baseline trajectories). `_archive_transcript`
now records each fold's full pre-compaction transcript on the task
(`_compaction_archives`), and the exporter emits every view in order, each
message once: messages a view repeats from its predecessor (system prompt,
task, retained tail; calls and receipts matched by call ID, so an L1-cleared
receipt still matches) are skipped in favour of the older, uncleared copy. A
`system` step marks each compaction point (trigger and round number). The archive row remains the
durable authority; the task-local record makes the export complete even where
the conversation store is not readable (headless runtime). `final_metrics`
accepts canonical `prompt_tokens/completion_tokens` as well as historical
`input_tokens/output_tokens` names. Spec:
the owning crate's test suite.

**Gateway child calls are steps too.** `execute_tools` and `execute_program`
run child tool calls that the working transcript never holds as assistant
`tool_calls`; only the gateway call and its aggregate receipt are there. Each
child (a `toolRounds` row whose `source` is `execute_calls`/`execute_program`
or that carries `parentToolCallId`) is exported as an agent step right after
its parent's step, with its own arguments and receipt and an `extra` holding
`origin` (`gateway_child`), `parent_call_id`, `call_source` and `status`. A
batch child has only its `llmRound`; that names the parent when the response
issued one gateway call, else the parent receipt that lists the child's call
ID does; an unproven parent is `null` with `candidate_parent_call_ids`, never
a guess. Program presentation rows (`_programSynthetic`) are not calls, so
`n_tool_rounds` exceeds the exported call count by one per program run.
Spec: the owning crate's test suite.

The embeddable SDK and CLI terminal-success/diagnostic contract is documented in
[DEVELOPER_RUNTIME.md](../DEVELOPER_RUNTIME.md#terminal-success-and-diagnostics).
A settled run may contain valid partial work and an error at the same time.

#### 3.7.3 New scopes

| Scope        | Grants                                  |
|--------------|-----------------------------------------|
| `providers`  | All `/api/v4/providers/*`               |
| `agents:run` | `/api/v4/agent/run`                     |

A typical model-routing + trajectory key is created with:

```bash
curl -X POST /api/v4/keys \
  -H "Authorization: Bearer tofu_admin_…" \
  -d '{"name":"trajectory-pipeline",
       "scopes":["providers","agents:run","tasks"]}'
```

Note that **`agents:run` does not include `chat`**. A key with only
`agents:run` may execute `/api/v4/agent/run` against the owner's v2 authority,
but cannot call `/api/v4/chat/completions`. Add `providers` only when the
client must administer access; ordinary run callers do not need it.

#### 3.7.4 Discovery via OpenAI-compatible `/v1/models`

`GET /v1/models` projects the owner-visible official models. A string is
unambiguous only when one creator owns that `model_id`; otherwise compatible
clients add `tofu.creator_id`. Provider preference is carried separately as
`tofu.preferred_provider_id`, never as a model suffix:

```jsonc
GET /v1/models
Authorization: Bearer tofu_live_…
→ {
  "object": "list",
  "data": [
    {"id":"gpt-5.6","object":"model","owned_by":"openai",
     "tofu":{"creator_id":"openai"}},
    {"id":"deepseek-v4-pro","object":"model","owned_by":"deepseek",
     "tofu":{"creator_id":"deepseek"}}
  ]
}
```

Stock OpenAI SDKs (Python `openai`, JS `openai`, LangChain, Cline,
Aider, OpenWebUI) populate their model dropdowns from this endpoint —
no custom client code required.

#### 3.7.5 Forbidden errors are structured

When a route returns 403 the response body has top-level
`missing_scope` / `required_scopes` / `granted_scopes` fields a
client can branch on:

```jsonc
HTTP/1.1 403 Forbidden
{
  "ok": false,
  "error": "Missing required scope: agents:run",
  "missing_scope": "agents:run",
  "required_scopes": ["agents:run"],
  "granted_scopes": ["chat", "tasks"]
}
```

### 3.8 Error model

Tofu uses **two** complementary error channels. Match on the structured
fields below — never substring-match `error.message` / `detail`, which
are human-facing and may change.

> On the v4 wire, HTTP-level errors are rendered as RFC 7807
> `application/problem+json` (`type`/`title`/`status`/`detail`/`code`/
> `requestId`, plus the branchable extras); SDKs and the web transport
> project them back to the `{ok: false, ...}` view shown here. Task-level
> error envelopes are payload data and arrive unchanged inside `{data, meta}`.

**1. HTTP-level errors** (request rejected before/around dispatch) come
back as `{ok: false, error: <string|envelope>}` with the HTTP status
set. Some carry extra top-level fields a client can branch on:

| Status | Extra top-level fields | Meaning |
|--------|------------------------|---------|
| 400 | `field` | Malformed request; `field` names the offending key |
| 401 | — | Missing / invalid API key |
| 403 | `missing_scope`, `required_scopes`, `granted_scopes` | Key lacks a scope (see §3.7.5) |
| 402 | `error_kind: "insufficient_funds"`, `error_code: "insufficient_funds"`, `balance_micro`, `needed_micro` | Pre-flight credit reservation failed (multi-user installs); `error` is a string naming the estimate, the balance and the recovery (top up credits or redeem a top-up code). v4: problem `code: "insufficient_funds"`, the SDK's `TofuError.kind` |
| 404 | — | Unknown task / resource |
| 429 | `Retry-After` header | Rate / token limit hit |
| 500 | `request_id` | Internal error; quote `request_id` in bug reports |

**2. Task-level errors** (the LLM call or a tool failed mid-task) arrive
as a **typed error envelope** — on `task['error']`, in the terminal
`done` event's `error` field (SSE / WebSocket), and in
`GET /api/v4/tasks/{id}`. The envelope is the discoverable contract:

```jsonc
{
  "kind":      "ratelimit",     // closed enum — classify on THIS
  "severity":  "warning",        // "warning" | "error"
  "retryable": true,             // is retrying the same request likely to help?
  "message":   "…",              // short bilingual title (display)
  "hint":      "…",              // bilingual recovery hint (display)
  "detail":    "HTTP 429: …",    // technical detail (truncated)
  "model":     "claude-opus-4-7",
  "context":   "fallback",
  "source":    "llm-stream",
  "raw":       "…"               // raw upstream text (≤300 chars)
}
```

`kind` is a **closed enum** — a typo never leaks through as a silent
generic; unknown values are downgraded to `generic` server-side. Stable
values:

| `kind` | `retryable` | Meaning / typical fix |
|--------|:-----------:|------------------------|
| `quota` | no | API-key balance / quota exhausted → top up or swap key |
| `ratelimit` | yes | 429 / TPM-RPM throttle → wait and retry |
| `permission` | no | 401 / 403 from the upstream provider; key invalid or lacks model access |
| `no_slot` | yes | Dispatcher found zero usable key slots |
| `dispatch_exhausted` | no | Every slot for this capability was tried |
| `timeout` | yes | Upstream / network read timeout |
| `network` | yes | Connection error, DNS, proxy reset |
| `content_filter` | no | Provider safety filter blocked the response |
| `invalid_image` | no | Image content rejected (too large / corrupt) |
| `prompt_too_long` | no | Context overflow after auto-compaction |
| `stream_only` | no | Model rejects non-streaming calls |
| `model_limit` | no | `max_tokens` exceeded the model's learned cap |
| `tool_rounds_exhausted` | no | Legacy persisted value only; current runs do not emit it |
| `tool_timeout` | yes | Repeated tool-execution timeouts |
| `premature_close` | yes | SSE stream cut off (retries exhausted) |
| `delivery_unknown` | no | Request was delivered but its outcome is unknown; automatic replay is forbidden to avoid double-billing |
| `abnormal_stop` | yes | Missing finish marker / partial reply |
| `aborted` | no | User cancelled |
| `server_offline` | yes | Client lost contact with the server |
| `internal` | no | Backend bug — check `logs/error.log` |
| `generic` | no | Unrecognised — last-resort fallback |

> A successful HTTP 200 can still carry a task-level failure: in
> non-stream mode the body's `finish_reason` is `stop` while a
> `tofu_error` / `error` envelope is present; in stream mode the
> terminal `done` frame carries it. Always inspect the envelope before
> treating a 200 as success.

The closed enum is authored in the hand-written OpenAPI component registry
`packages/tofu-api-contracts/src/openapi_components.rs`
(`TypedErrorEnvelope.properties.kind.enum`). `tofu-xtask contracts` renders it
into `contracts/api_v1.yaml` (`components.schemas.TypedErrorEnvelope`) and
generates `TypedErrorEnvelopeKind` in
`packages/tofu-api-contracts/src/generated_api_v1.rs`; do not restate the list
anywhere else. `delivery_unknown` (not retryable) means the provider accepted
the request but its outcome is unknown, so neither retry nor fallback may
resend it.

> The envelope's `context` field is a free-form diagnostic tag (not a
> closed enum). One value worth recognising: `context:
> "fallback-disabled"` means the primary model errored and automatic
> fallback was suppressed because this request set
> `config.disableModelFallback: true`. The error you see is the real
> primary-model error — branch on `kind` / `retryable` as usual and
> retry on the SAME model rather than expecting a fallback to have
> masked it.

### 3.9 Motion-video production — `/api/v4/motion/*`

Start a topic, SRT, or pre-authored storyboard with
`POST /api/v4/motion/videos`. The task lifecycle uses the motion-specific
poll/abort routes and also appears in the generic task registry. Important
discovery and delivery endpoints:

```text
GET  /api/v4/motion/status
GET  /api/v4/motion/shot-recipes
GET  /api/v4/motion/audio-contract
POST /api/v4/motion/videos
GET  /api/v4/motion/videos/{id}/scenes
POST /api/v4/motion/videos/{id}/scenes/{scene_id}/regen
GET  /api/v4/motion/videos/{id}/file
GET  /api/v4/motion/videos/{id}/file?part=srt
GET  /api/v4/motion/videos/{id}/file?part=audio-plan
GET  /api/v4/motion/videos/{id}/file?part=audio-attribution
GET  /api/v4/motion/videos/{id}/file?part=media-attribution
```

Topic requests accept `creative_mode: "director" | "standard"`.
`director` is the default two-candidate, deterministic-gate, independent-critic
path; `standard` is the single-plan A/B control. The field is part of dedup and
checkpoint identity. When `PEXELS_API_KEY` is configured, bounded image/video
queries can materialise local stock assets; `media-attribution` returns the
provider/creator credit ledger when such assets were used.

`audio_plan` can be supplied inline or by `audio_plan_path` (not both), up to
256 KB. Relative asset paths resolve from `audio_base_dir` for inline plans or
beside the plan file for path input. Audio assets must already be local and
carry license/source metadata; the job content-addresses them before render.
The resulting scene list exposes the `motion-timeline-v1` content/render
durations and real overlap transition fields. The final file clock always
remains the spoken/SRT program duration even when visual handles are rendered
for `xfade`.

### 3.10 Local Android APK distribution — `/api/v4/mobile/*`

Serves the repo-built release APK (`./gradlew assembleRelease`, same signing
config as the GitHub-published artifact) straight from this server, so a
phone on the same network installs the exact local build — no GitHub
round-trip, no remote/local divergence. The APK path defaults to the
in-repo Gradle output; point it elsewhere with `TOFU_ANDROID_APK_PATH`.

```text
GET /api/v4/mobile/android        — scan-me HTML page (QR + status)
GET /api/v4/mobile/android/link   — {available, url, tokenEmbedded, qr,
                                    sizeBytes?, modifiedMs?}; ?base=<root>
GET /api/v4/mobile/android/apk    — the APK attachment
                                    (application/vnd.android.package-archive)
```

All three require auth. An unavailable APK yields `available: false` with no
URL, QR or token. Otherwise the QR names `api/v4/mobile/android/apk` under
this request's root. An admin GET can include a one-hour, download-only
credential in `?token=`. The phone signs in separately. A path-prefixed gateway
(code-server `/proxy/<port>/`) strips its prefix before the request arrives,
so callers behind one pass the root they reach as `?base=`; it must name the
request's Host, without query or fragment, or `link` answers 400. The scan
page computes that root from its own `location` (everything before `/api/`)
and asks `link` with it. A 404 on `apk`
means no local build exists yet — run `./gradlew assembleRelease` in
`android/` first.
---

## 4. Compatibility adapters

### 4.1 OpenAI SDK

```python
from openai import OpenAI
client = OpenAI(api_key="tofu_live_…",
                base_url="https://your-tofu/v1")

resp = client.chat.completions.create(
    model="claude-opus-4-7",
    messages=[{"role":"user","content":"Hi"}],
    tools=[…],            # OpenAI-shaped tool defs
    stream=False,
)
print(resp.choices[0].message.content)
```

* `model` remains the upstream-compatible string. Native
  `/api/v4/chat/completions` instead requires the structured creator/model
  identity shown in §3.1.
* **Strict explicit-model pinning on `/v1/*`**: When `/v1/chat/completions`,
  `/v1/responses`, or `/v1/messages` specifies a concrete model ID (e.g.
  `deepseek-v4.1-flash-1017`), the gateway performs **same-model** multi-channel,
  multi-account, and multi-credential failover only—it never silently switches
  to a different model family on HTTP 429/5xx. Cross-model fallback is compiled
  only when the caller explicitly opts in (`X-Tofu-Allow-Model-Fallback: true`,
  `X-Tofu-Allow-Cross-Model-Fallback: true`, or
  `tofu.allow_cross_model_fallback: true`) or requests an abstract alias
  (`auto` / `default`) or omits `model`.
* Blocking `/v1/chat/completions` and `/v1/messages` require a complete
  upstream response. An invalid JSON body, an upstream error object, or a
  missing completion reason returns HTTP 502 in the endpoint's native error
  format. Complete same-protocol replies retain the provider's response body.
* Streaming compatibility waits for both the provider's protocol completion
  frame and a successful upstream transport before releasing success. On
  refusal or truncation, OpenAI clients receive an error object followed by
  the `[DONE]` delimiter. Anthropic clients receive `event: error` and the
  stream closes without `message_stop`. Same-protocol tool events keep their
  original payloads and event names.
* Streaming returns standard `chat.completion.chunk` SSE frames.
* Task-backed responses (no `tools`) report in `model` the model that
  answered, as OpenAI defines it, not the requested one. The source is the
  task's paid `apiRounds` ledger: the last adopted response row (primary,
  configured fallback, pool rescue or post-loop synthesis; refused, discarded,
  compaction and child-fee rows excluded). When that differs from the request,
  the body (or final chunk) adds `tofu: {requested_model, served_models}`, the
  latter listing every answering model in first-use order; an unswitched
  response retains its existing answer shape. Task-backed reasoning deltas
  are withheld, including on unswitched turns: they carry no authoritative
  per-event dispatch identity, and pool rescue announces itself only after
  streaming. The terminal ledger attributes the answer, not individual reasoning
  bytes from mixed rounds or failed attempts, so those bytes are not replayed
  under the final model either. This deliberately trades live reasoning for
  correct attribution without buffering another copy of task history. Native
  event envelopes omit `model` rather than guess a serving identity; terminal
  answer and finish chunks carry the verified ledger identity. If a switch
  occurred but no answer row exists, the response fails (HTTP 500 / SSE
  `error`) with code `model_attribution_unknown` instead of naming a guessed
  model. `/v1/messages` uses the same ledger attribution and suppresses
  unattributed reasoning in sync and streaming responses. Its immutable
  `message_start` waits for terminal verification, followed by the answer,
  tool calls and finish. Time to first message is therefore the full task
  duration; heartbeat comments continue while waiting and disconnect cleanup
  is unchanged. This reuses task storage, not a new response buffer.
* `reasoning_effort=low|medium|high` maps to Tofu's thinking-depth ladder.
* Explicit `tools` (including `[]`) selects one provider completion. The client
  owns execution: declarations never authorize Tofu tools, even when names
  match. Calls return unchanged after provider verification and resource
  settlement; SSE delivers the complete call batch before `finish_reason`.
  Send the resulting assistant/tool messages on the next client request.
* This mode preserves routing, reasoning policy, usage/billing, idempotency and
  disconnect draining. It injects no agent prompt or tool catalog. `n` must be 1.
  `X-Tofu-Request-Id` identifies the request; there is no durable Task to poll.
  Paid holds are protected before provider entry. Complete physical-attempt
  invoices survive restart; unknown usage keeps the hold. A verified response
  may carry `billing_status: "pending_usage"` or `"pending_settlement"` instead
  of `billing`. These states authorize neither a refund nor a provider replay.
* Migration: explicit-tool callers previously received `task_id` while the
  server attempted to execute their tools. Use native `/api/v4/chat/completions`
  for server execution and durable replay/abort. Omitting `tools` retains the
  existing task-backed compatibility path and its Task handle.

Problem: OpenAI tool declarations entered the server agent loop, causing unknown
client tools to fail and same-named tools to run under the wrong executor.
Decision: route `/v1/*` compatibility traffic directly through the native Rust
adapter (`packages/tofu-front-rs/host/src/routes/compat_llm.rs`) backed by
`tofu-model-routing` and `packages/tofu-front-rs/host/src/routes/llm_live.rs`
for explicit client catalogs. Alternatives rejected: allowing unknown server
handlers does not transfer execution authority; adding a second model loop
duplicates routing, retry and settlement ownership.

### 4.2 Anthropic SDK & Claude Code

```bash
export ANTHROPIC_BASE_URL="https://your-tofu"
export ANTHROPIC_API_KEY="tofu_live_…"
claude
```

* Both `Authorization: Bearer …` and `x-api-key` headers are accepted.
* Full preservation of `tools`, array `system` blocks with `cache_control`, `tool_choice`, `thinking.budget_tokens`, `stop_sequences`, `top_p`, `top_k`, and `anthropic-beta`.
* Streaming translates `thinking_delta`, `tool_use`/`input_json_delta`, and named Anthropic events across Anthropic, OpenAI, and Responses upstreams.
* `POST /v1/messages/count_tokens` accounts for `system`, `tools`, and `messages`.

### 4.3 Codex CLI, OpenAI Agents SDK, Cursor, Cline, OpenWebUI

Anything speaking OpenAI Chat Completions (`/v1/chat/completions`), OpenAI Responses (`/v1/responses`), Anthropic Messages (`/v1/messages`), or MCP (`/mcp` / `tofu mcp-serve`) connects directly with zero glue:

* Codex CLI / OpenAI Agents SDK: `base_url="https://your-tofu/v1"` (`POST /v1/responses`)
* Claude Code / Anthropic SDK: `base_url="https://your-tofu"` (`POST /v1/messages`)
* Cursor / Cline / Continue / OpenWebUI / LangChain: `base_url="https://your-tofu/v1"` (`POST /v1/chat/completions`, `GET /v1/models`)
* MCP clients (Claude Code / Cursor / Codex / Antigravity): Streamable HTTP `https://your-tofu/mcp` or stdio `tofu mcp-serve --profile all`

### 4.4 Native Rust CLI & TypeScript SDK

For full access to ToFu-native features (conversations & conv-supervision 5 primitives, tasks, capabilities, knowledge, research, office, skills, MCP, model-routing, keys, webhooks, plugins):

| Surface | Path | Notes |
|---------|------|-------|
| Native Rust CLI (`tofu`) | `packages/tofu-cli/` | Single static binary providing standalone headless `tofu run` / `tofu chat` (zero daemon, zero DB, or `--server URL`), plus `tofu conv`, `tofu mcp-serve`, `tofu keys`, `tofu webhooks`, `tofu plugin`, `tofu project-memory`, `tofu ctl`. |
| TypeScript SDK (`@rangehow/tofu-sdk`) | `clients/typescript/` | Zero-runtime-dependency ESM SDK covering `conversations` (incl. 5 supervision primitives), `knowledge`, `research`, `office`, `skills`, `mcp`, `modelRouting`, `tasks`, `agents`, `keys`, `webhooks`, `projectDispatch`. Works in Node 18+, browsers, Deno, Bun, and edge runtimes. |

#### Standalone Single-Binary Headless Agent (`tofu run` & `tofu chat`)

`tofu run` and `tofu chat` (also exposed on `tofu-engine run` / `chat`) execute
`AgentRunner` (`packages/tofu-core-rs/src/engine/agent_runner.rs`) directly in
process with **zero daemon and zero database**, or delegate to a live ToFu
server when `--server URL` is passed:

* **`tofu run`** (non-interactive headless / CI / benchmark runner):
  ```bash
  tofu run \
    -p "Fix failing test in src/lib.rs" \
    --cwd . \
    --model claude-sonnet-4-6 \
    --provider-url https://api.anthropic.com/v1 \
    --api-key-env ANTHROPIC_API_KEY \
    --profile minimal \
    --reasoning-effort low \
    --mode json \
    --session .tofu-session.jsonl \
    --export-atif trajectory.atif.json
  ```
  * Accepts prompt via `-p/--prompt`, positional argument, or `stdin` pipe.
  * `--profile minimal|coding|full`: `minimal` (default) exposes strictly the 4
    core primitives (`read_file`, `write_file`, `edit_file`, `run_command`;
    `1,915 B` serialized OpenAI tools and `474 B` static coding guidance
    before workspace, project and request-specific content). A shell command
    can print an entire file without recording a read for `edit_file`. To
    avoid a rejected edit and a second read, the first request advises
    using `read_file` directly for unseen targets. This preserves the existing
    read check without inferring file access from shell text.
    The guidance also recommends batching related reads with
    `paths`, checking call sites and tests, batching related edits with
    short unique targets that preserve unrelated code, and sending a
    known, safe verification command after an edit in the same response.
    Commands wait for preceding edits. A failed edit can still be followed by
    a successful command on unchanged files. Inspect both results. Each tool
    keeps its own permissions, operation ID and result. A check that depends
    on the edit output needs a subsequent response.
    Repeating a check can resend a large log on every subsequent request.
    In native minimal sessions without MCP, consecutive single-call
    `run_command` rounds with identical arguments still execute independently.
    When both succeed with identical inline output, the provider can receive
    a shorter reference for the repeat while the original is visible. This
    requires a reduction in both bytes and estimated tokens. The request
    builder rechecks the visible text and call identities after compaction.
    Failures and changed results stay explicit. Skipping execution could
    hide a state change, so the session, checkpoints and verification retain
    both results.
    `coding` adds `glob` and `grep_search` (6 tools);
    `full` mounts the full workspace tool surface. On OpenAI Chat, OpenAI
    Responses, Gemini, and OpenCode Go routes, Anthropic sliding `cache_control`
    breakpoints are never injected, keeping multi-turn wire prefixes 100%
    byte-immutable.
  * A cold minimal turn previously built the full tool catalog and copied a
    second parameter map for repair. The minimal surface now deserializes
    just the three static file specifications from the same catalog and
    composes the command schema for the workspace. A native minimal session
    without MCP shares its advertised parameter map with the dispatcher.
    Other profiles and dynamic tools retain separate dispatch and wire maps.
    This avoids maintaining a second set of file schemas.
  * `--reasoning-effort off|none|minimal|low|medium|high|xhigh|max`: forwards
    reasoning control onto OpenAI Chat (`reasoning_effort`), OpenAI Responses
    (`reasoning.effort`), Anthropic Messages (`output_config.effort`), Gemini
    (`thinkingConfig`), and `--server` (`/api/v4/agent/run`); invalid values
    exit `2`.
  * `--mode text|json`: `json` streams real-time NDJSON structured events
    (`session_start`, `turn_start`, `tool_start`, `tool_end`, `delta`,
    `thinking_delta`, `usage`, `turn_end`, `done`, `error`). A display result
    can arrive before the completion frame. The first terminal event for a
    call ID supplies `tool_end.is_error`. Explicit error flags take precedence.
    Otherwise `error`, `rejected` and `aborted` mean failure and `done` means
    success. A result with no terminal information leaves the call open.
  * `--session FILE.jsonl`: append-only JSONL tree session store
    (`packages/tofu-core-rs/src/engine/jsonl_session.rs`) supporting branching,
    `--resume <entry-id>`, and per-entry `workspace_checkpoint_id` bindings
    captured automatically on mutating turns via shadow-git
    (`packages/tofu-core-rs/src/engine/tools/checkpoint_git.rs`) without
    touching the user's `.git/HEAD`, `.git/index`, or `git status`.
    Git sees a complete, atomically replaced exclusion file before staging.
    When setup changes, the workspace metadata write and exclusion file
    sync overlap Git staging and the temporary manifest sync. Publication waits for
    both. An unchanged setup takes the direct manifest write path. Each changed
    tree supplies file mode changes, statuses and line counts in one
    NUL-delimited Git diff. The previous checkpoint's blob count plus the
    mode changes gives the new file count, excluding gitlinks. The first
    capture starts from the empty tree. Unchanged trees reuse the count.
    This removes repeated tree listings and separate status scans while
    retaining fresh staging, atomic writes and rewind data. A failed diff
    or Git ref update cannot publish a successful checkpoint in the manifest.
    Only an absent manifest starts an empty history. A malformed, unreadable
    or non-regular manifest fails listing, comparison, rewind and capture.
    Capture checks this before initializing the store or updating Git refs.
  * Time-machine flags on `tofu run`:
    * `--diff [NODE|CP]` (or prompt `/diff [NODE]`): print the real net unified
      diff between a session node / checkpoint and the current workspace.
    * `--rewind <NODE|CP>` (or prompt `/rewind <NODE>`): atomically restore the
      workspace to that node's shadow-git checkpoint and move the session leaf.
    * `--tree [NODE] [--sync-workspace]` (or prompt `/tree [NODE]`): inspect or
      switch the session branch, optionally syncing workspace files to the
      branch's bound checkpoint.
    * Backend/Web callers reuse the same `WorkspaceCheckpointPort` /
      `ShadowGitCheckpointService` trait & implementation in
      `packages/tofu-core-rs/src/engine/tools/checkpoint_git.rs`.
  * **In-memory L1 Context Ledger**: `AgentRunner` binds
    `InMemoryContextLedgerPort` (`packages/tofu-compaction/src/context_ledger/memory_store.rs`)
    so OpenAI/Responses wire prefixes stay 100% byte-identical below L0
    high-water while superseded `read_file`/`edit_file`/`write_file`/`git_status`
    outputs fold into 24-token `SupersededReceipt` tombstones on high-water
    sweep with lossless `recall_span` recovery.
  * `--export-atif FILE.json`: atomically writes (sibling temp file +
    `sync_all` + `rename`) a strict Harbor `0.28.0+` `ATIF-v1.7` trajectory
    (with `trajectory_id`, `llm_call_count`, `reasoning_effort`, cached &
    reasoning token counts, and `extra.exit_reason`). On `SIGTERM` or `SIGINT`,
    `tofu run` cancels in-flight provider/tool I/O immediately, flushes all
    completed steps and token metrics to `--export-atif` with
    `exit_reason: "sigterm"|"sigint"`, and exits `143`/`130`.
* **`tofu chat`** (interactive terminal coding TUI v2 with graceful non-TTY degradation):
  ```bash
  tofu chat --cwd . --model claude-sonnet-4-6 --profile minimal [--reasoning-effort low] [--approve] [--resume ID] [--server URL]
  ```
  * TTY interactive input: raw-mode multi-line editing (`Shift+Enter` /
    `Alt+Enter` / trailing `\`), bracketed paste, Up/Down history navigation,
    `Tab` completion for `/` commands and `@path` fuzzy workspace files (with
    confined file content injection), and clean fallback to line-buffered stdin
    when piped / non-TTY.
  * Streaming terminal renderer: ANSI Markdown & syntax-highlighted code blocks,
    live elapsed-time tool status spinner, colored inline unified diffs for
    `edit_file`, and compact bottom status bar (`model | reasoning | ctx% | cache% | cost`).
  * Per-turn cancellation: `HeadlessSignalGuard` + TTY `Esc`/`Ctrl-C` key
    watcher bind to the active turn's `CancelToken` so `Ctrl-C`/`Esc` cancels
    only the active generation/tool call and returns cleanly to the prompt
    (two consecutive idle `Ctrl-C` presses exit). The isolated SIGINT test in
    `headless_tui_and_timemachine.rs` feeds both turns through the bounded
    input reader and checks that the follow-up reply reaches session history.
  * Interactive commands: `/diff [NODE]`, `/rewind <NODE>`,
    `/tree [NODE] [--sync-workspace]`, `/compact` (canonical
    `packages/tofu-compaction/src/prompt.rs` `SUMMARY_SYSTEM_PROMPT` pipeline
    preserving `Current Working State`, `Modified Files`, `Errors & Blockers`,
    and `Ruled Out / Dead Ends`, with deterministic evidence fallback when
    offline), `/cost`, `/model`, `/profile`, `/reasoning [LEVEL|clear]`,
    `/session`, `/clear`, `/help`, `/exit`; `--approve` prompts interactively
    before mutating file writes or shell commands.
  * Remote `--server URL` mode streams real SSE (`stream: true`) via
    `/api/v4/agent/run` while preserving full multi-turn conversation history
    across turns.

> Note: the legacy Python SDK and in-process `import tofu` façade were retired with the Rust cutover (`docs/RUST_REWRITE_EVIDENCE.md`). External callers integrate via `/api/v4/*`, `/v1/*`, `/mcp`, `@rangehow/tofu-sdk`, or the `tofu` CLI.

---

## 5. Idempotency

Add an `Idempotency-Key: <client-uuid>` header to any POST that
creates a task or completion. If a duplicate arrives within 24 hours,
the server returns the cached response and adds `Idempotency-Replay: true`.

The key is salted with the authenticated principal so two different
API keys cannot collide.

---

## 6. Examples

### 6.1 Generate a code change with the project tools

```bash
curl -X POST https://your-tofu/api/v4/chat/completions \
  -H "Authorization: Bearer tofu_live_…" \
  -H "Content-Type: application/json" \
  -d '{
    "model": {"creator_id":"anthropic","model_id":"claude-opus-4-7"},
    "messages": [{"role":"user","content":"Add a logger to packages/tofu-core-utils/src"}],
    "config": {
      "projectPath": "/abs/path/to/repo",
      "thinkingDepth": "high",
      "memoryEnabled": true
    }
  }'
```

### 6.2 Stream a paper report

```bash
TASK=$(curl -s -X POST /api/v4/agents/paper/report \
  -H "Authorization: Bearer …" \
  -d '{"paper_text":"…","lang":"zh"}' | jq -r .task_id)

curl -N "/api/v4/tasks/$TASK/stream"
```

### 6.3 Delegate to a webhook (serverless)

```bash
# 1. Subscribe
SUB=$(curl -X POST /api/v4/webhooks \
  -H "Authorization: Bearer …" \
  -d '{"url":"https://my-fn.lambda-url/aws.com","channel":"chat","event_types":["done"]}')

# 2. Issue a chat completion as fire-and-forget
curl -X POST /api/v4/chat/completions \
  -H "Authorization: Bearer …" \
  -d '{"model":{"creator_id":"anthropic","model_id":"claude-opus-4-7"},
       "messages":[{"role":"user","content":"Hi"}]}'
# Webhook receives the terminal `done` event with full result.
```

### 6.4 Verify a webhook signature (Python)

```python
import hashlib, hmac
def verify(secret: str, body: bytes, ts: str, signature: str) -> bool:
    expected = 'v1=' + hmac.new(secret.encode(), f'{ts}.{body.decode()}'.encode(),
                                 hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, signature)
```

---

## 7. Observability

### 7.1 Per-key usage analytics

```bash
# Your own usage
curl -H "Authorization: Bearer tofu_live_…" \
  https://your-tofu/api/v4/usage?days=30

# Admins can inspect any key
curl -H "Authorization: Bearer tofu_admin_…" \
  https://your-tofu/api/v4/usage?key_id=k_a3f2c1&days=30

# Aggregate summary across all keys (admin only)
curl -H "Authorization: Bearer tofu_admin_…" \
  https://your-tofu/api/v4/usage/summary?days=7
```

Each daily bucket carries `requests`, `tokens`, and a `by_model`
breakdown. `/api/v4/usage` keeps legacy numeric `by_model[model]` values and
adds `by_model_detail[model]` objects with the per-model breakdown. Both
endpoints may also expose the optional token breakdown
`input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens`, and
`uncached_input_tokens` on daily buckets (`days[]`), `total`, `per_key`, and
`background` rows; `/api/v4/usage` also carries them under `background` and
`by_model_detail`. Missing fields are omitted (unknown), never synthesized as
zero, so legacy `usage.json` rows (including numeric `by_model` values) remain
compatible; an explicit reported `0` is preserved and stays distinct from a
missing or `null` field.

`total_tokens` is always split total input + output: client-facing SSE frames
report `input + output` and never add cache read/write a second time, while
persisted accounting keeps the additive cache split. Streaming and
non-streaming compatibility calls resolve the canonical metrics
`input`/`output`/`cache_read`/`cache_write` through the shared `cost_engine`
alias tables (`normalize_usage` + `usage_field_presence`):

* `input` ← `prompt_tokens`, `input_tokens`, `inputTokens`, `promptTokenCount`
* `output` ← `completion_tokens`, `output_tokens`, `outputTokens`,
  `candidatesTokenCount`
* `cache_read` ← `cache_read_tokens`, `cache_read_input_tokens`,
  `cached_tokens`, `effectiveCachedTokens`, `prompt_cache_hit_tokens`,
  `cached_content_token_count`, `cachedContentTokenCount`, `cacheReadTokens`,
  plus nested `prompt_tokens_details.cached_tokens` /
  `input_tokens_details.cached_tokens`
* `cache_write` ← `cache_write_tokens`, `cache_creation_input_tokens`,
  `cacheWriteTokens`, plus nested `prompt_tokens_details` /
  `input_tokens_details` `cache_write_tokens` and `cache_creation_input_tokens`

Anthropic `input_tokens` is the uncached residual (never subtract cache from
it), while OpenAI Chat `prompt_tokens` and Responses `input_tokens` are total
inputs from which both cache read and cache write are derived. Retention is 90
days rolling, with at most 1,024 key buckets per day and 128 model buckets per
key. Higher-cardinality telemetry is accumulated under `_overflow` / `_other`,
so aggregate request and token totals remain available without unbounded
analytics state.

### 7.2 Prometheus metrics

`GET /metrics` (admin-scoped) returns standard Prometheus text-format
exposition. Configure your scraper with `Authorization: Bearer
tofu_admin_…`.

Exposed metrics:

| Metric                              | Type    | Labels                |
|-------------------------------------|---------|-----------------------|
| `tofu_usage_requests_total`         | counter | `key_id`, `window`    |
| `tofu_usage_tokens_total`           | counter | `key_id`, `window`    |
| `tofu_active_keys`                  | gauge   | —                     |
| `tofu_tasks_inflight`               | gauge   | `kind`                |
| `tofu_tasks_total`                  | gauge   | `kind`, `status`      |
| `tofu_idempotency_cache_size`       | gauge   | —                     |
| `tofu_rate_limit_buckets`           | gauge   | —                     |
| `tofu_push_subscribers`             | gauge   | —                     |
| `tofu_cgroup_relief_attempts_total` | counter | —                     |
| `tofu_cgroup_relief_reclaimed_bytes_total` | counter | `source`        |
| `tofu_cgroup_relief_reclaimed_bytes_latest` | gauge | `source`          |
| `tofu_cgroup_relief_duration_seconds` | histogram | —                 |

The `window` label takes values `1d`, `7d`, `30d` so dashboards can
graph short- and long-term trends from the same scraper.

---

## 8. Versioning policy

* **Versioned `/api/vN/*` routes**: stable within a major version; additive
  changes stay in-place and breaking changes use a new major namespace.
  Deprecated fields are kept for 6 months.
* **`/v1/chat/completions`** and **`/v1/messages`**: track upstream
  OpenAI / Anthropic shapes. We update when they update.
* **Legacy `/api/*`**: tied to the UI; not stable for headless callers.

---

## 9. Operational notes

* **CORS**: enable on the front-proxy. Tofu does not set CORS headers.
* **TLS**: proxy-safe HTTP/1.1 by default. Set `TOFU_TLS=1` (or configure a
  certificate pair) for direct HTTPS + HTTP/2; `--no-tls` explicitly keeps
  HTTP. For SSE
  consumers, ensure intermediate proxies support streaming
  (`X-Accel-Buffering: no` is set on every SSE response).
* **Logs**: every authenticated request is audit-logged
  (`logs/audit.log`) with `key_id` so you can post-hoc trace usage.
* **Long-running tasks**: tasks survive the request lifecycle. Even if
  your client disconnects, the orchestrator continues; reconnect via
  `/api/v4/tasks/{id}/stream` to resume.

### Direct request settlement

Missing usage previously normalized to zero, and a cold sweep could refund
a dispatched request with no task record. The Rust wallet authority now
acknowledges `request_admission` before the provider send and grants the
single exchange only to the acknowledged contender.
It binds the requested model and provider before any send and refuses a second
execution path on the same hold. A receipt replay within that contender's
invocation is safe; another invocation, including after restart, cannot obtain
a second grant. Its invoice must match the admitted route and contain at most
one physical-attempt quote. Historical admission notes remain recoverable;
the existing transport budget port observes every physical attempt, including
retries and abandoned unsent plans. Pricing uses its sealed logical model and
provider identity. Complete counters, valid cache fields and a verified provider
outcome are required; default estimated prices cannot fund an invoice.
For native paid OpenAI Chat streams, the raw usage object must accompany an
explicit matching finish reason and the provider's `[DONE]` marker. Conflicting
usage, a provider error, or data after that marker leave usage unresolved.
Resident stream reports expose the same evidence for a single physical call.
Paid Anthropic Messages rounds require a `message_start` for the selected
wire model with explicit input usage, cumulative output usage in a terminal
`message_delta`, and an explicit `message_stop`. The wallet prices Anthropic's
uncached input, cache hits and cache writes separately. A paid cache component
requires its corresponding counter. Decreasing counters, malformed data and
additional provider data after `message_stop` leave usage unresolved.
Paid SQLite and TofuDB client-tool Agent sessions use an independent wallet receipt for
each model round, tied to the same durable task identity.
Price conversion, component sums, margin and reserve estimates reject invalid
values or charges outside the signed microcredit range before writing a hold
or invoice.

`request_invoice` freezes the complete cost/usage evidence before wallet
settlement. Its closed schema and 4,000-character storage limit come from the
billing section of `contracts/tofudb_ir_v1.json`. The existing janitor consumes
that invoice idempotently without repricing. The Rust execution host now owns
the invoice persistence and recovery port in `direct_billing.rs`. It verifies
the wallet owner and exact original hold, then confirms the debit and release
from the ledger after settlement. The scheduled reserve sweep and paid model
entry points still require native composition. The legacy SQL Sidecar
transport also requires scoped wallet operation support. Unknown spend, missing invoices,
overflow and lost acknowledgements retain the original hold. Explicit zero
usage and proven unsent attempts remain distinct from unknown usage. Verified
HTTP responses expose `billing_status=pending_usage` or `pending_settlement`
when billing is deferred; no charge or refund is invented. Disabling billing
after this paid admission does not erase its debt.

Alternatives rejected: inferring zero from absent counters loses provider spend;
using only the last retry undercounts earlier attempts; telemetry callbacks
cannot authorize money; a fake native invoice or replayable Task misstates
ownership. This adds two immutable zero-value ledger entries per completed paid
direct request, bounded invoice evidence and no new background worker. No-hold
requests add no ledger entries. In 20 private SQLite requests, invoice notes
were at most 648 characters and the two new ledger documents serialized to
at most 1,270 JSON bytes (not a WAL/index disk-growth measurement). Median
admission/settlement time was 1.74/2.86 ms; settlement peaked at 132.21 ms.
These controlled-provider measurements include concurrent build/test load,
not a paired performance claim. The existing wallet remains the financial
authority across SQLite, PostgreSQL and TofuDB. Tests cover public JSON/SSE,
wallet races, lost ACKs and real native SIGKILL/reopen. An admitted request with
no invoice still needs provider/operator evidence to resolve; this marker does
not implement external reconciliation, grant replay, or prove a two-hour run.
