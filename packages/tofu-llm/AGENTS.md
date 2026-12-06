# LLM wire engine

## Scope

`packages/tofu-llm/` owns provider wire encoding and streaming for Chat
Completions, Anthropic Messages and OpenAI Responses: request/response
conversion, SSE framing and accumulation, error classification, request repair,
reasoning compilation, prompt-cache markers, tool-call ids and stream results.

Entry points are the modules in `src/lib.rs`: `anthropic_*`, `responses_*`,
`sse_*`, `stream_result`, `tool_wire`, `tool_call_ids`, `request_repair`,
`reasoning*`, `cache` and `transport_state`.

## Boundaries

- Wire/protocol only. It does not own conversation state, durable Turns, tool
  execution or route selection.
- `tofu-llm-dispatch` owns candidate order and retry/quota policy;
  `tofu-core-rs/src/engine/provider_wire.rs` composes the resident round.
- A stream that has delivered visible bytes is not silently replayed as a
  fresh request.
- An unknown protocol field is preserved or refused explicitly; it is not
  guessed into a different field.
- Recorded wire fixtures are executable evidence. Re-record an intended change;
  never teach a normalizer a special case to keep a stale fixture green.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-llm/Cargo.toml
make test-engine
make test-contracts
```

The focused wire tests live beside their modules; end-to-end provider fixtures
are under `packages/tofu-core-rs/tests/`.
