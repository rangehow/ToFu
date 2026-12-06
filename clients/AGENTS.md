# SDK guidance

## Scope

`clients/typescript/` is the public consumer of the native API contract. It
must remain usable without importing the server application.

## Owners

- `src/index.ts` exports the facade. `client.ts` assembles clients.
  `protocol.ts`, `transport.ts`, `streaming.ts`, `sse-framer.ts`, and
  `tasks.ts`, `agents.ts`, `accounts.ts` own their respective boundaries.
  `types.ts` contains public types. Resource-to-client imports are type-only.
- Keep `src/version.ts` aligned with the package's release metadata.

## Editing rules

- `contracts/api_v4.yaml` owns the wire contract. `src/api-v4.generated.ts`
  is retained generated bootstrap data; `make contracts-check test-sdk` runs
  the wire and SDK gates. Do not hand-edit the generated file.
- Keep paths, authentication, request and response types, pagination, streaming,
  timeouts, cancellation, and typed errors aligned with the native API.
- Preserve package boundaries and supported runtime versions. The SDK depends on
  the wire contract and standard client APIs.
- Examples and fixtures use fake credentials and deterministic local endpoints.

## Verification

Run `make contracts-check test-sdk`. The SDK tests consume built `dist` and
`tests/fixtures/sdk/stream_frames.json` supplies the stream cases. For package
layout changes, pack the SDK and import the installed tarball from outside the
repository.
