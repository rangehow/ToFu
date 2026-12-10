# Business domains

## Scope

`packages/tofu-business-domains/` owns first-party business domains: billing,
MyDay, automations and conversation references.

Entry points: the modules in `src/lib.rs` (`automations`, `billing`,
`conv_ref`, `myday`, `schema`, `error`), consumed directly as a library by
`tofu-core-rs`, `tofu-front-host`, `tofu-server` and `tofu-sql-authority`.
HTTP projection lives in the front host; durable state in the selected
storage authority.

## Boundaries

- Domain policy only: no route, task loop or provider transport.
- Billing amounts and currency are explicit; a missing price is unknown, never
  zero.
- An automation transition is durable and idempotent; a retry replays the
  receipt, not the side effect.

## Verification

```sh
cargo test --locked --offline -p tofu-business-domains
make test-contracts
make test-server
```

## Module ownership

Every public module is named here: `automations`, `billing`, `conv_ref`,
`error`, `myday`, `schema`.

Billing, automations, MyDay and conversation references are separate product
domains sharing this build unit; a change should name which domain it owns.
