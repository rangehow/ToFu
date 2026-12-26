# Browser worker owners

- `command-timeouts.generated.js`: generated single-authority command timeout
  constants (`COMMAND_TIMEOUT`, `COMMAND_TIMEOUT_OVERRIDES`) rendered from
  `contracts/browser_command_timeouts_v1.json` by `make contracts`.
- `result-outbox.js`: transient server/device/profile queues and single-settlement
  receipts; leased results count as pending until acknowledged.
- `poll-transport.js`: one request, abort/deadline, retry timer, HTTP classification
  and public connection status. Every post-await action verifies request ownership.
- `command-execution.js`: scoped in-flight deduplication, command deadline,
  temporary-resource cleanup, counters and result enqueue.
- `main-document.js`: one captured navigation's Document request/response identities
  and extraction-bracketed main-frame status; it creates no network request.
- `server-url.js`: the only server-address authority. Every path that accepts
  or restores a server URL (popup, storage, preseed, tab detection, repair
  reaper) normalizes through it; resolve probes `<base>/api/health`.
- `security-guards.js`: single authority for protected/binary URL checks,
  expected-domain matching, batch target isolation (`mergePageBatchStepParams`),
  origin-marker match prefix scoping, and URL/text/cookie secret redaction.
- `../background.js` supplies explicit Chrome/network/timer ports. These are
  classic worker scripts, loaded synchronously before registering listeners;
  never capture these classes from a function serialized into a page.

## Verification

Run `tests/browser_observation.test.cjs` and the Node worker probes in
`tests/support/browser_worker_loader.cjs`,
`tests/support/browser_main_document_probe.cjs`, and
`tests/support/browser_popup_server_lifecycle.cjs`, plus
`cargo test --locked --offline -p tofu-browser`.
