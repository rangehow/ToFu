# Search package guidance

## Scope

This directory owns the independent Rust search package, its CLI and stdio
MCP server. Start with [README.md](README.md) and the root
[network authority](../../docs/NETWORK.md).

## Runtime boundaries

- `rust/src/lib.rs` identifies the standalone operations. The HTTP runtime
  owns provider calls, response bounds and per-hop URL checks. The package owns
  extraction, ranking and evidence projection.
- The host owns credentials, browser authorization and shared route policy.
  Preserve package independence from host, storage, identity and browser
  modules. Pass host policy through the existing provider ports.
- Preserve the distinction between valid empty responses, unavailable providers
  and failed responses. Verify provenance and useful-result projection at the
  public CLI or MCP boundary when changing these paths.

## Verification

Run `cargo test --locked --offline --manifest-path rust/Cargo.toml` locally.
Use the existing corpus fixtures and protocol tests for changes to extraction,
provider parsing and MCP. `install.sh` installs the native binaries from the
locked manifest. The former Python layer and its test tooling were retired.
