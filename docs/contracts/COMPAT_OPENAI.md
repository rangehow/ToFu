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
| `POST /v1/responses` | **Stable** | OpenAI Responses API (blocking + SSE streaming) for Codex CLI and OpenAI Agents SDK. Native passthrough on `openai_responses` upstreams and full translation on Chat/Anthropic upstreams. |
| `GET  /v1/models` | **Stable** | Lists enabled, non-stale models from `tofu.model-routing/v2` (and legacy flat documents). |
| `POST /v1/embeddings` | **Stable** | Proxies to the routed embedding deployment with extra headers and usage accounting. |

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

### Cross-protocol streaming & Responses SSE

* OpenAI ↔ Anthropic streaming translates text deltas, `thinking_delta` ↔ `reasoning_content`, `tool_use` / `input_json_delta` ↔ `tool_calls`, mapped `finish_reason` / `stop_reason`, and token usage.
* `POST /v1/responses` with `stream: true` emits spec-compliant `response.created`, `response.in_progress`, `response.output_item.added`, `response.content_part.added`, `response.output_text.delta` / `done`, `response.function_call_arguments.delta` / `done`, `response.output_item.done`, and `response.completed`.

## Auth, Rate Limits & Usage Accounting

* `Authorization: Bearer tofu_live_…` (requires scope `chat` or `admin`).
* Per-key `rate_limit_rpm` and `rate_limit_tpd` are enforced by `packages/tofu-front-rs/host/src/rate_limit.rs`, emitting `X-RateLimit-Limit-Requests`, `X-RateLimit-Remaining-Requests`, `X-RateLimit-Reset-Requests`, `X-RateLimit-Limit-Tokens`, `X-RateLimit-Remaining-Tokens`, `X-RateLimit-Reset-Tokens`, and `Retry-After` on HTTP 429.
* Every successful blocking or streaming `/v1/*` call records real request and token totals into `<config_dir>/usage.json` (served by `GET /api/v4/usage`) and updates the key's daily TPD bucket.

## Caveats

* `n > 1` is not fanned out locally; upstream support applies.
* Cross-origin browser access requires opting in via `TOFU_CORS_ORIGINS`.
