# Pure-Rust Declarative Plugins (`tofu-plugin.toml`) & Tool Isolation

> **Status:** active (Rust-only declarative contract v1; Python `pyproject.toml` entry points were retired).
> **Schema authority:** `contracts/plugin_manifest_v1.schema.json` and `packages/tofu-contracts/src/plugin_manifest.rs`.
> **CLI tooling:** `tofu plugin init | list | verify` (`packages/tofu-cli/src/plugin.rs`).

ToFu extensions are **zero-Python, declarative, and composable** across six orthogonal extension seams:

1. **MCP Tools & Resources (`[mcp]`)** — connect external or bundled MCP servers over `stdio` or `streamable-http` (or expose ToFu itself via `/mcp` and `tofu mcp-serve`).
2. **Channels (`[channel]`)** — bind external messaging adapters speaking `contracts/channel_protocol_v1.schema.json`.
3. **Provider Templates (`[provider]`)** — declare reusable native OpenAI/Anthropic/Responses/local provider definitions.
4. **Skills (`[skills]`)** — contribute relative `SKILL.md` directories automatically discovered by `packages/tofu-front-rs/host/src/routes/skills.rs` (validated against path traversal).
5. **Durable Storage (`[storage]`)** — declare versioned namespaces registered via the `plugin.register` storage operation (`packages/tofu-db/src/plugin_rows.rs`, `packages/tofu-sql-authority/src/ops/plugins.rs`).
6. **Generic UI Slots (`[ui]`)** — mount plugin pages/panels against the domain-agnostic frontend slot host (`frontend/src/plugins/ports.ts`: `host.slots.client(namespace)`, `host.slots.register(slotId, ext)`, `host.slots.get(slotId)`).

---

## 1. Declarative manifest (`tofu-plugin.toml`)

Every plugin directory carries a `tofu-plugin.toml` validated against `contracts/plugin_manifest_v1.schema.json`:

```toml
[plugin]
id = "acme.analytics"
name = "Acme Analytics"
version = "0.1.0"
api_version = 1
description = "Declarative Rust plugin example"
license = "MIT"
capabilities = ["mcp", "skills", "storage", "ui"]

[mcp]
transport = "stdio"
command = "acme-analytics-mcp"
tools_prefix = "acme"
scopes = ["mcp:serve"]

[skills]
paths = ["skills"]

[storage]
namespace = "acme.analytics"
version = 1
tables = ["rows"]
operations = ["get_row", "list_rows", "put_row"]

[ui]
api_namespace = "acme"

[[ui.slots]]
slot = "page"
id = "acme-dashboard"
title = "Analytics"
entry = "ui/entry.js"
route = "/plugins/acme"
```

See `plugins/tofu-trading/tofu-plugin.toml` for the first-party Rust trading plugin manifest.

### Authoring and validating plugins with `tofu plugin`

```bash
tofu plugin init acme.analytics --with-mcp --with-skills --with-storage --with-ui
tofu plugin verify ./acme.analytics
tofu plugin list --json
```

Validation enforces:
* Lowercase slug format (`^[a-z0-9][a-z0-9._-]{1,63}$`) for `plugin.id`, `channel.adapter_id`, `provider.provider_id`, `storage.namespace`, and `ui.slots[].id`.
* Strict semantic versioning (`MAJOR.MINOR.PATCH`) and `api_version = 1`.
* Relative path traversal rejection (`..`, leading `/`, backslashes) on `skills.paths`, `storage.manifest_path`, and `ui.slots[].entry`.
* Exact transport requirements (`mcp.command` for `stdio`; `http(s)` `mcp.url` for `streamable-http`).

---

## 2. Frontend plugin host slots (`frontend/src/plugins/ports.ts`)

`frontend/src/plugins/ports.ts` exposes a plugin-agnostic `PluginHostV1` / `PluginApiHostV1` contract with zero hardcoded domain APIs:

* `host.api` — shared core endpoint registry backed by `frontend/src/api/transport.ts`.
* `host.slots.client(namespace)` — creates a transport-bound client targeting `/api/v4/<namespace>/*` (respecting reverse-proxy prefixes and RFC 7807 `ApiError` unwrapping).
* `host.slots.register(slotId, ext)` / `host.slots.get(slotId)` — typed slot registry for domain-specific adapters (such as `frontend/src/trading-plugin-host.ts` for trading replays).
* `host.markdown` (`frontend/src/plugins/markdown-host.ts`) — optional synchronous Markdown parser + sanitizer for plugin pages.

---

## 3. Bundled optional capabilities & multi-tenant allow-list isolation

The native Rust tool catalog (`packages/tofu-core-rs/src/tools_catalog/process_and_restart.rs`) ships dormant bundled capability descriptors (`papers`, `production`, `image_generation`, `local_models`) behind a fail-closed per-request allow-list (`resolve_enabled_plugins`):

1. **`config.plugins`** — explicit request-scoped allow-list (takes highest precedence; `[]` disables all optional plugins, `["*"]` enables all).
2. **`TOFU_DEFAULT_TOOL_PLUGINS`** — deployment-wide fallback.
3. **Feature flags** (`imageGenEnabled`, `paperEnabled`, `productionEnabled`, `localServeEnabled`) when no explicit list is provided.
4. **Fail-closed default** — when neither list nor flag is supplied, zero optional plugins are exposed so one tenant's plugins never pollute another caller's prompt context.

`bundled_plugin_search_availability` projects disabled bundled capabilities into read-only `capability_availability` evidence when queried by distinctive alias, without leaking dormant schemas or activating tools.

---

## 4. Plugins vs. per-request custom tools

| Concern | Declarative Plugin (`tofu-plugin.toml`) | Per-Request Custom Tool (`CUSTOM_TOOLS.md`) |
|---------|-----------------------------------------|---------------------------------------------|
| Provided by | Operator / workspace manifest | API caller in request payload |
| Runtime model | Out-of-process MCP / channel binary, declarative skills, `plugin.register` storage, generic UI slots | Caller-supplied schema with isolated `client` / `webhook` / `sandbox` execution |
| Multi-tenant isolation | Fail-closed `config.plugins` + PAT scopes (`mcp:serve`, `mcp:<domain>`) | Request-scoped `ToolEnvironment` + egress guards |
| Approval disclosure | Standard confirmation / Auto-mode policy with one-use approval receipts | Standard write-approval boundary |

## 5. Write approval disclosure

Third-party write tools use the existing confirmation/Auto-mode policy and exact one-use approval receipts. When no specialized metadata renderer exists, the gateway exposes the complete tool arguments through generic `riskFields` before attended approval. Plugin schemas must omit secrets and include the actual reviewed scope rather than only an opaque operation ID.
