# TypeScript SDK guidance (`@rangehow/tofu-sdk`)

## Scope

`clients/typescript/` owns the public zero-dependency TypeScript v4 API and
SSE streaming SDK (`@rangehow/tofu-sdk`, Node 22+). Its package version tracks
the repository root `VERSION`.

## Module map

- `src/index.ts`, `src/client.ts` — public `Tofu` client entrypoint and options.
- `src/api-v4.generated.ts` — **generated** v4 API types from `contracts/api_v4.yaml`
  via `packages/tofu-xtask/` (`make contracts`). Never hand-edit.
- `src/agents.ts`, `src/tasks.ts`, `src/accounts.ts` — domain client methods.
- `src/transport.ts`, `src/protocol.ts`, `src/streaming.ts`, `src/sse-framer.ts` —
  HTTP transport, error envelopes, and replay-cursor SSE framing.
- `src/types.ts`, `src/version.ts` — shared types and SDK version constant
  (kept aligned with `package.json` and root `VERSION`).

## Boundaries

- Edit `contracts/api_v4.yaml` or `contracts/events_v1.json` first and run
  `make contracts` before updating hand-written SDK wrappers.
- Keep `transport.ts` and `sse-framer.ts` dependency-free and aligned with
  `docs/contracts/HEADLESS_API.md` and `docs/contracts/API_CONTRACT.md`.

## Verification

```sh
make test-sdk
make contracts-check
```
