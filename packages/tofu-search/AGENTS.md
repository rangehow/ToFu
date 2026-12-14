# Native search

## Scope

`packages/tofu-search/rust/` owns the native search kernels and runtime:
lexical matching, passages, dedup, BM25, URL keys, source authority, citation
parsing, HTML extraction, fetch/readability, safety guard, hybrid fusion,
evidence coverage and the stdio MCP search server.

Entry points: the modules in `rust/src/lib.rs` (including decomposed
`rust/src/http_fetch/` and `rust/src/html/`); binaries are `tofu-search-cli`
and `tofu-search-mcp`. See [`rust/AGENTS.md`](rust/AGENTS.md).

## Boundaries

- Search returns evidence, not a model answer. A fetch/extract failure is a
  typed result; it is not replaced by an invented summary.
- URL/source safety and blocklists are applied before fetch. A blocked or
  private address is refused.
- Passages carry their source URL and range; a citation must resolve to the
  fetched evidence.
- The host owns credentials, browser authorization and shared route policy.
  Pass host policy through the existing provider ports; do not import host,
  storage, identity or browser modules.
- Keep a valid empty response, an unavailable provider and a failed response
  distinct. Verify provenance and useful-result projection at the public CLI or
  MCP boundary.
- The native kernels are the runtime authority; retained Python-era
  parity fixtures are historical evidence, not a callable oracle.
- The MCP server exposes the same search engine; it does not add a second
  ranking path.

## Verification

```sh
cargo test --locked --offline -p tofu-search-native
make test-harness-index
```

Native search integration: `packages/tofu-db/src/turn_search*` and
`packages/tofu-harness-index/`.
