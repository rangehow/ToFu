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
