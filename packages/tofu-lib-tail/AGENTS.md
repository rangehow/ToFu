# Mixed domain tail

## Scope

`packages/tofu-lib-tail/` holds first-party domain modules that do not yet have
a narrower owner: agent execution helpers, API site adapters, PDF/document
helpers, media language, replay/chat, runtime infrastructure and related
domains.

## Boundaries

- This crate is a migration tail, not a target architecture. A new domain must
  name its owner; if a narrower crate exists, add the code there.
- Pure domain only: no HTTP server, task store, provider loop or process
  supervisor.
- A module with its own durable state, credentials or lifecycle should be
  extracted into a dedicated crate with an AGENTS.md.
- Do not add a Python compatibility layer here; use the wire contract instead.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-lib-tail/Cargo.toml
make test-engine
make test-contracts
```

## Module ownership

Every public module is named here; extraction is demand-driven:
`agent_exec`, `api_sites`, `docs_pdf`, `error`, `limits_auth`, `media_lang`,
`pycompat`, `replay_chat`, `rpc`, `runtime_infra`.

A module with a clear domain owner moves there with a compatibility re-export
only while callers migrate.
