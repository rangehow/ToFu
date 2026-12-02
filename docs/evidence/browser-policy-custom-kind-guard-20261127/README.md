# Operator-ban coverage: registered pool kinds, scrape and API readers

Base canonical: `f8329b4b` (worktree HEAD before this work). Fix commits in
this worktree: `6728c5ec` (pool registered-kind admission), `395f6be2` (async
guard test), `647d7c0a` (scrape + API-reader HTTP + contract). Re-verified
2026-12-01.

## Problem

Three request paths could start after the existing per-URL checks:

- `PlaywrightPool.register_task_kind` / `register_async_task_kind` admitted a
  custom browser task without applying `search.skip_domains`. Built-in
  `fetch`, `auth_fetch` and `auth_search` refused under a nonempty policy, but
  a host-registered kind reached the shared browser. The production
  `page_preview` caller checked policy itself, but the pool entrance had no
  default protection for another registration.
- `_ChatuiBrowserProvider.scrape` (XHS browser-first search) opened a tab
  without the `_blocked_url` pre-check used by its sibling fetch methods. The
  extension queue still refused every non-passive command when a *persisted*
  operator ban existed, but a call-bound-only policy could start the tab.
- `tofu_search.http_client` (API readers and search verticals) used an
  unguarded `NetworkSession`. Its target host can differ from the URL the
  model supplied (for example a metadata API behind a DOI URL), so neither the
  original-URL check nor the fetch adapter covered it, including redirects.

## Decision

- The pool now owns a default-deny custom-kind admission boundary.
  `register_task_kind(..., *, policy_guard=None)` and
  `register_async_task_kind(..., *, policy_guard=None)` accept an optional
  synchronous `policy_guard(payload)` that runs before `_get_runtime()`.
  False or an exception raises `PlaywrightPolicyRefusal`
  (`browser_policy_unenforceable`). An unguarded custom kind consults the
  call-bound + deployment policy and refuses when nonempty. `pdf_render`
  remains the self-contained, network-aborting built-in.
- `lib/browser/preview.py` registers `_preview_pool_policy_guard`, reusing
  `_preview_policy_problem(payload, capture_local=False)`. The already-pinned
  passive local document remains allowed under a ban; URL/active previews are
  refused before browser acquisition. Older pools without the keyword keep the
  host pre/readiness/post checks.
- `scrape` applies `_blocked_url` to the requested URL before any command and
  to the final tab URL reported by `list_tabs`, then closes the tab.
- `http_client` applies `current_blocked_url` before building a request and in
  a per-hop adapter, so every redirect target is checked before transport.
  `_search_http2_get` checks before creating its HTTPX client.
- `docs/contracts/TOOL_EXECUTION_POLICY.md` records the registered-kind rule.

A guard is a code-level host declaration, not a new user permission. The pool
cannot prove arbitrary handler code follows it; an unguarded kind is
fail-closed under a ban.

## Verification

Every command used a fresh scratch directory, `env -i`, scratch
`HOME`/`TMPDIR`/XDG/`TOFU_DATA_DIR`, and synthetic `server_config.json`.
Those tests that use a server bind loopback only; no real browser, external
site, credentials, or production logs were used. The package conftest rejects
unmocked HTTPX requests; HTTP tests use the package's fake transport port.

Acceptance matrix (direct, redirect, normalization, cache, anonymous, queue,
preview, scrape, API reader):

```sh
env -i HOME="$S/home" TMPDIR="$S/tmp" XDG_CACHE_HOME="$S/xdg-cache" \
  XDG_CONFIG_HOME="$S/xdg-config" XDG_DATA_HOME="$S/xdg-data" \
  TOFU_DATA_DIR="$S/data" TOFU_PROJECT_PATH="$S/project" \
  PYTHONPATH="$PWD/packages/tofu-search:$PWD" PYTHONDONTWRITEBYTECODE=1 \
  PATH="/usr/local/bin:/usr/bin:/bin" \
  ./.venv/bin/python3 -m pytest -q -p no:cacheprovider \
  packages/tofu-search/tests/test_fetch_redirect_bans.py \
  packages/tofu-search/tests/test_http_client_ban.py \
  packages/tofu-search/tests/test_playwright_blocklist_boundary.py \
  packages/tofu-search/tests/test_playwright_pool.py \
  packages/tofu-search/tests/test_url_blocklist_canonical.py \
  packages/tofu-search/tests/test_url_blocklist_trailing_slash.py \
  packages/tofu-search/tests/test_fetch_cache_provenance.py \
  packages/tofu-search/tests/test_fetch_redirect_bans.py \
  tests/search/test_skip_domains_browser_vectors.py \
  tests/browser/test_browser_page_preview.py \
  tests/browser/test_browser_policy_request_selection.py \
  tests/browser/test_browser_skip_domain_dispatch.py \
  tests/browser/test_browser_scrape_provider.py
```

Recorded: **251 passed, exit 0** for the selected acceptance nodes; the broad
neighboring set recorded **620 passed, 14 skipped, exit 0** (7.61 s). The full
`packages/tofu-search/tests` suite exited 0. The 5 new pool tests fail
(exit 1) when run against the pre-fix `6728c5ec^` package copy, proving they
are not vacuous.

Skipped (unknown, not pass):

- 11 `test_playwright_blocklist_boundary.py` cases: opt-in real Playwright
  runtime (`TOFU_SEARCH_TEST_BROWSER=1` not set).
- 3 `test_browser_skip_domains_chromium.py` cases: navigation redirect, file
  classification redirect and page subresource; the fixture refuses to launch
  Chromium without externally verified OS network + IPC isolation.
- 1 `test_browser_skip_domain_chromium.py` case: same isolation refusal.

## Remaining unknowns

- No real Chromium was launched. Real redirects, iframes, scripts, XHR,
  service workers, shared workers, WebSockets, UDP/WebRTC, extension file
  classification and browser crashes remain unknown. The existing design
  refuses the whole browser operation on a persisted ban instead of claiming
  selective interception.
- A call-bound-only ban on the extension path is checked on the requested URL
  and, for `scrape`/`fetch_*`, on the final URL; a redirect target may already
  have been contacted. Persisted Settings bans refuse every browser command
  before delivery, so this residual requires a policy that exists only in the
  call binding.
- Read-only extension commands (`read_tab`, `page_state`, `page_snapshot`,
  `get_cookies`, history/bookmarks) remain available by contract. They cannot
  start a request, but they can surface a tab that was opened before a ban.
- Cross-process Settings writes still lack a shared config generation/lock; a
  write after the admission read is ordered after that decision. A Stop after
  a call is claimed cannot retract an already-started action.
