# Shared core utilities (mixed)

## Scope

`packages/tofu-core-utils/` holds first-party shared utilities: artifacts,
design-system data, cost experiments, durable workers, error envelopes, file
history, key stats, model catalog, pricing, provider endpoint, repo map,
runtime install-tree layout, self-update, server config and video analysis.

`pyjson` owns the shared provider JSON writer and byte counts. The engine
re-exports it for live traffic and `llm_sanitize` uses it for snapshot replay.

## Boundaries

- Prefer a domain crate when the behavior has a clear owner. Add here only a
  utility that two or more owners genuinely share.
- No HTTP server, durable task store or provider loop.
- A utility that gains persistence, credentials or a lifecycle needs its own
  owner and guide.
- `self_update` and `repo_map` are tooling domains, not a second application
  runtime.
- Keep dependency direction downward: this crate must not import a higher-level
  process owner.

## Verification

```sh
cargo test --locked --offline -p tofu-core-utils
make test-engine
make test-contracts
```

## Module ownership

Every public module is named here; extraction is demand-driven:
`artifacts`, `catalog_bundle`, `cost_engine`, `cost_experiments`, `design_sys`, `error`,
`experiments`, `fernet`, `git_checkpoint`, `json_store`, `key_stats`, `llm_audit`, `llm_sanitize`,
`mcp_settings`, `network_auth`, `pricing`, `provider_endpoint`,
`pycompat`, `resilient_http`, `runtime_layout`, `self_update`, `server_config`, `turn_contracts`,
`turn_intent`, `turn_projection`, `untrusted_fence`.

Antigravity CLI account checks moved to `packages/tofu-oauth/src/antigravity.rs`;
their consumers already depend on `tofu-oauth`. A shared utility with
persistence, credentials or a lifecycle needs its own owner; do not grow a
second application runtime here.
