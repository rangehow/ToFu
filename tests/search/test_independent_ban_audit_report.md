# Independent offline URL-ban audit — pinned canonical main

## Scope and provenance

- Audit pin: `9d7687896917306446133ab0c0bfd5d6a3703351` (current `main` at the start of this audit), ancestor chain includes canonical target `2fbd63736cb4f9e3e3c9871be9ad14ce8aa26037` and normalized owner patch `75c4631f`. The shared `main` ref later advanced to `83331c4aef7f3bb55ab003e15bbacbe0122ea299` during the audit; that later canonical state is outside this checkpoint's verification.
- The isolated audit worktree was fast-forwarded once from `725f96af` to `9d768789`; it was deliberately not merged again after external canonical movement. The single matcher, settings and guarded-Requests files were read from the landed audit pin. No production source, concurrent checkout, credentials, production API, real blocked domain, DNS, socket or uncertain-sandbox Chrome probe was used.
- Evidence retained in checkpoint: `tests/search/test_independent_ban_audit_regression.py`, `tests/search/test_independent_ban_settings_partial_save.py`, committed `tests/browser/test_browser_skip_domain_dispatch.py` / `packages/tofu-search/tests/test_fetch_redirect_bans.py`, and this report. The regressions are intentionally *audit specifications*, not production fixes; their expected failures/defect assertions record pinned-main behavior.
- Owner backport status: coordinator acknowledged the reproduced trailing-slash misblock and the partial-save ban loss, and assigned owner-side fixes. **Those later fixes were not present or verified in this pin.**
- Checkpoint: `integration_checkpoint` saved `17361bbfccf2` at `refs/tofu/checkpoints/u1/project-worker-3530a11c-8489-5e9f-ae00-c2eb44869-1e371deaa0` with the shared checkout untouched.

## 1. Actual landed code and independent dynamic matrix

Read in full: `lib/search/url_blocklist.py` (single authority, 262 lines), `lib/search/search_settings.py`, `lib/search/saved_domain_lists.py`, `lib/search/url_access.py`, `lib/__init__.py`, `routes/config.py`, `lib/search/search_bridge.py`, `packages/tofu-search/tofu_search/fetch/utils.py` (especially `_SSRFGuardAdapter` at 106–123 and `_should_fetch` at 765–805), `packages/tofu-search/tofu_search/fetch/core.py` (original/final URL checks, prepared-request error handling), generated mirror `packages/tofu-search/tofu_search/generated_url_blocklist.py`, candidate/deepening consumers, browser queue/operator-ban and Playwright pool policy.

Focused test:

```sh
make test TESTS="tests/search/test_independent_ban_audit_regression.py"
```

Result: `Verification passed: 1 files executed ... tree 289fea7cdd9f`; the test deliberately asserts the exact pinned-main exception set rather than hiding defects. The separate `test_independent_ban_settings_partial_save.py` run passed with `tree 4874a7aa1377`; a combined run of both regressions, browser queue specs and offline redirect specs passed with `tree 78447e6e1c29` (`4 files executed`). Test design differs from the author's canonical suite: one fresh scratch settings file per case, real `search_settings.apply_updates`, real `lib.reload_config` semantics under a monkeypatched isolated data root, real `tofu_search.fetch.core.fetch_page_content`, and a controlled in-memory `requests_transport`. No DNS/socket and no real domains. Every case checks an empty-list BEFORE decision, a saved-rule AFTER decision, and a separately prepared Requests URL decision; settings file, effective readback and `lib.SKIP_DOMAINS` roundtrip are asserted.

Request/decision counts: 26 adversarial/legitimate raw cases (14 ban positives, 9 legitimate negatives, 3 indeterminate fail-closed); 26 before + 52 after/prepared = 78 `fetch_page_content` invocations; 3 cross-hop redirects = **81 real fetch-entry decisions**. Empty-policy controls admitted 26 in-memory transport requests. Under saved rules, all 14 ban positives and the 9 non-trailing-slash legitimate negatives produced the expected refusal/admission in both raw and prepared forms. The three indeterminate cases produced zero transport requests but surfaced a mapped `skip_domain` diagnostic rather than an `indeterminate...` reason; these are recorded as expected pinned-main projection evidence, not additional bypasses. The only reproduced contract defect was the trailing-slash negative (two phases). All 3 redirect cases made only the first hop and refused before the second prepared send. The regression's `report` JSON records `settingsRoundtrips=29` and `totalFetchInvocations=81`.

Classes covered: Unicode↔punycode both directions plus UTS46 fullwidth dot; omitted :80/:443 and a port-mismatch negative; zero-compressed IPv6 plus a distinct-address negative; encoded slash and repeated encoding; raw and encoded dot segments; WHATWG backslash path ambiguity; subdomain dot-boundary positives and suffix/left-edge negatives; path prefix, explicit trailing slash, `*`, `**`, one-star depth negative; query/fragment isolation and case-insensitive matching; invalid UTF-8, legacy decimal IPv4 and encoded NUL fail-closed; a nonmatching HTTP negative; and three relative/absolute cross-hop redirect targets. The three indeterminate cases were refused with **zero transport requests**; the product preflight projects them into the user-facing `skip_domain` diagnostic rather than exposing the internal indeterminate reason. That is proven behavior here; it does not prove how a particular remote server would interpret an escaped path. The raw-vs-prepared difference for the encoded-control URL is specifically preserved: Requests encodes a raw NUL as `%00` in the prepared URL, and the independent matrix checks both spellings.

Security/legitimate result on this pin: no genuine raw-or-prepared URL *bypass* was reproduced in the guarded Requests page fetch path. Three indeterminate spellings failed closed with zero transport requests, and the redirect guard stopped the second hop. This is a bounded result, not proof that no vulnerability exists in other transports or live server interpretation.

## 2. Reproduced defect: trailing-slash rule scope is widened

Minimal reproduction (already reported to coordinator; owner fix pending):

1. In an isolated scratch settings store, call `search_settings.apply_updates({'block_domain': 'audit.example.test/restricted/'})`; result `ok=true`, saved file and effective readback both preserve the trailing slash.
2. With an empty list, real `fetch_page_content('https://audit.example.test/restrictedness/data.json', max_chars=0)` reached the in-memory transport once and returned synthetic content.
3. After saving/reloading the rule, the same URL returned terminal `skip_domain` and the transport received zero requests. `https://audit.example.test/restricted/data.json` was correctly refused.
4. The independent regression records the same behavior for `prefix.example.test/private/` vs `/privateness/doc` in both raw and Requests-prepared forms.

Responsibility:

- `lib/search/url_blocklist.py:157` uses `.strip('/')`, removing an operator's trailing path separator; `_entry_parts` then forms `/' + path` and `:218–224` compares with `startswith`. `/restricted/` becomes `/restricted`, so `/restrictedness` is wrongly matched.
- `same_blocklist_entry` (`lib/search/url_blocklist.py:188–201`) also treats trailing-slash and no-trailing-slash entries as equal, which can make an explicit unblock remove a different rule. It is used by `lib/search/search_settings.py:135–140`.
- Contract: `docs/contracts/TOOL_EXECUTION_POLICY.md:30–32` says host+path is a URL-prefix rule, and `:55–57` says Settings must preserve operator spelling/scope.
- Scope: all consumers of the shared matcher (fetch, listings, deepening, tool hooks); generated mirror is byte-equivalent in the body (245 lines after `import ipaddress` in both files). This is a proven **legitimate-rule overblock**, not a proven external-source bypass or observed production incident.

## 3. Additional reproduced Settings write-path finding

Offline Quart application context with a scratch `server_config.json`, no network/socket; reproducible via `make test TESTS="tests/search/test_independent_ban_settings_partial_save.py":

1. Persist `search.skip_domains = ['good.example.test/private']`, schema 2; `read_effective` and `blocked_url_message('https://good.example.test/private/doc')` affirmatively refuse.
2. Call the real `routes.config.apply_server_config({'search': {'gateway': {'enabled': False}}})` with unrelated reload side effects isolated. HTTP status 200.
3. The rewritten `search` section contains only the gateway (plus its normalized fields); `skip_domains` is gone. A fresh reader of that section sets `SKIP_DOMAINS` to empty and `blocked_url_message` returns `None`.

Responsibility: `routes/config.py:742–761` rebuilds `existing['search']` from only `skip_domains` and `gateway` keys present in the payload, restores prior gateway and fetch-quality skips, but does not preserve an omitted operator-ban list. `lib/search/saved_domain_lists.py:44–53` reads a non-list as empty. `routes/config.py:203–208` GET is a disk projection and may therefore look correct after a write that lost a rule. This makes a legitimate ban cease to apply after an unrelated partial Settings save; it is not evidence of a live incident. Minimal fix belongs to the Settings authority: distinguish omitted (preserve), `[]` (clear) and malformed (reject), and validate list entries at that boundary. Agent `update_search_settings` does validate (`lib/search/search_settings.py:103–112`).

## 4. Ban scope, browser nonempty-ban side effect, and hot reload boundary

Proven/read scope on the pin:

- HTTP text fetch: `fetch/core.py:229–231` checks the original; `_SSRFGuardAdapter.send` in `fetch/utils.py:106–123` checks each prepared Requests hop; `fetch/core.py:426–429,464–465,485–486,538–539` treats bans as terminal and rechecks custom-transport final URL. Byte fetch checks original and final at `:722,737`. Search rows filter in `search/candidates.py:55–63`; one-hop deepening in `search/deepen.py:121–138`.
- Tool pre-hook: `lib/search/url_access.py:20–22,45–49,79–87` covers literal absolute HTTP(S) URLs in named arguments for `run_command`, browser navigation/read/preview/research, `fetch_url` and `browser_download_url_to_server`. Its regex stops at `;`, `,` and `]`; it is not a network sandbox, does not cover dynamic URL assembly, and the extracted-token mismatch (legal semicolon path can evade the hook; half-parsed IPv6 can produce an indeterminate refusal) is a static/reviewer finding, not an end-to-end network observation here.
- Browser extension queue: `lib/browser/queue/_operator_ban.py:14–22,33–65` allows a passive read/cleanup whitelist and otherwise refuses **all** commands when any nonempty persisted operator list exists or policy cannot be read. `lib/browser/queue/_dispatch.py:68–74,190–211` checks before enqueue and again before delivery. Existing focused specs `tests/browser/test_browser_skip_domain_dispatch.py` prove cross-owner, schema-1, malformed-store, runtime-override and post-enqueue recheck behavior. Playwright's built-in fetch/auth renderers analogously refuse nonempty call-bound bans at `packages/tofu-search/tofu_search/fetch/playwright_pool.py:172–178,299–307`.
- Conservative refusal side effect: with any nonempty ban, even an unrelated/allowed browser URL loses navigation, fetch, download, click, JS, screenshot and unknown commands. Read-only whitelist commands remain, but higher-level reads may depend on refused `execute_js`, so "all reads available" is not proven. A literal inert `*` also makes the nonempty set trigger this availability refusal even though the matcher ignores it; that is a conservative usability cost, not a proven URL match. Direct HTTP remains governed by its per-hop matcher; the refusal does not prove that already-delivered extension commands, unrelated user tabs or background workers are canceled.
- Static coverage gaps forwarded for owner replication, not claimed as dynamic bypasses: server `browser_preview_page`/`page_preview` custom Playwright task; search vertical/engine ordinary `NetworkAdapter` paths; project-dispatch pre-hook skip; and rewrite-before-cache check (see project messages to coordinator). These require their owning entry points and real transports to verify.

Hot reload:

- `lib/__init__.py:220–224,260–301` reloads process-local `SKIP_DOMAINS` and pushes to tofu-search only when its bridge is already resident; `search_bridge.py:898–901,975–987` copies the host snapshot; `routes/config.py:890–894,912–920` reloads only the process executing Save. The browser queue is a deliberate exception that re-reads disk at `_operator_ban.py:33–56`.
- Proven here: single-process scratch settings→reload→effective readback and per-call `SearchConfig(bind_call_config)` decisions with two concurrent isolated owners. The author's `tests/search/test_operator_ban_roundtrip.py:14–50` also stubs reload in one process; it does not prove cross-process adoption. `lib/__init__.py:296–304` swallows a bridge-sync exception, so a successful host reload is not proof that a resident package config was refreshed.
- Not verified: API-process Save propagating to separately running execution host/shards for a subsequent new call, synchronous failure visibility, installed wheel identity, restart state, or any live production process. Call-bound config is explicitly a snapshot; a settings change does not retroactively revoke an already-running call. To verify cross-process hot reload one would need two owned processes sharing an isolated config root, explicit reload sequencing, decision/readback from each process's real tool boundary, and failure injection in bridge sync.

## 5. Reproducibility checkpoint and limits

```sh
# From this isolated worktree, pinned main 9d768789:
make test TESTS="tests/search/test_independent_ban_audit_regression.py"
make test TESTS="tests/search/test_independent_ban_settings_partial_save.py"
# Existing browser queue + redirected-Requests evidence (no Chrome probe, no forbidden real host):
make test TESTS="tests/browser/test_browser_skip_domain_dispatch.py packages/tofu-search/tests/test_fetch_redirect_bans.py"
```

The independent matrix writes a bounded JSON report to the pytest `tmp_path`; both test sources and this report remain in checkpoint. No full test suite, production build, running-process reload, real browser, live URL or credential was exercised. Avoid generalizing the bounded dynamic results to all search/browser/network surfaces; avoid describing any finding as an online incident. The owner's later canonical fix must be re-audited from its own landed pin.
