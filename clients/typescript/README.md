# @rangehow/tofu-sdk

Dependency-free TypeScript/JavaScript client for the native Tofu v4 API.
It uses the standard Fetch API and runs on Node 18+, modern
browsers, Cloudflare Workers, Vercel Edge, Deno, and Bun.

## Install

```bash
npm install @rangehow/tofu-sdk
```

## Structured-model quick start

Configure the owner-scoped `tofu.model-routing/v2` aggregate once, then select
the official model independently from its provider:

```ts
import { Tofu } from '@rangehow/tofu-sdk';

const tofu = new Tofu({
  baseUrl: 'https://tofu.internal',
  apiKey: 'workspace-token',
});

const result = await tofu.agents.run({
  messages: [{ role: 'user', content: 'Summarize this issue' }],
  trajectory: 'summary',
});
console.log(result.content);
```

Provider preference is orthogonal to model identity:

```ts
const result = await tofu.agents.run({
  messages: [{ role: 'user', content: 'Evaluate this model' }],
  model: { creator_id: 'example-creator', model_id: 'configured-model' },
  routing: { preferred_provider_id: 'provider-cluster-a' },
});
```

Use the exact identities of a configured model and provider. The Agent
endpoint can use the owner's configured default when `model` is omitted.
Read the available capabilities from `/api/v4/capabilities`.

## Resumable streaming

```ts
for await (const event of tofu.agents.stream({
  messages: [{ role: 'user', content: 'Summarize the supplied text' }],
})) {
  console.log(event);
}
```

`agents.run` and `agents.start` send a stable idempotency key. Their default is
one submission because only certain execution modes durably bind that key.
`agents.start` returns an HTTP 202 task handle. `agents.stream` submits once
and resumes the existing SSE task stream from `last_seq + 1` after a transport
drop.

## Lightweight versus full server

| SDK call | Lightweight sidecar |
|---|---|
| `agents.run/start/stream` | Supported |
| `tasks.get/events/stream/abort` | Supported |
| `capabilities()` | Supported |
| Chat compatibility, feature agents, keys, webhooks | Full application only |

Unknown additive response fields and event types remain available as ordinary
wire objects. Use `capabilities()` to select only installed features.

## Options

```ts
new Tofu({
  baseUrl: 'https://tofu-agent.internal',
  apiKey: 'sidecar-token',       // optional for loopback tokenless mode
  timeoutMs: 600_000,
  userAgent: 'my-product/1.0',
  fetchImpl: customFetch,
});
```

The client adds Bearer auth when `apiKey` is present. It retries safe GETs and
idempotent agent submissions on transport errors, 429, and 5xx responses with
bounded backoff. `TofuError` retains `status` and the unchanged `body`, and exposes
canonical `kind`, `retryable`, and `retryAfter` (positive seconds or `null`).

Successful API v4 envelopes are unwrapped once by the SDK. Object results retain
the historical `ok: true` discriminator when the payload omits it; explicit
payload values and nested `data`/`meta` fields are preserved. HTTP error bodies
are returned unchanged through the SDK's typed exception. This projection does
not change the server wire contract.

## Request lifetime

`timeoutMs` bounds each request through response-body consumption, including
SSE reads. Caller cancellation remains active alongside that deadline. Retries
use a fresh per-attempt deadline; caller cancellation also interrupts backoff
and is never retried. Completing JSON reads, finishing an SSE stream, or leaving
a stream loop early releases timers/listeners and cancels any remaining body.
A custom `fetchImpl` must honor the standard Fetch abort signal contract.

SSE parsing has a 16 MiB UTF-8 line and event budget, generated from
`contracts/api_v4.yaml` (`x-tofu-sdk-streaming`). Every field and comment counts;
CRLF and CR normalize to one LF for framing. Exceeding either bound closes the
stream and raises `TofuError` with status 413, kind `stream_resource_exhausted`,
and source `sdk`. This local rejection is not automatically retried. The budget
applies to individual frames, not the lifetime of a long-running stream.

JSON objects are emitted at the blank line ending a complete SSE frame. Multiple
`data:` lines form one event; incomplete final frames are discarded. Only valid
integer sequences advance the resume cursor, so missing, null, boolean and
malformed values cannot skip replay events. Named `done` / `error` / `aborted`
events terminate task replay without an extra status request.
