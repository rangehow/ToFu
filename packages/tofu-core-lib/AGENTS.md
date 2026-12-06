# Core domain modules (mixed)

## Scope

`packages/tofu-core-lib/` is a first-party domain crate for modules that do not
yet have a narrower owner: turn projection/timeline/patch, cost/telemetry/
trajectory, network/proxy/auth, queue/approval/observability, Git integration
and vault/API utilities.

## Boundaries

- This is not a general dumping ground. A new module must name its domain and
  the owner that will maintain it; if a narrower crate exists, use that crate.
- Pure domain only: no HTTP server, provider transport, durable store or task
  loop.
- A module that grows its own state machine, storage access or process
  lifecycle should move to a dedicated crate with an owner guide.
- `pycompat` is a wire-compatibility helper, not a Python runtime bridge.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-core-lib/Cargo.toml
make test-engine
make test-contracts
```

## Module ownership

Every public module is named here; extraction is demand-driven, not a
big-bang rename: `cost_engine`, `error`, `git_benchmark`, `network_auth`,
`ops_state`, `pycompat`, `rpc`, `telemetry_traj`, `turn_contracts`,
`turn_projection`, `turn_timeline`, `vault_api_utils`.

A module that gains its own durable state, process lifecycle or provider
transport moves to a named crate with this guide updated in the same change.
