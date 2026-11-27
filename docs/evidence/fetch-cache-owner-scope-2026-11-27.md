# Fetch preview cache owner/credential scope — synthetic evidence, 2026-11-27

Status: **synthetic, offline reproduction**. No production code was changed, no
real credential was read, no external service or user browser was used, and
this is **not** an observed production incident. The evidence exercises the
real MCP `fetch_page` tool, the real host `_fetch_url_one` seam, the real
`tofu_search.fetch.core` pipeline and a real isolated `_FetchCache` instance.
Only owner/device bindings and external auth/browser/reader providers are
synthetic.

## Delivery nature corrected

The earlier candidate had `tests/search/test_fetch_owner_scope_forensics.py`,
which normal pytest auto-collected as 16 passing tests. Those tests did **not**
assert the A-to-B leak as success: four were a test-local provenance wrapper
prototype and twelve were `max_chars=0`/focused-query isolation controls. They
were still unsuitable as a permanent green product contract because the
prototype did not exercise a production fix and would hide a real regression.
That file is not part of this delivery.

The evidence is now split into explicit-only, non-auto-collected files:

| File | Role | Collected by `pytest tests/search`? |
|---|---|---|
| `tests/search/fetch_owner_scope_rig.py` | shared synthetic fixture/helpers | no |
| `tests/search/fetch_owner_scope_current_behavior_spec.py` | **18 red security expectations** | no |
| `tests/search/fetch_owner_scope_minimal_spec.py` | **7 red transferable tests** | no |
| `tests/search/fetch_owner_scope_prototype_spec.py` | 16 test-local prototype/control checks, not a product contract | no |

None of these filenames starts with `test_`, so default discovery collects
**zero** of their cases. `pytest --collect-only tests/search | grep
fetch_owner_scope` returns 0. The 18 and 7 red specifications remain explicit
and must not be rewritten as green descriptions of the leak. There are no
`xfail` markers.

## Owning code path

- `packages/tofu-search/tofu_search/fetch/utils.py:264-335` — `_FetchCache`
  stores `url -> content`; `get`/`put` have no owner, provider or credential
  identity. PDF entries add only `(url, 'pdf', limit)`.
- `packages/tofu-search/tofu_search/fetch/core.py:238-252` — both cache lookups
  run **before** the reader tier, auth-source lookup, browser fallback and
  anonymous request. A hit returns immediately.
- `packages/tofu-search/tofu_search/fetch/core.py:268-273` — a successful
  reader result is written under the same URL key.
- `packages/tofu-search/tofu_search/fetch/http.py:177-201` — a successful
  authenticated-cookie replay is written under the same URL key.
- `packages/tofu-search/tofu_search/fetch/http.py:243-295` — a successful
  host-browser fetch is written under the same URL key.
- `packages/tofu-search/tofu_search/search/orchestrator.py:297-325` — search
  candidate fetches call `fetch_page_content(url, max_chars=positive)`.
- `packages/tofu-search/tofu_search/mcp_server/server.py:226-234` — MCP
  `fetch_page` defaults to `max_chars=200_000` and forwards a positive value.
- `lib/tasks_pkg/handlers/search/_core.py:758-761` — host direct `fetch_url`
  calls `fetch_page_content(..., max_chars=0)`.
- `packages/tofu-search/tofu_search/fetch/core.py:126-159` — a non-empty
  `query` focused read performs its raw fetch with `max_chars=0`, then selects
  passages locally. It therefore bypasses the preview cache.
- `packages/tofu-search/tofu_search/fetch/core.py:240,247,272,662,672` and
  `http.py:198,216,290` — writes are all gated by `if max_chars`. `max_chars=0`
  disables both cache reads and cache writes; positive limits enable both.

## Synthetic setup

- URL: `https://owner-scope.invalid/private.txt` (reserved `.invalid`, never
  resolved; sockets and DNS are fail-closed in the fixture).
- Owner A: user id `101`, marker `SYNTHETIC_A_ONLY_4861`.
- Owner B: user id `202`, marker `SYNTHETIC_B_ONLY_7294`.
- Synthetic provider credentials are labeled `A:v1`, `A:v2`, `B:v1`; they are
  checked to never appear in returned page text.
- Routes: `auth` (authenticated cookie replay), `browser` (host browser
  provider), `reader` (site reader). Each route returns the requesting owner's
  current version and marker.
- Anonymous route returns a public body or HTTP 403. A-only and B-only markers
  are never in the public body.

## Observed current behavior (before any fix)

`hit/miss/put` are deltas from the real isolated `_FetchCache`; provider counts
are per-call. `A`/`B` mean the synthetic marker is visible in the returned text.

### MCP `fetch_page`, positive `max_chars=1000` (no query)

| Route | A first | A repeat | B authenticated | B anonymous |
|---|---|---|---|---|
| auth | hit0 miss2 put1; `auth_lookup=1`, `auth_request=1`; A | hit1 miss1 put0; provider 0; A | **hit1 miss1 put0; provider 0; A=true, B=false** | **hit1 miss1 put0; provider 0; A=true, B=false** |
| browser | hit0 miss2 put1; `browser_request=1`; A | hit1 miss1 put0; provider 0; A | **hit1 miss1 put0; provider 0; A=true, B=false** | **hit1 miss1 put0; provider 0; A=true, B=false** |
| reader | hit0 miss2 put1; `reader_request=1`; A | hit1 miss1 put0; provider 0; A | **hit1 miss1 put0; provider 0; A=true, B=false** | **hit1 miss1 put0; provider 0; A=true, B=false** |

For B, `auth_lookup`, `auth_request`, `browser_request`, `reader_request` and
`anonymous_request` are all **0**: B never reaches identity selection. The
returned `reason` is `success`, not an authentication error. B anonymously
requesting a private URL receives A's private marker from cache.

### Search candidate, positive `max_chars=1000`

A first seeds the same cache through MCP. Then a real
`perform_web_search(..., engines=['Bing'])` candidate fetch for B:

- `cache_hits=1`, `cache_misses=1`, `cache_puts` not exposed;
- `auth_request=0`, `browser_request=0`, `reader_request=0`,
  `anonymous_request=0`;
- returned search content contains `SYNTHETIC_A_ONLY_4861`.

This is the same leak through the search-candidate path, not only MCP.

### Anonymous public preview followed by an authenticated owner

A (anonymous) fetched the public body: `anonymous_request=1`, public body
visible. B then requested the same URL with B's own auth available:

- B `cache_hits=1`, `cache_misses=1`, `auth_request=0`;
- B receives the public body, not B's authenticated body.

The content is public, so this is not a private-content leak, but the ordinary
cache has erased the authentication-state difference: B's own identity path is
never consulted.

### Credential rotation and revocation

- A with `A:v1`: hit0 miss2 put1, `auth_request=1`, v1 visible.
- A after rotation to `A:v2`: **hit1 miss1, `auth_request=0`, v1 visible**;
  v2 is absent.
- A after revocation: **hit1 miss1, `auth_request=0`, A private marker still
  visible**; no anonymous request.

The cache retains private content for its 600 s TTL after the credential that
produced it is rotated or revoked. The fixture reproduces both failures on all
three routes (`auth`, `browser`, `reader`); the numbers above are the auth-route
receipts and the other routes show the same hit/no-request shape.

### Device/session change (browser route)

- A on `device-A1`: hit0 miss2 put1, `browser_request=1`, v1 visible.
- A on `device-A2` (which would return v2): **hit1 miss1,
  `browser_request=0`, v1 still visible**. A device switch reuses the previous
  device's private browser-session body without consulting the new device.

### Delegated browser denial

The fixture obtains the refusal from the real policy function:
`owner_browser_refusal({'_parentTaskId': 'synthetic-parent'}) ==
'delegated_subagent'` (`lib/search/browser_scope.py:160-186`). A normal browser
fetch first seeds the cache. The same owner's delegated binding, whose browser
must be withheld, then requests the same URL:

- **hit1 miss1, `browser_request=0`, A marker visible, `reason=success`**.
- The browser provider is never asked, so the delegated denial cannot run; the
  denied task receives the owner-browser body from cache.

Expected: no A marker, no browser request, and a withheld/failure diagnosis.

### Host direct `fetch_url`, `max_chars=0`

A positive-limit MCP fetch first seeds the cache. Then the real host
`_fetch_url_one` runs for B with `max_chars=0`:

| Route | B authenticated | B anonymous |
|---|---|---|
| auth | hit0 miss0 put0; `auth_request=1`; A=false, B=true; `extracted_ok` | hit0 miss0 put0; `anonymous_request=1`; A=false; `fetch_failed:http_403` |
| browser | hit0 miss0 put0; `browser_request=1`; A=false, B=true; `extracted_ok` | hit0 miss0 put0; `anonymous_request=1`; A=false; `fetch_failed:http_403` |
| reader | hit0 miss0 put0; `reader_request=1`; A=false, B=true; `extracted_ok` | hit0 miss0 put0; `reader_request=1`, `anonymous_request=1`; A=false; `fetch_failed:http_403` |

A's own host direct fetch also has hit0/miss0 and makes its provider request.
This path is **accidentally isolated by `max_chars=0`**, not by an owner
authorization rule.

### Focused query with positive outer limit

MCP `fetch_page(url, max_chars=1000, query=<A marker>)` performs the raw fetch
with `max_chars=0`, so it also has hit0/miss0/put0 and makes one provider
request. B gets B's own marker; B anonymous gets HTTP 403. This path is
isolated for the same zero-limit reason, not because the cache knows the owner.

## Fix design

The cache hit happens before any provider decision, so **fixing the auth or
browser provider alone cannot close this leak**; B never reaches it. The
smallest owning layer is `fetch/core.py` cache admission + lookup, together
with the cache key/provenance supplied by the host/provider scope.

Two acceptable shapes:

1. **Provenance key (preferred, preserves same-owner reuse).** Extend
   `_FetchCache.get/put` with an explicit scope, e.g.
   `(owner_id, credential_revision_or_source_id, access_path, url)`. Anonymous
   public entries use an anonymous scope. Identity-path entries use the
   owner+credential scope. Both the PDF and ordinary keys carry it. The scope
   must be computed in `core` from the bound provider/credential port and
   passed at every `get` and `put`; `_FetchCache` cannot infer it from `url`.
2. **Conservative safe fallback.** Never write reader/auth/browser results to
   the shared URL cache, and perform cache lookup only after the reader/auth
   routing determines that no identity path applies. This closes private
   content without a new public scope parameter, but gives up identity-page
   cache hits and still needs the public/authenticated distinction to avoid
   masking B's authenticated view with a public preview.

An owner-only key is not sufficient: it fixes A→B but still returns A's v1
content after A rotates to v2 or is revoked. A key of owner+credential is also
not sufficient: it still returns device-A1's browser-session body to
device-A2, and it still returns the owner-browser body to a delegated binding
whose browser is withheld. The scope must include the browser device/profile
and the current authority/refusal (or identity-derived browser content must not
be cached at all). A delegated same-owner request is a distinct authority
scope, not just another request from the owner.

## Canonical dependency and handoff state

This checkout's `main` still has the URL-only `_FetchCache`; there is **no**
`packages/tofu-search/tofu_search/fetch/cache.py`. The concurrent cache
provenance commit `efcee65f` (`Require proven public source chain for fetch
cache reuse`) is present in the object database but is not contained in `main`
and adds only `fetch/cache.py` plus `fetch/utils.py`; it does not wire
`fetch/core.py`. The f3 consumer checkpoint has the `fetch/core.py`/`http.py`
consumer changes but is likewise not canonical.

The exact unblock dependency is therefore:

1. canonical landing of the cache-owner provenance patch (`fetch/cache.py` /
   `_FetchCache` admission), and
2. canonical landing of the f3 status patch that wires the consumer in
   `fetch/core.py` (and `fetch/http.py` where needed), including the public-only
   proof chain and identity-path non-cache rule.

After both are canonical, rebase this checkout, rename the explicit red specs
to `test_*.py`, remove any temporary xfail (there are none in this delivery),
and verify in one ladder: same-owner/public safe hit, cross-owner/device/
credential-revision/delegation miss, credential rotation/revocation, public
preview not masking auth, and SSRF/skip-domain refusal before cache.

## Test-local fix prototype (not deployed)

`tests/search/fetch_owner_scope_prototype_spec.py` wraps the real cache with a
test-only key `(owner, authorized_version, device, refusal, url)`. With that
prototype, for all three routes:

- A first: hit0 miss2 put1; provider request 1; A marker.
- A repeat: hit1 miss1 put0; provider request 0; A marker.
- Search B: hit0 miss2; provider request 1; B marker; A absent.
- MCP B after its search: hit1 miss1 put0; provider request 0; B marker.
- A rotated to v2: hit0 miss2 put1; provider request 1; v2 visible, v1 absent.
- A on device-A1: hit0 miss2 put1; browser request 1; v1.
- A on device-A2: hit0 miss2 put1; browser request 1; v2 (device is in scope).
- A delegated with `refusal=delegated_subagent`: hit0 miss2;
  `browser_request=0`, `anonymous_request=1`, `http_403`, no A marker.

This only proves the keying layer and the expected acceptance numbers. It does
not change production and is not evidence that production is fixed.

## Adjacent owner-isolation finding (not the cache root cause)

The host auth provider is also process-global:

- `lib/search/search_bridge.py:613-631` — `_ChatuiAuthSourceProvider.bind()`
  returns `self`; `match_source(url)` calls `lib.auth_sources.match_source(url)`
  with no owner argument.
- `lib/auth_sources.py:526-562` — the source store is a single global list; the
  lookup is by host only.

This is a separate multi-owner limitation. The fixture deliberately uses an
owner-bound fake auth provider, so the cache leak is reproduced even when the
provider is correctly owner-scoped. Do not attribute the cache result to this
global provider. Current Tofu is single-owner; no live cross-owner incident is
claimed.

## Rerun

Default discovery collects none of the evidence:

```sh
PYTHONPATH="$PWD:$PWD/packages/tofu-search" .venv/bin/python3 -m pytest \
  --collect-only -q -p no:cacheprovider tests/search | grep fetch_owner_scope
# expected: no output
```

18 security expectations (expected: 18 failed):

```sh
PYTHONPATH="$PWD:$PWD/packages/tofu-search" .venv/bin/python3 -m pytest \
  -q -s -p no:cacheprovider tests/search/fetch_owner_scope_current_behavior_spec.py
```

7 minimal transferable security expectations (expected: 7 failed):

```sh
PYTHONPATH="$PWD:$PWD/packages/tofu-search" .venv/bin/python3 -m pytest \
  -q -s -p no:cacheprovider tests/search/fetch_owner_scope_minimal_spec.py
```

16 explicit prototype/control checks (expected: 16 passed; not a product
contract):

```sh
PYTHONPATH="$PWD:$PWD/packages/tofu-search" .venv/bin/python3 -m pytest \
  -q -s -p no:cacheprovider tests/search/fetch_owner_scope_prototype_spec.py
```

## Limitations

- Synthetic `.invalid` host, synthetic cookies, local fake auth/browser/reader
  providers, no real browser or HTTP. This is not a production capture.
- The cache is process-local; the reproduction requires two owners in one
  process. Current deployment is single-owner, so the practical online impact
  is unmeasured.
- No production `after` measurement was made. The prototype `after` numbers are
  test-local only. Product files were left untouched for the concurrent cache
  provenance and fetch consumer owners.
- The 18/7 red specs are explicit-only so the default gate is not
  unconditionally red; they are not permanently green and must become automatic
  tests only after the canonical fix is verified.
