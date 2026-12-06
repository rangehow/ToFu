# Shared core utilities (mixed)

## Scope

`packages/tofu-core-utils/` holds first-party shared utilities: artifacts,
design-system data, cost experiments, durable workers, error envelopes, file
history, key stats, model catalog, pricing, provider endpoint, repo map,
self-update, server config and video analysis.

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
cargo test --locked --offline --manifest-path packages/tofu-core-utils/Cargo.toml
make test-engine
make test-contracts
```

## Module ownership

Every public module is named here; extraction is demand-driven:
`artifacts`, `compat`, `cost_experiments`, `database_panel`,
`design_sys`, `durable_worker`, `error`, `error_envelope`, `experiments`,
`feishu`, `file_history`, `json_store`, `key_stats`, `llm_sanitize`,
`mcp_settings`, `model_catalog`, `pricing`, `provider_endpoint`, `repo_map`,
`rpc`, `self_update`, `server_config`, `video_analysis`.

Antigravity CLI account checks moved to `packages/tofu-oauth/src/antigravity.rs`;
their consumers already depend on `tofu-oauth`. A shared utility with
persistence, credentials or a lifecycle needs its own owner; do not grow a
second application runtime here.
