# Task domain helpers

## Scope

`packages/tofu-tasks/` owns pure, stateless task-level domain helpers embedded
by `tofu-core-rs`, `tofu-front-host`, `tofu-orchestration`, and `tofu-server`.

Modules:

- `background` — background command ID validation, POSIX shell quoting, RFC 4122
  UUIDv5 namespace URL IDs, completion envelopes, and poll/kill formatting.
- `compaction_payload` — native Turn compaction payload validation and assembly.
- `external_runtime` — interactive-only runtime gating, prompt/handoff
  extraction, error mapping, and child worker prompt builders.
- `message_builder` — image MIME sniffing, reply quote and conversation
  reference formatting, diagnostic transcript reconstruction, and base64 snapshot
  stripping.
- `mode_identity` — interaction-mode runtime normalization and generated Turn
  actor/kind identity.
- `segments` — archived tool-round segment assembly and injected system-note
  placement.
- `snapshot_replay` — incremental request snapshot delta and context lineage
  reconstruction (`SnapshotRebuilder`, `WireSnapshots`).
- `wire_inspector` — Request Inspector Turn grouping and conversation wire feed
  folding.

## Boundaries

- Pure domain logic only (`#![forbid(unsafe_code)]`): zero I/O, zero storage
  handles, zero provider calls, zero process spawning.
- The resident engine owns execution rounds (`tofu-core-rs/src/engine/`); the
  front host owns HTTP/SSE projection (`tofu-front-rs/host`); the server owns
  durable manual compaction orchestration (`tofu-server`).

## Verification

```sh
cargo test --locked --offline -p tofu-tasks
```

Unit tests live alongside their owning modules in `src/`.
