# Business domains

## Scope

`packages/tofu-business-domains/` owns first-party business domains: billing,
goal runs, MyDay, automations, conversation references, PDF parsing and the
embedded agent API.

Entry points: the modules in `src/lib.rs`; the JSON-lines RPC/CLI surface is
`src/rpc.rs`. HTTP projection lives in the front host; durable state in the
selected storage authority.

## Boundaries

- Domain policy only: no route, task loop or provider transport.
- Billing amounts and currency are explicit; a missing price is unknown, never
  zero.
- A goal/automation transition is durable and idempotent; a retry replays the
  receipt, not the side effect.
- PDF parsing returns structured evidence; a failed parse is typed and does not
  fabricate a page or a number.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-business-domains/Cargo.toml
make test-contracts
make test-server
```

## Module ownership

Every public module is named here: `automations`, `billing`, `conv_ref`,
`error`, `goal_runs`, `myday`, `pdf_parser`, `rpc`, `schema`, `tofu_agent`.

Billing, goals, automations, MyDay and PDF parsing are separate product
domains sharing this build unit; a change should name which domain it owns.
