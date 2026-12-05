# Native engine wire replay

`make test-source-bound` builds the production engine and SQL authority, then
runs their fixed native wire suites on a clean committed source snapshot. The
runner records the commit, tree, source archive SHA-256, and hashes of the
production and test executables. See [Rust builds](../../docs/RUST_BUILDS.md).

The engine test sends the retained JSONL corpus from
`tests/rust_parity_engine/cases.jsonl` to `tofu-engine parity`. It checks the
response count, order, identity and part names. It compares the decoded
outcome, provider requests, tools, fallbacks and events byte for byte against
`packages/tofu-core-rs/tests/fixtures/engine_session_golden.json`. The fixture
contains the retained historical reference; updates require a reviewed
behavior change.

For development, run `cargo test --locked --offline --test engine_session_golden`
from `packages/tofu-core-rs`. Run `make test-chaos` for storage-backed process
faults and recovery.
