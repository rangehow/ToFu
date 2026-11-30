# Phase 1 Rust front-door host foundation

## Scope

`packages/tofu-front-rs/host/` owns the Rust front-door host foundation:
listener bind, local `/healthz`, checkout static assets, streaming reverse proxy
to the retained application, the optional native `/api/push` path, signed
client-peer proxy claims, credential transport selection (`credential.rs`) and
resolved auth state / scope vocabulary (`auth.rs`).

`packages/tofu-front-rs/push/` owns the standalone push socket library.

## Boundaries

- This is not a selected production front door. Credential lookup, authority
  validation, conversation SSE ownership and the WS push multiplex remain with
  their Python owners until their Phase 1 parity gates pass.
- `auth.rs` owns identity/scope state only. It does not authenticate a token,
  read storage, allocate owners or coerce an account subject into a repository
  owner. `owner_user_id` is the only repository identity. Owner ids accept
  ASCII and the Arabic-Indic, Extended Arabic-Indic, Devanagari and Fullwidth
  decimal blocks; other Unicode Nd blocks and values above `i64` are an
  intentional narrowing recorded here, not silent parity.
- `authz.rs` reads `public` / `required_scopes` from the generated
  `tofu_contracts::generated_api_v1::OPERATIONS`; never add a second route-scope
  table. `files`, `capabilities`, `agents:bridge`, `agents:mcp`,
  `agents:trading`, `conversation.execute`, `skills:read` and `skills:install`
  are capability/below-route scopes, not HTTP route scopes.
- `storage_auth.rs` is the enforcing credential path: it validates through the
  storage client's `credential.validate` and treats `credential.touch` as a
  best-effort audit write that never rejects a validated principal. The host
  connects as `TOFUDB_OWNER_ID` (default personal id `1`) through the loopback
  storage connection; that is an authority identity, not a request principal.
- `credential.rs` selects a transport candidate; it never validates it.
- `proxy_identity.rs` signs the real client peer for a trusted proxy; Python
  verifies the claim behind `TOFU_BEHIND_TRUSTED_PROXY` and fails closed.
- Keep the host streaming: do not buffer SSE, uploads or proxied responses.

## Verification

```sh
cd packages/tofu-front-rs/host
cargo test --offline
cargo test --offline --test proxy
cargo clippy --offline --all-targets -- -D warnings
cargo fmt --check
```

The auth-state tests mirror `lib/api_keys/_context.py` and
`lib/identity.require_user_id`. They are a Rust owner port, not a credential
authority and not a front-door cutover.
