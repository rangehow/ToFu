# External agent runtime owner

## Scope

`packages/tofu-agent-runtime/` owns the Rust contracts and adapters that let
Tofu delegate one agent turn to a vendor runtime: `contracts.rs` (capabilities,
binding, session, turn, events, usage), `context.rs` (projection and handoff
records), `routing.rs` (purpose gates), `session.rs` (conversation-to-native
binding records), `process.rs` (bounded JSON-RPC line transport), `codex.rs`
(Codex app-server) and `acp.rs` (generic ACP, verified on Antigravity and
OpenCode).
`src/main.rs` is the local stdio JSON service used by the Python boundary.

This crate owns no conversation, storage, routing, account or billing
authority. It never reads, copies or refreshes vendor credential files; the
installed CLI owns its login, native history and native tools.

## Boundaries

- One operation is an **agent turn**, never a `messages[]` model round. A
  runtime that can execute a turn is refused for title/embedding/L2-summary and
  unauthorized background-worker purposes unless it declares the capability.
- For an external-context runtime, full ToFu history is not replayed. Send one
  bounded handoff when a session opens; a resumed native session gets only the
  new user turn. Durable summaries and recall stay with ToFu's local compactor.
- Unsupported operations return a typed `RuntimeError`; never simulate success.
- `approval_mode` defaults to `deny`. With `approval_mode = "forward"` the
  transport streams an `approval.requested` event carrying `approval_id` and
  vendor options; the caller resolves it with the `resolve_approval` service
  request. Permission-profile and dynamic-tool-result requests still use the
  safe immediate denial/empty result until those bridges exist. Do not copy
  raw command text or provider diagnostics into portable events or error
  messages.
- Child processes are owned process groups. Bound frames and notification
  buffers, fail the transport on malformed/oversized input, and reap on close.
  Stop cancels the active request and sends `turn/interrupt` or `session/cancel`.
- `supports_mcp` is true only when the binding supplies `mcp_servers`; the
  adapter passes those caller-owned server definitions into `thread/start`
  (`config.mcp_servers`) or `session/new`/`session/resume` (`mcpServers`).
  Native runtime tools are still not certified by ToFu's tool gateway; a future
  ToFu tool bridge must mark its calls `tofu_tool`, not `runtime_native`.

## Protocol authority

Codex facts follow `codex app-server generate-json-schema` (v2) and a live
0.171.0 probe. ACP facts follow live `agy acp --sandbox` and `opencode acp`
handshakes (protocolVersion 1, `sessionCapabilities`, Antigravity
`_meta.antigravity.systemPrompt`, OpenCode `configOptions` models). Update the
adapter and its scripted protocol fixture together; a fixture is a behavioral
oracle, not proof of a signed-in account or vendor entitlement. Real probes are
opt-in: `cargo test -p tofu-agent-runtime --test real_cli_probe -- --ignored`.

## Verification

```sh
cargo test -p tofu-agent-runtime
cargo test --locked -p tofu-agent-runtime
cargo clippy -p tofu-agent-runtime --all-targets -- -D warnings
cargo fmt --check -p tofu-agent-runtime
```

Fixtures `tests/fixtures/fake_codex.py`, `fake_acp.py`, `fake_opencode_acp.py`
and `fake_codex_slow.py` are scripted peers. They verify framing, event
mapping, usage, denied approvals, failure status, resume/fork/list/delete and
the stdio service's concurrent `request_cancel` path without a real login.
