# Licensing

## Scope

`packages/tofu-licensing/` owns offline-verifiable Ed25519 commercial licensing
and tier entitlements for Tofu Studio: policy, model/device entitlements,
ledger, admin operations and cryptographic verification.

Entry points: `src/policy.rs`, `model.rs`, `devices.rs`, `ledger.rs`,
`crypto.rs`, `store.rs`, `admin.rs`; the `tofu-license` binary is the operator
surface.

## Boundaries

- Verification is offline and signature-based; no network call is required to
  admit a license.
- A license names its edition, seats/devices and expiry; an unknown or
  tampered signature is refused.
- The ledger is append-only evidence; do not synthesize a missing entitlement.
- The Open Core surface must remain usable without a license.

## Verification

```sh
cargo test --locked --offline -p tofu-licensing
make test-contracts
```
