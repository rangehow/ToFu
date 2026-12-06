# Browser domain

## Scope

`packages/tofu-browser/` owns browser access policy and protocol: site scopes,
tab/session models, authenticated reads, cookies, content and data-island
projection, network evidence, media/file-transfer state, form fill, devtools,
workflow adapters and redaction.

Entry points: the modules in `src/lib.rs`; the CLI/JSON-lines daemon is
`src/rpc.rs`. The host-side transport is
`packages/tofu-front-rs/host/src/browser_bridge.rs`; browser tools are adapted
in `packages/tofu-core-rs/src/engine/tools/browser.rs`.

## Boundaries

- This crate owns policy and projection, not a browser engine or a credential
  store.
- A URL/credential is redacted before model-visible text; a private address or
  blocked origin is refused.
- Authenticated reads use the owner's existing browser session; a missing
  session is a typed refusal, not a silent anonymous fetch.
- A page snapshot preserves source identity and timestamps; it is not a second
  web cache.

## Verification

```sh
cargo test --locked --offline --manifest-path packages/tofu-browser/Cargo.toml
make test-contracts
make test-frontend
```
