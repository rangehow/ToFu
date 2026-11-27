# Browser operator-ban selective admission: evidence and limits

## Decision

**Status: selective browser access remains unproven and is not enabled.** Keep
`browser_policy_unenforceable` for a nonempty or unreadable operator ban. The
recorded experiments below show why a tab-only declarativeNetRequest (DNR)
rule, an ordinary `webRequest` listener, or a tab-attached CDP Fetch listener is
not by itself a command-scoped, crash-safe, before-network policy boundary.
This document is evidence, not an authorization to request new permissions,
route browser traffic independently, use the owner's browser, or bypass the
existing [operator-ban contract](../../contracts/TOOL_EXECUTION_POLICY.md).

## Current authority and identity

* The deployment-wide operator list is `search.skip_domains`, read and migrated
  by `lib/search/saved_domain_lists.py`; `fetch_skip_domains` is different.
  URL matching belongs to `lib/search/url_blocklist.py` and its generated search
  package copy. The current host contract handles IDNA, effective ports and
  ambiguous encoded/path variants and checks both original and actual request
  URLs. This investigation does **not** implement a JavaScript/DNR copy or
  claim that browser-side matching is equivalent.
* The API process owns the authenticated extension poll and queue. The
  execution host forwards through `lib/browser/bridge_relay.py`; the queue
  validates and binds `owner_user_id`, `client_id`, and a command UUID before
  claim, and checks the operator list at enqueue and claim. The extension
  receives `{id, type, params}` for the addressed connection; its command
  executor scopes deduplication/results by `(serverUrl, clientId, profile,
  command.id)`. Those identifiers do not automatically appear on every browser
  request. A URL, origin, timestamp, `tabId: -1`, or worker target alone is
  not a trusted command or owner identity.
* The extension performs its credentialed file-classification `fetch` in its
  service worker **before** the temporary navigation tab exists, with
  `redirect: 'follow'`; a classified file reuses that exact response for
  FILE_EXPORT. A tab rule cannot retroactively protect that first request.
  `mainDocument` separately associates the extracted document with the final
  CDP-observed effective HTTP status. Neither mechanism is changed here.

### Synthetic request-selection contract

`tests/browser/test_browser_policy_request_selection.py` makes the admission
requirement executable without a browser. Its filtering dispatcher receives
the exact URL each form would request: the document, a synthetic post-redirect
target, an iframe, a script, an XHR and a service-worker request. It serves an
unblocked destination and records **zero** dispatches for a banned one; a
policy change also applies to the next synthetic hop. It does **not** follow a
real HTTP redirect, execute a page or worker, or prove any browser lifecycle.
This is a specification for a future transport, not evidence that the current
one meets it.

The same suite pins why the current whole-browser refusal remains necessary:
the canonical matcher is explicitly HTTP(S)-only, so `ws://`/`wss://` and
UDP/WebRTC are not URL-matched. A tab route or per-request HTTP hook therefore
cannot claim complete coverage while those channels exist. The legacy
extension queue refuses banned and even otherwise-allowed network commands
before enqueue and claim; this suite's synthetic mapping covers the enqueue
path, while the adjacent dispatch suite covers claim. Its mapping raises on the
first insertion itself, so the positive test proves no mapping write occurred
and no command was returned; its negative control removes the refusal and fails
at that insertion. The test also asserts the exact typed
`browser_policy_unenforceable` prefix; the old `result is None` assertion would
have passed after a timeout under that removal. The pool refuses its built-in
fetch kinds before acquiring a browser. The host `page_preview` custom-handler
surface refuses network, active or unproven previews before submitting to the
pool, while a passive local static document that passes its narrow
attribute-free proof remains the designed offline exception. Tests cover that
allowed document plus refused URL and script documents. Other third-party or
custom pool handlers are outside this test and outside the pool's built-in
admission; they must enforce their own policy, and no new permission is added
here. A non-string command type is treated as unknown and refused rather than
raising a queue error.

The single strict persisted-policy reader lives in
`lib/search/saved_domain_lists.py` (`strict_saved_skip_domains`); the browser
queue and `page_preview` both call it. Absent `search`/`skip_domains` and an
explicit `[]` are legal empty policies; a schema-1 list without a schema key
keeps its documented seeded-host migration; schema 2 without a list is an
empty policy. Non-list or non-string `skip_domains`, an unknown or malformed
schema field, and a schema field with no list are uninterpretable and produce
the typed refusal before queue mapping/claim and before preview pool submission. The generic package reader still maps malformed lists to empty for
non-security consumers; neither security entry point treats that as permission.
Tests cover legal absence/empty/schema-1 defaults, schema-1 operator entries,
unsupported/malformed schemas with and without a list, and the passive-local
preview exception.

Claim re-checks caller Stop after the policy read under the same queue lock; a
forced interleaving test sets the Stop event during that read and proves no
claim and no returned command. A Stop after that final check is ordered after
the claim and cannot retract an external action already claimed, matching the
existing queue contract. The same final boundary also re-evaluates the caller's
existing `created_at + timeout` deadline with a fresh clock: the initial filter
samples `now` before the policy read, so a blocked read could otherwise publish
a claim after the caller had already timed out. A controlled real-sender test
holds the policy read past that deadline and proves no claim; freezing the
queue clock reproduces the old claimed command (`exit 1`). No timeout or tuning
parameter was added, and already-claimed work is untouched. The policy read is
under the queue lock, but there is no shared configuration generation or
cross-process lock with the Settings writer: atomic file replacement makes a
read see a complete old or new document, and a write committing after that read
is ordered after this claim's policy decision. No cross-process global lock or
new authorization default was added.

The tests themselves only replace Python socket names; that is not an OS or
process isolation boundary. The recorded run additionally used an external,
author-supplied `sitecustomize` guard under `env -i` and a scratch data root
that allowed only literal loopback and refused the real deployment config
canaries. That guard is a run condition, not shipped with the test, and this
document does not claim that the test enforces it. Earlier ordinary pytest runs
whose command line did not show `env -i` are not retroactively covered by this
guard: their pre-import isolation and whether they read the real configuration
are **unknown**. Only the `env -i` scratch runs recorded here are asserted
isolated; no real data or logs were opened for this evidence.

Revision provenance: the original candidate `0bb00e12` has parent
`9f88ca21`; its merge `b17413f`, `bd1daa56`, `106e3efe`, `4fc35276`,
`0c9dd72e`, and this rework are private checkpoint-branch commits, not commits
on shared `main`. This worktree merged shared `main` at `519d39ed` for
verification only. The identifier `98a9ea2` from the earlier task text is not a
Git object in this repository and is not a valid reference for this work.

Verification at this rework: the focused isolated run passed 265 tests with
zero non-loopback socket/DNS guard events; the broader adjacent run had 538
passed, 11 skipped, 4 deselected and one pre-existing failure,
`test_browser_task_queue_stop.py::test_success_and_extension_failure_without_stop`,
reproduced unchanged in a clean checkout of shared `main` at `519d39ed` (the
test still expects the raw extension error text while the handler now returns
a redacted typed error). The old false-positive baseline was reproduced from
`0bb00e12`: with a plugin removing `browser_command_policy_refusal`, the old
`result is None` assertion passed after the queue timeout (`1 passed`, 4.44 s).
The reworked test fails at the mapping insertion itself under the same removal,
before returning a command. Replacing the strict persisted-policy reader with
the generic empty-set reader made the malformed-policy case fail at mapping
insertion (`exit 1`), so that control is not vacuous. Disabling the second Stop
recheck made the forced policy-read interleaving return the command (`exit 1`).
Replacing preview's strict reader with the generic reader let an unsupported
schema start the fake pool (`exit 1`). No real browser was launched; visual
browser coverage remains unknown.

## Observations

All destinations intentionally named in the experiments were synthetic
loopback hosts and ports; profiles were fresh and no user's interactive
browser was used. The Chrome binary was **Google Chrome for Testing
116.0.5845.96**, using the actual packaged development extension. The
historical fixture disabled background features and used a restrictive
resolver and a test-only proxy forwarding only the two loopback hostnames to
its own peer. That proxy was a *test harness*, not a production network route.

**Important isolation limitation:** the historical fixture at Git object
`06e0cc8c972a692be01f5df331e89ca4b0aa8b14` was later found insufficient for
OS network/IPC isolation. Landlock constrained TCP destination **port**, not
IP; the old seccomp filter did not comprehensively block compat ABI, SCTP, or
io_uring paths; AF_UNIX peers and inherited/passed descriptors were not
isolated. The tests were run before the fixture owner withdrew that fixture.
There is no evidence of a real external access, but neither these observations
nor the proxy flags prove an OS-level absence of external access. The
historical payload is retained in [`probe.py`](probe.py) with its browser
launcher **unconditionally disabled and no override**. Do not re-enable it:
reproduction needs a separately verified destination-IP **and** Unix/descriptor
isolation boundary. The old launcher also copied the parent process environment
apart from proxy variables; a fresh browser profile did not establish an
allowlisted child environment. No observation shows inherited credentials
being used, but their absence from that child was not proven. The fixture
owner's subsequent `30a80be64ca259eb3aa67de2ca12eec07574b8cf` replaces the
child environment with an allowlist and explicitly skips Chromium in the
absence of a verified network and IPC boundary. The separate tracked visual
case `tests/browser/test_browser_skip_domain_chromium.py` likewise skips before
packaging, starting its loopback server, or launching Chrome. Its existing
blocked-request and allowed-control assertions remain in place, but a skip is
not a real-browser pass. Restoring that coverage requires an independently
verified destination-IP and Unix/descriptor isolation authority; a browser
proxy, resolver flag, fresh profile, or environment variable alone is not one.

| Surface / phase | Observed result | Scope and limitation |
|---|---|---|
| Normal navigation 302, file-classification 302, and script subresource | With empty ban the three real queue/extension controls contacted the corresponding synthetic destination once each. With a nonempty ban the queue refused and destination counts were zero. | The zeroes result from **no command being delivered**, not selective per-hop browser interception. The older 06e0 control did not independently bind a typed refusal to a queue UUID or wait for every delayed resource. |
| Tab-scoped DNR: page `fetch`, XHR, iframe, script | For the specifically installed experimental tab rule, each target had zero wire requests; the page's fetch/XHR failed and the script raised an error. The blocked iframe fired `load`, so DOM completion alone is not proof of successful network access. | One Chrome 116 development-extension run; not a product implementation and not a browser-wide proof. |
| Extension service-worker fetch | Same tab rule: one synthetic target request; `webRequest` reported `tabId: -1`. | This includes the class of request used by the classifier, but the exact DNR demo called `fetch` directly in the extension worker; it did not claim an actual file transfer. |
| Page service worker and shared worker | Each sent one target request with `tabId: -1` despite the tab rule. A dedicated worker in this run inherited the tab ID and was blocked. | A worker can be shared or outlive the initiating page. These observations do not assert all workers always have the same tab identity. |
| Another tab | A second tab in the **same** isolated profile reached the synthetic destination once while the first tab's rule remained installed. | This is a tab-scoping control, **not** a test of two authenticated owners, separate profiles, or distinct persisted owner policies. |
| Existing `webRequest` permission | Chrome accepted registration of a listener requesting `blocking`, but its `{cancel:true}` was ignored and the target received one request. | Both shipped manifests have `webRequest` but not `webRequestBlocking`. Chrome documents blocking as restricted to policy-installed MV3 extensions; adding a broad permission is neither proposed nor authorized by this experiment. |
| CDP Fetch pause then detach | The target request reached `Fetch.requestPaused` at Request stage. Explicit `chrome.debugger.detach` then led to one synthetic document request. | Explicit debugger detach is **not** an extension crash test. Do not generalize this single Chrome build to every release, failure or requester lifecycle. |
| Cancel after queue claim | Empty-ban command began a held classification request. The host caller received `(None, 'Browser command cancelled')`; after releasing the synthetic first hop, the already-running extension followed a redirect once. | No ban was configured in this case. A host cancellation receipt does not prove the extension aborted. |
| Add ban after claim | A held, already-delivered command began with an empty ban. A same-process runtime override then added `never-contact.invalid`, which matched neither loopback endpoint. A fresh command was refused; the old command continued to the **allowed** synthetic endpoint once for classification and once for document navigation, returning `mainDocument.status == 200`. | This does not prove that a banned endpoint was contacted, nor a real Settings UI / cross-process update. It demonstrates that already-delivered work was not revoked by that in-process change. |
| Before claim and policy clearing | Unit tests verify a ban added after enqueue is rechecked at claim, wrong-owner polling cannot consume or settle the command, and removing the ban restores the legacy path. Earlier synthetic Chrome controls also exercised empty → deny → clear. | The precise real-browser barrier, current hard-isolation replay, true concurrent owners and extension-crash behavior remain unverified. |

The recorded DNR/Fetch/cancellation probe completed three diagnostic cases;
its scratch-location pytest run reported `3 passed, 3 deselected` and mark
registration warnings. The separately recorded existing three-case fixture
reported `3 passed` with an unknown-mark warning. Those are observations of
the above bounded setup, not current selectable-mode acceptance. The current
non-Chromium ladder is independently reproducible with:

```sh
PYTHONPATH=$PWD make test TESTS='tests/browser/test_browser_skip_domain_dispatch.py tests/browser/test_browser_fetch_outcome.py tests/browser/test_browser_main_document_status.py tests/browser/test_browser_bridge_relay.py tests/browser/test_browser_user_scope.py tests/browser/test_browser_file_transfer.py tests/browser/test_bridge_auth.py'
```

## Why the available mechanisms do not establish the requested invariant

* CDP [`Fetch` Request stage](https://raw.githubusercontent.com/ChromeDevTools/devtools-protocol/master/pdl/domains/Fetch.pdl)
  pauses matching requests handled by the configured session before sending;
  redirect hops still need separate decisions. That statement does not say the
  one tab session covers every target. Chrome's
  [`debugger` documentation](https://developer.chrome.com/docs/extensions/reference/api/debugger?hl=en)
  says flat child sessions start at Chrome 125 and `Target.setAutoAttach` is
  not recursive. The tested binary was Chrome 116. Existing service/shared
  workers and other target startup races remain unproved.
* Current Chromium's [`InterceptionJob::Detach`](https://raw.githubusercontent.com/chromium/chromium/main/content/browser/devtools/devtools_url_loader_interceptor.cc)
  calls `InnerContinueRequest` with empty modifications for a paused ordinary
  job. This is current source evidence consistent with the measured detach;
  it is not a guarantee for all Chrome releases or all crash scenarios.
  Reacting to detach after the fact is not an atomic network fence.
* Chrome's [`webRequest` reference](https://developer.chrome.com/docs/extensions/reference/api/webRequest?hl=en)
  states `webRequestBlocking` is required to register blocking handlers and,
  in MV3, is available only to policy-installed extensions. A registered
  observer is not proof that its cancellation is honored. The development
  manifest has DNR; the store manifest does not. Chrome's
  [DNR reference](https://developer.chrome.com/docs/extensions/reference/api/declarativeNetRequest)
  describes `tabIds` as session-rule scope and `TAB_ID_NONE` as requests not
  associated with a tab. Even a separately authorized DNR grant would not by
  itself bind `tabId: -1` traffic to a command/owner.
* WebSocket, WebTransport, out-of-process cross-origin frames, previously
  running workers, renderer/service-worker/extension process crashes, browser
  restore, policy-generation races, and complete DNS/preconnect behavior were
  **not** fully tested here. The tab experiment cannot be extrapolated to them.

## Minimum additional contract and verification before selective admission

A viable future design needs all of the following, not merely a new capability
name or a different client-side matcher:

1. A **browser-supported, before-wire fence** covering the initial classifier,
   every navigation/redirect and descendant network request, including
   service/shared workers and previously existing targets, with a documented
   fail-closed outcome if the controller, extension, target, or browser dies.
   Unknown/unattributable traffic must not be silently allowed. The available
   extension APIs and existing store permissions were not shown to provide it.
2. A trusted binding of each admitted request to the exact server-authorized
   command, owner, client, document/target lifecycle, and policy generation.
   Policy and canonical URL decisions must come from the existing host
   authority, not page/model data; every redirect must be resolved and checked
   against that authority. If a compiled snapshot is used, its equivalence on
   actual browser URLs and invalidation on policy updates need proof, including
   Unicode/IDNA, case, ports, encoded paths and wildcards. The deployment-wide
   operator list is not a newly invented per-owner setting.
3. A revocable, acknowledged cancellation/update protocol for work already
   delivered, or an explicitly documented weaker temporal contract. No claim
   of immediate in-flight revocation is justified by the current queue receipt.
   Cleanup must not close unrelated user tabs or rewrite their rules; preserve
   the existing owner/device, `mainDocument` and one-time FILE_EXPORT response
   identities. Old extensions lacking the proved capability must remain typed
   fail-closed when a ban exists, and must keep working when the ban is empty.
4. A separately verified destination-IP and Unix/descriptor-isolation boundary
   before executing synthetic Chrome fixtures again. Tests need positive
   controls with real command IDs and settlements, nonempty-ban allowed URL
   plus allowed redirect/subresources/preflight, every banned target at zero,
   two concurrently authorized owners without cross-effects, delayed-resource
   barriers, all target types, updates, cancellation, failure, reload/crash,
   browser restore and store-package behavior. A missing capability is
   `unknown`/unavailable, never a guessed success.

A server round trip per resource would have latency and load costs and would
need authenticated, non-secret URL handling; no latency measurements were made.
A separate authenticated browser context could alter cookie/session behavior,
consent and FILE_EXPORT semantics, and its isolation/permissions are not
established. A global `tabId: -1` rule or global proxy could affect unrelated
user traffic and is rejected, not silently substituted for per-command
isolation. If future work actually requires an additional browser permission or
an isolated browser authority, that is a separate explicit design and
permission decision, not a consequence established by these experiments.
