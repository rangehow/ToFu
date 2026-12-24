# Browser domain

## Scope

`packages/tofu-browser/` owns browser access policy and protocol: site scopes,
tab/session models, authenticated reads, cookies, content and data-island
projection, network evidence, media/file-transfer state, form fill, devtools,
workflow adapters and redaction.

Entry points: `src/lib.rs`, `src/dispatch.rs`, `src/bridge.rs`, `src/access.rs`,
`src/protocol.rs`, `src/page.rs`, `src/content.rs`, `src/stateful_ops.rs`,
`src/pdf_print.rs`, `src/visual_session.rs`, and
`src/cdp_backend.rs`. The host-side transport is
`packages/tofu-front-rs/host/src/routes/browser.rs`; browser tools are adapted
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
cargo test --locked --offline -p tofu-browser
make test-contracts
make test-frontend
```
