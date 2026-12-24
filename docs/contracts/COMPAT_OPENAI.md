# OpenAI Compatibility Adapter

Point any OpenAI-compatible SDK, IDE, or agent runtime (Codex CLI, OpenAI Agents SDK, Cursor, Continue, Cline, OpenWebUI, LangChain) at ToFu's native Rust `/v1/*` gateway:

```ts
import OpenAI from "openai";
const client = new OpenAI({
  apiKey: "tofu_live_…",
  baseURL: "https://your-tofu/v1",
});
```

## Endpoints

| Path | Status | Notes |
|------|--------|-------|
| `POST /v1/chat/completions` | **Stable** | Blocking + SSE streaming, full tools/reasoning/JSON schema preservation, cross-protocol Anthropic/Responses translation. |
| `POST /v1/responses` | **Stable** | OpenAI Responses API (blocking + SSE streaming) for Codex CLI and OpenAI Agents SDK. Native passthrough on `openai_responses` upstreams, full translation on Chat/Anthropic upstreams, and owner-scoped `previous_response_id` multi-turn chaining persisted on pluggable `record.*` storage (`compat.responses.v1`). |
| `GET  /v1/responses/{response_id}` | **Stable** | Retrieves an owner-scoped stored response created via `POST /v1/responses` (`store != false`). |
| `DELETE /v1/responses/{response_id}` | **Stable** | Deletes an owner-scoped stored response (`{ "id", "object": "response", "deleted": true }`). |
| `GET  /v1/models` | **Stable** | Lists enabled, non-stale models from `tofu.model-routing/v2` (and legacy flat documents). |
| `POST /v1/embeddings` | **Stable** | Proxies to ranked embedding deployments with multi-candidate failover, extra headers, and usage accounting. |

## Mapping rules & parameter preservation

Owned by `packages/tofu-front-rs/host/src/routes/compat_llm.rs`, `packages/tofu-front-rs/host/src/routes/compat_llm/sse.rs`, `packages/tofu-front-rs/host/src/routes/compat_llm/routing.rs`, and `packages/tofu-front-rs/host/src/routes/llm_live.rs`.

### Request fields preserved

| Field | Behavior |
|-------|----------|
| `model` | Resolved via `tofu-model-routing` (`CompiledAuthority::resolve_compatible_model`) with smart candidate ranking, multi-subscription overflow, and health-table failover. Optional `tofu.creator_id` / `tofu.preferred_provider_id` hints narrow selection. |
| `messages` | Full OpenAI Chat message history including vision `image_url`, `assistant.tool_calls`, and `role: "tool"` turns (translated bidirectionally for Anthropic and Responses upstreams). |
| `tools`, `tool_choice`, `parallel_tool_calls` | Preserved verbatim for OpenAI/Responses upstreams and mapped to Anthropic `tools` / `tool_choice` (`disable_parallel_tool_use`) when routed to Claude. |
| `response_format` | Forwarded to OpenAI verbatim and mapped to Responses `text.format` via `packages/tofu-front-rs/host/src/llm_wire/responses_outbound.rs`. |
| `max_tokens`, `max_completion_tokens`, `max_output_tokens` | Preserved natively per upstream protocol. |
| `temperature`, `top_p`, `stop`, `seed`, `presence_penalty`, `frequency_penalty`, `user`, `metadata`, `service_tier`, `store` | Preserved without silent dropping. |
| `reasoning_effort`, `reasoning`, `thinking` | Preserved natively and mapped across OpenAI `reasoning_effort` ↔ Anthropic `thinking.budget_tokens` ↔ Responses `reasoning.effort`. |

### Cross-protocol streaming, pre-first-byte failover & Responses SSE

The compatibility handler classifies the route once, validates the owner and chat scope, then parses POST bodies with the appropriate protocol error format. All four blocking inference endpoints try the ranked candidates in the same order. Non-retryable HTTP errors return immediately. Completions must pass the protocol decoder before they mark a candidate healthy. Embeddings retain their JSON response format and separate deadline.

* **Pre-first-byte streaming candidate failover:** `POST /v1/chat/completions`, `POST /v1/responses`, and `POST /v1/messages` with `stream: true` probe ranked candidates via `open_streaming_candidate_with_failover` (`packages/tofu-front-rs/host/src/routes/http_client.rs::open_post_stream`) **before** committing HTTP 200 SSE. Any 429/401/402/5xx or connection error records candidate health into `HealthTable` and transparently fails over to the next healthy candidate before writing the first SSE frame.
* OpenAI ↔ Anthropic streaming translates text deltas, `thinking_delta` ↔ `reasoning_content`, `tool_use` / `input_json_delta` ↔ `tool_calls`, mapped `finish_reason` / `stop_reason`, and token usage.
* `POST /v1/responses` with `stream: true` emits spec-compliant `response.created`, `response.in_progress`, `response.output_item.added`, `response.content_part.added`, `response.output_text.delta` / `done`, `response.function_call_arguments.delta` / `done`, `response.output_item.done`, and `response.completed`, persisting completed responses when `store != false`.

## Self-Service MCP & Signed Webhooks Console

Settings → Extensions → Integrations & Dev (`frontend/src/features/settings/developer-integrations.ts`, `frontend/src/settings-panels/integrations.html`) provides a self-service setup wizard for ToFu's `/mcp` server (live Remote Access URL, 6-domain profile chips, one-click scoped PAT generation via `POST /api/v4/keys`, copyable Claude Code / Cursor / Codex configs), a Signed Webhooks console (`/api/v4/webhooks` CRUD, secret rotate, test delivery, delivery receipts), and live Remote Access callback URLs inside Feishu & Webhook channel panels (`frontend/src/features/settings/bot-channel.ts`).

## Auth, Rate Limits & Usage Accounting

* `Authorization: Bearer tofu_live_…` (requires scope `chat` or `admin`).
* Per-key `rate_limit_rpm` and `rate_limit_tpd` are enforced by `packages/tofu-front-rs/host/src/rate_limit.rs`, emitting `X-RateLimit-Limit-Requests`, `X-RateLimit-Remaining-Requests`, `X-RateLimit-Reset-Requests`, `X-RateLimit-Limit-Tokens`, `X-RateLimit-Remaining-Tokens`, `X-RateLimit-Reset-Tokens`, and `Retry-After` on HTTP 429.
* Every successful blocking or streaming `/v1/*` call records real request and token totals into `<config_dir>/usage.json` (served by `GET /api/v4/usage`) and updates the key's daily TPD bucket. Rows may also carry optional `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens`, and `uncached_input_tokens` breakdowns; missing fields stay unknown (omitted, never synthesized as 0). Streaming and non-streaming calls resolve cache aliases identically through the shared `cost_engine::normalize_usage` alias tables + `usage_field_presence` (same aliases listed in `docs/contracts/HEADLESS_API.md` §7.1): OpenAI `prompt_tokens` / Responses `input_tokens` are total inputs (uncached subtracts both cache read and cache write), while Anthropic `input_tokens` is the uncached residual. Client-facing SSE frame `total_tokens` is `input + output` and never adds cache read/write again; explicit `0` stays distinct from missing/`null`.

## Caveats

* `n > 1` is not fanned out locally; upstream support applies.
* Cross-origin browser access requires opting in via `TOFU_CORS_ORIGINS`.

A streaming request waits for an upstream success before committing the SSE
response. If every route fails before that point, the client receives the
ordinary HTTP error envelope. Upstream responses mapped to HTTP 502 expose
the upstream status and omit the provider's private diagnostic text. Failover
still classifies the original response internally. After the stream opens,
provider error events use the selected dialect’s stream framing and a generic message.
