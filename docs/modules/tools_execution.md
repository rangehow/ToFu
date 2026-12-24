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
2. Admission validates the call against the declared schema (which must not
   drift from the advertised wire schema: every advertised property is accepted
   and validation never requires fields omitted from the advertised contract,
   enforced by `registry::tests`) and the current role/policy. Parameter repair
   (`packages/tofu-core-rs/src/engine/tool_repair.rs`) normalizes near-miss
   aliases (including `glob`/`find_files` `patterns`/`queries` -> `searches[]`
   and single-pattern aliases) and refuses echoed compacted-history stubs
   (`_l1_omitted_bytes`, `_recall_hint`, `_l1_truncated_raw_args`, or
   standalone `[omitted ...; recall_span(...)]` values) before schema
   validation. A schema failure is an admission error, not a tool effect;
   missing-required rejections also name undeclared supplied parameters so the
   model can correct the argument shape before retrying. `run_command`
   (`packages/tofu-core-rs/src/engine/tools/command.rs`) executes via
   `/bin/bash` (or `/usr/bin/bash`, falling back to `/bin/sh`) so both POSIX
   scripts and common bash idioms (`set -euo pipefail`, `${PIPESTATUS[0]}`,
   `[[ ... ]]`) work cleanly under OS Landlock/Seatbelt confinement.
3. Speculative read-only execution during streaming stops at the first mutating
   tool call in a round (strict write-barrier). Once the round settles into
   admitted calls, `packages/tofu-core-rs/src/engine/session.rs` partitions them
   into causal waves in declaration order: consecutive `ReadOnly` calls run
   concurrently, consecutive file-mutating calls targeting disjoint canonical
   paths run concurrently, and same-path conflicts or opaque mutating calls
   introduce wave barriers while preserving exact declaration-order settlement.
   `packages/tofu-core-rs/src/engine/tools/managed_file_write.rs` acquires the
   per-path `FileEditMutex` before reading the preimage or computing the diff.
4. A mutating call commits a durable `tool_effect` intent before entry. The
   effect owner executes once; an uncertain result is replayed from the
   receipt, never re-executed to "confirm".
5. All file-mutating tools (`managed_file_write`, `write_file`, `edit_file`,
   `multi_edit`, and `apply_patch`) run one shared `after_file_mutation` hook in
   `packages/tofu-core-rs/src/engine/tools/mod.rs` (post-edit LSP diagnostics,
   JSON syntax checks, `IntegrationRadar`, non-blocking LSP warm-up, and lazy
   once-per-turn nested `AGENTS.md` discovery). `apply_patch` in
   `packages/tofu-core-rs/src/engine/tools/fs_ops.rs` uses `@@ -old_start,... @@`
   line anchors to disambiguate duplicate hunks (refusing unanchored ambiguity),
   falls back to `compute_diff` drift tolerance, and rolls back earlier files
   atomically on multi-file failure.
6. The result is normalized into one canonical envelope: model text, display
   projections, structured metadata and any artifact/media references. Valid
   images from MCP `/tool_result/image_contents` (`packages/tofu-core-rs/src/engine/tools/mcp.rs`)
   and `browser_screenshot` (`packages/tofu-core-rs/src/engine/tools/browser.rs`)
   are staged via `stage_tool_image` into the model vision pipeline with compact
   text metadata.
7. Settlement publishes the canonical result and terminal round state. A
   handler exception settles the round as an error and preserves the typed
   cause.
8. Tool Search and `execute_tools` run the same admission, effect and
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
canonical result: `packages/tofu-core-rs/src/engine/tools/mcp.rs` reads nested
`/tool_result/is_error` accurately and stages decoded `/tool_result/image_contents`
for vision inspection, while `packages/tofu-mcp/src/bridge.rs` prunes forgotten
server reconnect locks. MCP tools are search-only (see Visibility and authority);
the MCP owner never writes the model's wire `tools` array, a context block or a
second registry. A server connect/disconnect changes the executable catalog,
not the request prefix.

## LSP, sandbox and project-rule boundaries

- `packages/tofu-core-rs/src/engine/tools/lsp.rs` distinguishes server-initiated
  JSON-RPC requests (`method` + `id`) from responses (`id` without `method`),
  answers server requests cleanly without colliding with pending client IDs,
  sends `textDocument/didSave` after `didOpen`, deduplicates concurrent spawns
  per `(workspace, language)` via single-flight, and imposes no arbitrary active
  session cap.
- `packages/tofu-core-rs/src/engine/tools/os_sandbox.rs` withholds sensitive home
  entries including `.ssh`, `.aws`, `.gnupg`, `.kube`, `.docker`, `.npmrc` and
  `.pypirc`.
- `packages/tofu-core-rs/src/engine/memory_index.rs` retains full repository
  `AGENTS.md` without truncation, paginates `record.list` past 1,000 memories,
  and caches one project-isolated hybrid index per `(owner_user_id, project_uid, expected_dim)`
  with query-time scope/tag filtering and durable version witness fast-path.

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
