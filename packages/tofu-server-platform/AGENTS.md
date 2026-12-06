# Server platform

## Scope

`packages/tofu-server-platform/` owns server-platform modules: HTTP transport,
logging, production lifecycle, local serve and runtime. It is the pure-domain
side of the process platform; `tofu-server`, `tofu-front-host` and
`tofu-manager` compose it.

Entry points: `src/http_transport/`, `src/logging_pkg/`, `src/production/`,
`src/local_serve/`, `src/runtime/`, `src/server/`, `src/rpc.rs`.

## Boundaries

- This crate owns transport/lifecycle helpers, not route policy or domain state.
- A listener binds an explicit address; no implicit public bind.
- Logs are structured and redacted; a secret or raw request body never enters a
  log line.
- A shutdown/drain joins its owned work; a failed join is reported.
- No second app factory or readiness gate.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-server-platform/Cargo.toml
make test-server
```
