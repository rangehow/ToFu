# Registered browser task-kind policy guard (2026-11-27)

Base canonical: `40c81eb49fb18ce5bded45e1ea69fec65a4fc116`.

## Problem

`PlaywrightPool` admitted custom `register_task_kind` and
`register_async_task_kind` handlers without applying the deployment
`search.skip_domains` policy. A synthetic probe showed built-in `fetch` raising
`PlaywrightPolicyRefusal` under a nonempty ban while a custom kind reached the
fake runtime. The only production custom registration found is
`lib/browser/preview.py::_register_once` (`page_preview`); its host call sites
checked policy, but the pool entrance had no default protection for other host
registrations.

## Decision

The pool now owns a default-deny custom-kind admission boundary:

- `register_task_kind(..., *, policy_guard=None)` and
  `register_async_task_kind(..., *, policy_guard=None)` accept an optional
  synchronous `policy_guard(payload)`.
- `_submit_payload` runs the guard, when present, before `_get_runtime()`.
  A false result or a guard exception raises `PlaywrightPolicyRefusal`
  (`browser_policy_unenforceable`) without acquiring a browser.
- An unguarded custom kind consults the deployment/call-bound policy through
  `_check_render_policy` and refuses when nonempty. Built-in kinds retain their
  existing handling (`pdf_render` remains self-contained and network-aborting).
- The production preview registers `_preview_pool_policy_guard`, which reuses
  `_preview_policy_problem(payload, capture_local=False)`. It admits the
  already-pinned passive local document under a ban and refuses URL/active
  payloads. This preserves the verified local preview exception.
- `preview._register_once` checks whether the installed pool accepts
  `policy_guard`; older pools fall back to the legacy call and keep the host
  pre/readiness/post checks rather than failing the feature.

A guard is a code-level host declaration, not a new user permission. A host
that deliberately supplies a false guard can still lie; the pool cannot prove
arbitrary handler code. Unguarded handlers are now fail-closed under a ban,
which is the conservative default requested here. A stronger design would
require a verified capability/token or a pool-owned renderer for the offline
path; it is not implemented.

## Verification

All tests ran with a fresh scratch directory, `env -i`, and a pre-import
`sitecustomize` guard that refuses socket connect/bind/sendto/DNS, real config
canaries, and Chrome/installer subprocesses. No real browser or external
network was used.

```sh
env -i HOME="$S/home" TMPDIR="$S/tmp" XDG_CACHE_HOME="$S/xdg-cache" \
  XDG_CONFIG_HOME="$S/xdg-config" XDG_DATA_HOME="$S/xdg-data" \
  TOFU_DATA_DIR="$S/data" TOFU_PROJECT_PATH="$S/project" TOFU_SCRATCH="$S" \
  PYTHONPATH="$S/guard:$PWD" PYTHONDONTWRITEBYTECODE=1 PATH="$PATH" \
  ./.venv/bin/python3 -m pytest -q -p no:cacheprovider -m 'not visual' \
  packages/tofu-search/tests/test_playwright_pool.py \
  tests/browser/test_browser_page_preview.py \
  tests/browser/test_preview_task_cancellation.py \
  tests/browser/test_preview_stop_publication.py \
  tests/browser/test_preview_stop_inflight.py \
  tests/browser/test_browser_policy_request_selection.py \
  tests/browser/test_browser_skip_domain_dispatch.py \
  tests/browser/test_browser_skip_domains_chromium.py
```

Recorded: **200 passed, 3 deselected, exit 0** (5.07 s). The guard recorded one
blocked `bind` from urllib3's import-time `_has_ipv6("::1")` probe; no connect,
DNS, browser, or installer was observed. The 3 deselected tests are the
real-browser visual specs.

New synthetic controls:

- unguarded custom kind with a nonempty policy: typed refusal, `_get_runtime`
  never called;
- custom guard false: typed refusal, guard received the exact payload;
- custom guard true: reaches only the in-memory fake runtime;
- registration idempotency includes the guard identity;
- preview pool guard: pinned passive local bytes allowed under a ban, URL
  refused, empty policy allowed;
- production registration wiring passes `_preview_pool_policy_guard`;
- older pool without the keyword falls back to legacy registration.

## Remaining unknowns

- No real Chromium was launched; redirects, subresources, service workers,
  WebSockets, UDP/WebRTC, extension file classification and browser crashes
  remain **unknown**. `bwrap`/`unshare` network isolation is unavailable
  (EPERM).
- A malicious or incorrect guard supplied by host code can still admit traffic;
  the guard contract is only as strong as the host implementation.
- The pool sees this process's current policy mirror. Cross-process Settings
  writes still have no shared config generation/lock; a write after the
  admission read is ordered after that call's decision.
- A Stop after a call is claimed cannot retract an already-started external
  action; this is unchanged.
