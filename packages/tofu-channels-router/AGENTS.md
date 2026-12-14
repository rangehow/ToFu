# Channels and router

## Scope

`packages/tofu-channels-router/` owns the channel domain (models, protocol
codec, outbox, quotes, delivery rendering, platform normalizers) and the router
domain (Global/Project Router decisions, relay, forwarding, delegation,
proactive work, watchdog, office facts).

Entry points:

- `src/channels/` — channel models, protocol, adapters, and decomposed
  `src/channels/outbox/` (7 modules: `mod`, `admission`, `part_planning`,
  `parts_and_chunks`, `lifecycle`, `delivery_notices`, `reconcile`).
- `src/router/` — router home, decisions, forwarding, relay, owner ops,
  watchdog, proactive, scoped directives and decision gate.
- `src/lib.rs` — pure-Rust library entry consumed in-process by `tofu-core-rs`
  and `tofu-front-host`.

## Boundaries

- Channel adapters translate the channel protocol; they do not own task
  execution, storage or model dispatch.
- A router is a Coordinator with a durable conversation, not a second agent
  loop. Project work is dispatched through `tofu-project`/`tofu-server`.
- Synthetic events and worker messages never inherit human authority. Owner
  delegation is audited and revocable; destructive/external actions are gated.
- A channel outbox item is durable intent; a failed send is retried/reported,
  not silently dropped.
- The router tool ceiling is explicit; a continuation keeps its original
  catalog.

## Verification

```sh
cargo test --locked --offline -p tofu-channels-router
make test-channel-stdio
make test-project
make test-server
```

Router policy is `docs/ROUTER.md`; channel semantics are `docs/CHANNELS.md` and
`docs/CHANNEL_PROTOCOL.md`.
