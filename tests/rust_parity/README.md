# Shared Rust differential runner

The runner and JSONL protocol are adopted from parity checkpoint `0efbc876c3`.
This tranche does not include the separate private corpus, capture tooling, or
live-deployment fault runner. The source-bound `engine_session` gate previously
used this command; it is temporarily unavailable, and the legacy entry refuses it:

```sh
python3 scripts/remote_cargo.py -C packages/tofu-core-rs \
  --after-build release/tofu-engine tests/rust_parity_engine/remote_gate.sh \
  build --locked --offline --release --bin tofu-engine
```

For debugging only, locally build in `packages/tofu-core-rs` with the same
`build --locked --offline --release --bin tofu-engine` arguments and pass the
explicit binary to `tests.rust_parity_engine.shared_harness`. That is not the
same evidence: it does not establish the source snapshot, fresh-binary digest,
or a constrained environment. The source-bound gate remains pending a reviewed
local replacement. Unsupported answers, count mismatches, nonzero exits and byte differences fail
this gate. No output normalization applies to `engine_session`. Same-process
replays do not certify recovery after an engine process kill.
