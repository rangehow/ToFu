# Anthropic Compatibility Adapter

Connect Claude Code, `@anthropic-ai/sdk`, or any Anthropic Messages API client directly to ToFu:

```bash
export ANTHROPIC_BASE_URL="http://127.0.0.1:15000"
export ANTHROPIC_API_KEY="tofu_live_…"
claude
```

## Endpoints

| Path | Status | Notes |
|------|--------|-------|
| `POST /v1/messages` | **Stable** | Sync + SSE streaming. Full `tools`, array `system` with `cache_control`, `thinking.budget_tokens`, `tool_choice`, and `anthropic-beta` forwarding. |
| `POST /v1/messages/count_tokens` | **Stable** | Estimates token counts across `system` (string or block array), `tools`, and `messages`. |

## Mapping rules & parameter preservation

Owned by `packages/tofu-front-rs/host/src/routes/compat_llm.rs`, `packages/tofu-front-rs/host/src/routes/compat_llm/sse.rs`, `packages/tofu-front-rs/host/src/routes/compat_llm/routing.rs`, and `packages/tofu-front-rs/host/src/routes/llm_live.rs`.

### Request fields preserved

| Anthropic field | Behavior |
|-----------------|----------|
| `model` | Resolved through `tofu-model-routing` with multi-subscription overflow and health-table failover. |
| `system` | Preserves BOTH plain strings AND block arrays `[{"type":"text","text":"…","cache_control":{"type":"ephemeral"}}]` verbatim on Anthropic upstreams; flattens to leading `role: "system"` on OpenAI/Responses upstreams. |
| `messages` | Preserves native Anthropic `text`, `thinking`, `tool_use`, `tool_result`, and `image` blocks on Anthropic upstreams; translates cleanly to OpenAI `tool_calls` / `role: "tool"` / `image_url` when routed to OpenAI/Responses upstreams. |
| `tools` | Forwarded natively to Anthropic upstreams (preserving `input_schema` and `cache_control`) and converted to OpenAI function definitions on OpenAI/Responses upstreams. |
| `tool_choice` | Forwarded natively to Anthropic upstreams and mapped to OpenAI `auto`/`required`/`none`/`{"type":"function",...}` on OpenAI upstreams. |
| `thinking` | Native `{ "type": "enabled", "budget_tokens": … }` forwarded verbatim to Anthropic upstreams and mapped to `reasoning_effort` on OpenAI/Responses upstreams. |
| `max_tokens`, `temperature`, `top_p`, `top_k`, `stop_sequences`, `metadata`, `service_tier` | Preserved without silent dropping. |
| `anthropic-beta` header | Forwarded to Anthropic upstreams when supplied by the caller. |

### Streaming (named Anthropic SSE events & pre-first-byte failover)

Streaming requests probe ranked upstream candidates via `open_streaming_candidate_with_failover` before sending HTTP 200 `text/event-stream`, recording 429/401/402/5xx/network failures in `HealthTable` and transparently failing over before the first SSE frame.

Standard Anthropic named SSE lifecycle (both native Anthropic passthrough and OpenAI/Responses → Anthropic cross-protocol translation):

```text
event: message_start
data: {"type":"message_start","message":{…}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"…"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_…","name":"…","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"…"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{…}}

event: message_stop
data: {"type":"message_stop"}
```

## Auth, Rate Limits & Usage Accounting

* Accepts both `Authorization: Bearer tofu_live_…` (RFC 6750) and `x-api-key: tofu_live_…` (Anthropic SDK / Claude Code convention). Requires scope `chat` or `admin`.
* Enforces per-key `rate_limit_rpm` and `rate_limit_tpd` (`packages/tofu-front-rs/host/src/rate_limit.rs`), returning Anthropic error JSON with `Retry-After` and `X-RateLimit-*` headers on HTTP 429.
* Records real usage to `<config_dir>/usage.json` (visible via `GET /api/v4/usage`), including optional `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens`, and `uncached_input_tokens` (missing stays unknown). Anthropic `input_tokens` is the uncached residual; cache read/creation tokens are additive and never subtracted from it, matching the shared `cost_engine` normalization (`normalize_usage` + `usage_field_presence`; aliases listed in `docs/contracts/HEADLESS_API.md` §7.1) used by non-streaming and streaming paths. Missing or `null` fields stay unknown while a reported `0` is preserved, and client-facing SSE frame `total_tokens` stays `input + output` (cache read/write are never double-counted into it).

A streaming request waits for an upstream success before committing the SSE
response. If every route fails before that point, the client receives the
ordinary HTTP error envelope. Upstream responses mapped to HTTP 502 expose
the upstream status and omit the provider's private diagnostic text. Failover
still classifies the original response internally. After the stream opens,
provider error events use the selected dialect’s stream framing and a generic message.
