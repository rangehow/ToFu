# Fixed cache candidate `829e3ed0` — independent audit

Status: **read-only synthetic audit of a fixed, unmerged candidate**. The
candidate tree was exported from Git; no production file, private conversation,
real credential, browser, DNS or external service was used. This report does
not accept or merge the candidate; the owner decides that.

## Fixed identity

```text
commit 829e3ed0d0589716b8443d4c3cf8efa7ec1fce82
tree   94a2f2c681df7b47af96b6a5120b1d92c71dc3fa
```

Key blobs:

```text
100644 blob ae7defe3ef78abab2ceeb44952e8d97e2e2ad9ac  packages/tofu-search/tofu_search/fetch/cache.py
100644 blob e8dc50a339fcccfb2be96bd15382a8a339a92db2  packages/tofu-search/tofu_search/fetch/core.py
100644 blob 8f90c5d8bc681683049b016c8e19b61a4288f04b  packages/tofu-search/tofu_search/fetch/http.py
100644 blob 259e106abf3233248c6556c4eea108bbc83400f2  packages/tofu-search/tofu_search/fetch/utils.py
100644 blob 19da098051e36c922f961d27795cdd9968f87262  tests/search/test_fetch_owner_scope.py
100644 blob b3583337b140c181a0842e3806aefb6a36dde9d5  tests/search/test_fetch_owner_scope_minimal.py
100644 blob 751f7ea9a9e2aa5c1d6d8efbaebcc9e67e9bc440  tests/search/fetch_owner_scope_rig.py
```

The candidate is not in `main`; it was checked out only as an export under the
task scratch directory.

## Candidate design observed

- `fetch/cache.py` admits a shared entry only from a guarded anonymous HTTP
  `Requests` response with a complete observed send/redirect history.
- A shared entry requires final `Cache-Control: public` (the bare `public`
  directive, not only `max-age`), no `private`/`no-store`/`no-cache`, no
  `Set-Cookie`, no `Vary`, coherent history/headers and a content digest bound
  by the capture.
- Any URL query is **not** reused; the request still runs normally.
- Reader, auth replay and browser/credential content are not admitted as
  shared entries.
- `fetch/core.py` checks reader/auth presence before the public cache lookup;
  a public preview cannot mask a matching identity path.
- `utils._SSRFGuardAdapter.send` checks the canonical ban matcher on every
  redirect hop and runs cache send capture around the actual transport.
- `_FetchCache.get` performs the policy/proof admission check after releasing
  the cache lock; `put` also performs admission before taking the lock.

## Test results

### Candidate's own owner/provenance suites

```text
tests/search/test_fetch_owner_scope.py
tests/search/test_fetch_owner_scope_minimal.py
25 passed

packages/tofu-search/tests/test_fetch_cache_provenance.py
57 passed
```

### Original 18/7 assertions, unchanged, against candidate

The original checkpoint files were copied verbatim into the candidate export:

```text
18-case current-behavior spec: 10 passed, 8 failed
7-case minimal spec:           7 passed, 0 failed
total:                         17 passed, 8 failed
```

The 8 failures are **expectation drift, not candidate owner leaks**:

- 6 positive cases expect a same-owner **private** second request to be a cache
  hit (`cache_hits == 1`). The candidate now deliberately re-fetches
  identity-bearing content, so the receipt is `cache_hits=0` and the
  auth/browser/reader provider is called once. The author's updated tests use
  this fail-closed expectation.
- 2 rotation cases (`browser`, `reader`) assert `auth_request == 1` regardless
  of route; the candidate correctly calls the browser/reader request instead.
  The rotation security property itself (`v2` visible, old `v1` absent,
  `cache_hits=0`) passes.

The cross-owner negative assertions, product/revocation/search/device/delegated
cases and all 7 minimal cases pass. The old assertions remain preserved at
checkpoint `4b9c4318e577`; they were not rewritten as green leak assertions.

### Independent probe

`tests/search/fetch_cache_candidate_probe.py` (explicit-only; not auto
collected) uses a controlled `requests` adapter, synthetic owners and fake
reader/browser/auth providers. Latest result:

```text
20 PASS, 0 FAIL, 2 OBSERVE
```

The two observations are deliberately not counted as pass:

- **Content-Length mismatch:** a 200 public response whose declared
  `Content-Length` is smaller than the observed body was admitted and served
  from cache. The real `requests` transport may reject this before this fake
  raw adapter, so this is a **harness-level byte-integrity observation**, not a
  proven production bug. It is not a cross-owner leak.
- **Public without explicit freshness:** `Cache-Control: public` with no
  `max-age`/`Expires` is admitted for the cache TTL. HTTP heuristic freshness is
  an owner policy question; the probe does not call it safe or unsafe.

## Scenario receipts

| Independent scenario | Sends | Cache hits | Visible / diagnostics |
|---|---:|---:|---|
| queryless anonymous public, positive `max_chars` | 1 | 1 | same public body |
| queryless public, two synthetic owners | 1 | 1 | both get same public body; safe public sharing |
| queryless public, `max_chars=0` | 2 | 0 | each call sends; no entry |
| ordinary `?page=2` public, same URL twice | 2 | 0 | each send, bodies differ |
| signed `?token=...` revoked after first response | 2 | 0 | second `http_403`; first body not served |
| private/no-store/no-cache/Vary/Set-Cookie/no-public/max-age=0/Age stale | 2 each | 0 each | entry refused |
| redirect 302 → public final | 2 | 1 | second call no send; final body |
| redirect 302 → private final | 4 | 0 | both calls send two hops |
| redirect 302 → final with query | 4 | 0 | query blocks reuse |
| redirect to per-hop newly banned host | 1 | 0 | `skip_domain`; banned hop never sent |
| reader result twice | 2 reader calls | 0 | reader content not cached |
| structured `BrowserFetchResult('ok')` twice | 2 browser calls | 0 | browser content not cached |
| auth owner 101/202 same URL | 4 auth calls | 0 | each owner's own marker; no cross |
| auth owner 101 revoked | 3 A calls | 0 | final `http_403`; no cached private view |
| public entry then `skip_domains` hot update | 1 | 0 | `skip_domain` before cache |
| public entry then policy identity change | 2 | 0 | new request; new policy entry |
| public `max-age=60`, clock +61 s | 2 | 0 | TTL expiry re-fetch |
| gzip public response (fake raw decompression) | 1 | 1 | compressed response decoded and public-cached |
| cache `put` without provenance | 0 | 0 | rejected; no entry |
| 4 concurrent public fetches | 1 | 3 observed | all public body; cache size <=1 |

“Sends” are controlled adapter calls, not real HTTP. No A-only marker appeared
in a real B/anonymous public or private result.

## Public proof and lock findings

- **Public proof:** a forged/no-provenance `put` is rejected. A response with
  private/no-store/no-cache, `Set-Cookie`, `Vary`, no `public`, stale `Age` or
  zero freshness is not admitted. Query-bearing URLs are never reused, even
  with `Cache-Control: public`.
- **Redirect/history:** the controlled `requests.Session` history was certified
  for an all-public chain; a private or query-bearing hop blocks the whole
  entry. A hop banned after the first response is refused before its send.
- **Policy identity:** changing the call-bound policy after a public entry
  makes the entry a miss; the current ban matcher is checked before the public
  cache and on every redirect hop.
- **Lock callbacks:** source inspection shows `_FetchCache.get` releases its
  cache lock before `_admitted`/`_policy_identity`/`current_blocked_url`, and
  `put` performs admission before acquiring the lock. No host callback is
  invoked under the cache lock. This is a code-inspection result; the probe did
  not inject a reentrant host policy object.

## Unknowns / not accepted as pass

- `Content-Length` mismatch on a 200 public body: the fake raw adapter admits
  it; real `requests` behavior and the intended byte-length policy need the
  owner's decision. This is not evidence of cross-owner leakage.
- Public-only responses with no explicit freshness are retained for the cache
  TTL; heuristic freshness policy is not proven.
- Compression was exercised through a fake raw decoder; real HTTP decoding and
  transfer-encoding behavior remain unverified.
- The browser path was tested with a structured `BrowserFetchResult('ok')`;
  the author's plain-string browser fake is normalized to `unknown` and does not
  itself prove the structured path. Both paths show no private cache entry.
- Real wire redirects, real DNS/SSRF sockets, real credentials and real browser
  sessions were not used. All receipts are synthetic.
- Task-level cache isolation from the prior probe remains separate; the
  candidate does not change `task['_tool_result_cache']` behavior. It is not
  evidence for or against the package-level cache proof.

## Reproduce

```sh
CAND=$(mktemp -d)
git archive 829e3ed0d0589716b8443d4c3cf8efa7ec1fce82 | tar -x -C "$CAND"
# candidate's own suites
cd "$CAND"
PYTHONPATH="$PWD:$PWD/packages/tofu-search" <project-python> -m pytest -q \
  tests/search/test_fetch_owner_scope.py tests/search/test_fetch_owner_scope_minimal.py
PYTHONPATH="$PWD:$PWD/packages/tofu-search" <project-python> -m pytest -q \
  packages/tofu-search/tests/test_fetch_cache_provenance.py
# independent probe (copy from this worktree)
cp /path/to/worktree/tests/search/fetch_cache_candidate_probe.py "$CAND/tests/search/"
PYTHONPATH="$PWD:$PWD/packages/tofu-search" <project-python> \
  tests/search/fetch_cache_candidate_probe.py
```

The probe is explicit-only and not collected by the default suite. It exits 0
with `20 PASS, 0 FAIL, 2 OBSERVE`; observations are named in its JSON output.

## Checkpoint

Candidate evidence and the independent probe are saved in the task checkpoint;
no candidate or main product file was modified. The old 18/7 evidence remains
at `4b9c4318e577816b797aae41c880261756e58a10` and is restored in this
worktree as explicit-only files.
