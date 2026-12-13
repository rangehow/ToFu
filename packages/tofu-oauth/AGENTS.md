# OAuth and subscriptions

## Scope

`packages/tofu-oauth/` owns OAuth protocol and subscription access: PKCE, JWT,
provider cloaking, Codex device/login/catalog/usage, personal Antigravity CLI
account checks, accounts, flow manager, quota and provider adapters.

Entry points: `src/pkce.rs`, `jwt.rs`, `flow_manager.rs`, `accounts.rs`,
`account_usage.rs`, `plan_usage.rs`, `subscriptions.rs`, `token_store.rs`,
`codex_native.rs`, `cloaking.rs`, `antigravity.rs`, `opencode.rs`, `providers.rs`.

## Boundaries

- Tokens and plaintext credentials stay in the encrypted secret owner; this
  crate handles redacted metadata and token exchange.
- A login/refresh is an owner action; a probe or catalog poll does not grant a
  model or widen access.
- A revoked/expired account is a typed refusal; it never falls back to an
  anonymous key or another owner.
- OAuth state, PKCE verifier and callback identity are single-use.

## Verification

```sh
cargo test --locked --offline -p tofu-oauth
make test-server
make test-contracts
```
