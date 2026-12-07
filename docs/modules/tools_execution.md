# Tools and execution

> **Cutover note (2026-12-07):** this map now names the Rust owners. The Python
> tool and MCP packages were deleted on 2026-12-04; their implementation
> history is in Git and in
> [`../RUST_REWRITE_EVIDENCE.md`](../RUST_REWRITE_EVIDENCE.md).

This domain owns tool visibility, schemas, validation, dispatch, effect
settlement and result projection. MCP client setup and plugin lifecycle are
separate owners; the wire contracts decide what reaches the model.

## Current owners

| Concern | Owner |
|---|---|
| Tool registry, schema normalization, lifecycle and catalog | `packages/tofu-core-rs/src/tools_catalog/` (`tool_catalog.rs`, `wire_schema.rs`, `contracts.rs`) and `packages/tofu-core-rs/src/engine/tools/registry.rs` |
| Tool Search gateway and progressive disclosure | `packages/tofu-core-rs/src/tools_catalog/gateway_schema.rs`, `gateway_search.rs`; `docs/contracts/TOOL_SEARCH_EXECUTION_GATEWAY.md` |
| Result envelope, surfaces and UI metadata | `packages/tofu-core-rs/src/tools_catalog/contracts.rs`, `packages/tofu-conversation-sync/src/tool_results.rs` |
| Native built-in tool adapters and dispatch | `packages/tofu-core-rs/src/engine/tools/` |
| Tool rounds, effect intents and settlement | `packages/tofu-core-rs/src/engine/session.rs`, `tool_effect.rs`, `settlement.rs` |
| Tool dispatch/context composition | `packages/tofu-core-rs/src/engine/tools/`, `context_composer/` |
| MCP client, rmcp transports and stdio host | `packages/tofu-mcp/src/` |
| MCP-over-HTTP routes | `packages/tofu-front-rs/host/src/routes/mcp.rs` |
| Browser tools | `packages/tofu-browser/`; `packages/tofu-core-rs/src/engine/tools/browser.rs` |
| Web search and extraction | `packages/tofu-search/rust/` |
| Project/file tools | `packages/tofu-project/`; `packages/tofu-core-rs/src/engine/tools/project_files.rs` |

The public tool contracts are `docs/contracts/TOOL_EXECUTION_POLICY.md`
(policy), `contracts/tool_result_query_v1.json` (result reads),
`docs/contracts/TOOL_SEARCH_EXECUTION_GATEWAY.md` (search/execute) and
`docs/contracts/TOOL_PLUGINS.md` (plugins). Change the contract first and
regenerate consumers.

## Execution flow

1. The model receives only the admitted tool schemas. Omitted tools stay
   executable through Tool Search but do not consume wire bytes.
2. Admission validates the call against the declared schema and the current
   role/policy. A schema failure is an admission error, not a tool effect.
3. A mutating call commits a durable `tool_effect` intent before entry. The
   effect owner executes once; an uncertain result is replayed from the
   receipt, never re-executed to "confirm".
4. The result is normalized into one canonical envelope: model text, display
   projections, structured metadata and any artifact/media references.
5. Settlement publishes the canonical result and terminal round state. A
   handler exception settles the round as an error and preserves the typed
   cause.
6. Tool Search and `execute_tools` run the same admission, effect and
   settlement path; they are not a second executor.

## Visibility and authority

- A tool is visible only when its declaration is admitted for the current
  role, surface and task policy.
- MCP tools are search-only: no MCP schema, name or listing enters the wire
  `tools` array or a composed context block. Connecting or dropping a server
  never changes the request prefix. Every connected tool remains in the
  executable catalog; `search_tools` returns its schema on demand and
  `execute_tools` runs it.
- Sub-agents inherit the parent's executable catalog, not human authority.
- A local Tool Search gateway is preferred; remote search is a fallback and
  must return the same envelope.
- Tool results are owner-scoped. A foreign result reads as not found, never as
  another owner's data.

## MCP boundary

MCP client setup and plugin lifecycle are owned by `packages/tofu-mcp/` and the
MCP routes. The tool engine sees only the admitted MCP tool descriptor and its
canonical result. MCP tools are search-only (see Visibility and authority);
the MCP owner never writes the model's wire `tools` array, a context block or a
second registry. A server connect/disconnect changes the executable catalog,
not the request prefix.

## Environment capabilities

Environment-dependent tools report capabilities from the composed runtime, not
from a hidden Python probe. Filesystem roots, shell availability, browser
transport, device pairing and network egress are explicit capability facts.
A missing capability returns a typed refusal with the missing surface; the
model may choose another tool, but the engine does not silently substitute.

## The file index lists what Git lists

Project file discovery and search use the shared repository index. Ignored
files stay hidden unless the request explicitly includes ignored paths; a
`.gitignore` rule is not reinterpreted by a second glob dialect. `list_files`,
`glob`, `grep_search` and `find` share one matching contract so a model sees
one answer for the same pattern. A missing path or rejected pattern is named
in the result; it is not silently treated as an empty tree.

## Output budget authority

Result budgeting is a projection concern, not an execution cap. The canonical
result is retained; the model view is bounded by the active context policy and
the tool-result query contract. A truncated view says so and preserves a
queryable path to the full result. The renderer never mutates the canonical
result to satisfy a display budget.

## Invariants

- One canonical result envelope per call.
- One durable effect intent per mutating call; read-only calls pay no effect
  overhead.
- One settlement path for success, refusal, cancellation and handler error.
- Tool schemas are declarative; no caller may add a private argument that the
  contract does not declare.
- Plugins and MCP servers cannot inject authority, a route or a second tool
  registry.
- A tool result never carries a credential in model-visible text; redaction is
  applied at the storage-client boundary.

## Test map

- Registry, schema, search-gateway, result and contract tests are co-located
  with their modules under `packages/tofu-core-rs/src/tools_catalog/`.
- `packages/tofu-core-rs/tests/` — engine tool rounds, effects, settlement and
  provider/tool wire.
- `packages/tofu-mcp/tests/` — rmcp transports, stdio sessions and MCP
  catalog/result behavior.
- `packages/tofu-front-rs/host/tests/native_routes*.rs` — MCP HTTP routes.
- `packages/tofu-search/rust/tests/` — search, extraction and MCP server.
- `packages/tofu-project/tests/` — project file, glob and command behavior.

## Verification

```sh
make test-mcp
cargo test --locked --offline --manifest-path packages/tofu-tools/Cargo.toml
cargo test --locked --offline --manifest-path packages/tofu-core-rs/Cargo.toml
make test-contracts
```
