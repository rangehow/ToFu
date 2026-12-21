# External agent runtime owner

## Scope

`packages/tofu-agent-runtime/` (binary `tofu-agent-runtime`) owns the Rust
contracts and adapters that delegate an agent turn to an external vendor
runtime: `src/contracts.rs` (capabilities, binding, session, turn, events,
usage), `src/registry.rs` (single declarative registry of supported CLIs,
protocols, ACP launch args, and zero-spawn host CLI discovery), `src/context.rs`
(full and incremental delta handoff projection, tail
command evidence, and content-addressed handoff records), `src/transition.rs`
(pure multi-CLI session transition planner), `src/routing.rs` (purpose gates),
`src/session.rs` (conversation-to-native binding records), `src/pool.rs`
(owner-scoped multiplexed daemon pool for shared runtimes such as Codex
app-server), `src/scope.rs` (Linux transient systemd user-scope process-tree
isolation and OOM detection with process-group fallback), `src/process.rs`
(bounded JSON-RPC line transport), `src/codex.rs` (Codex app-server),
`src/claude.rs` (Claude Code CLI stream-json adapter), and `src/acp.rs` (generic
ACP v1 driver serving Antigravity, OpenCode, Command Code, Qwen Code, Kiro,
Copilot, Gemini CLI, and `acp_custom`).

This crate owns no conversation, storage, routing, account or billing
authority. It never reads, copies or refreshes vendor credential files; the
installed CLI owns its login, native history and native tools.

## Boundaries

- One operation is an **agent turn**, never a `messages[]` model round. A
  runtime that can execute a turn is refused for title/embedding/L2-summary and
  unauthorized background-worker purposes unless it declares the capability.
- For an external-context runtime, full ToFu history is not replayed. The stdio
  service projects the composed context, sends one bounded handoff as part of
  the first user turn, records the digest/handoff id in a session binding, and
  sends only the new user input after `resume`. A new `open` is a new native
  session and gets a new handoff. Durable summaries and binding persistence
  belong to the conversation/storage owners, not this crate.
- Unsupported operations return a typed `RuntimeError`; never simulate success.
- `approval_mode` defaults to `deny`. With `approval_mode = "forward"` the
  transport streams an `approval.requested` event carrying `approval_id` and
  vendor options; the caller resolves it with `resolve_approval`. Do not copy
  raw command text or provider diagnostics into portable events or error
  messages.
- Child processes are owned process groups. Bound frames and notification
  buffers, fail the transport on malformed/oversized input, and reap on close.
  Stop cancels the active request and sends `turn/interrupt` or `session/cancel`.
- `supports_mcp` is true only when the binding supplies `mcp_servers`; the
  adapter passes those caller-owned server definitions into `thread/start`
  (`config.mcp_servers`) or `session/new`/`session/resume` (`mcpServers`).
  Native runtime tools are not certified by ToFu's tool gateway.

## Protocol authority

Codex facts follow `codex app-server generate-json-schema` (v2). ACP facts
follow `agy acp --sandbox` and `opencode acp` handshakes (`protocolVersion` 1,
`sessionCapabilities`, `_meta.antigravity.systemPrompt`, OpenCode `configOptions`).
Real probes are opt-in:
`cargo test --locked --offline -p tofu-agent-runtime --test real_cli_probe -- --ignored`.

## Verification

```sh
cargo test --locked --offline -p tofu-agent-runtime
cargo clippy --locked --offline -p tofu-agent-runtime --all-targets -- -D warnings
cargo fmt -p tofu-agent-runtime -- --check
```

Integration tests under `tests/` (`contracts.rs`, `rpc_deadline.rs`, plus shell
fixture `tests/fixtures/stalled_acp.sh`) verify contracts, deadline handling,
framing, and teardown without requiring live vendor logins.
