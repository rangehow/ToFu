# Fetch cache: public-no-expiry baseline and lock reentry

Status: **synthetic, offline, read-only**. Canonical `99d1`/`f401` were already
merged; this report only closes the two previously listed unknowns. No product
file was modified, no real user/config/log/credential/browser/external network
was used, and no deployment claim is made.

Every run used `env -i`, scratch HOME/TMPDIR/XDG/TOFU_DATA_DIR and a pre-import
`sitecustomize.py` guard. Guard proof observed: `canary_open_blocked`,
`canonical_stat_blocked`, `dns_blocked`; only a self-built `127.0.0.1`
loopback was reachable. OS-level isolation is not proven.

## Fixed identities

```text
canonical main:       164f69acdda5d5c0c62ae0094561ebc7410bed89
99d candidate:        99d1f7b0b2c3837fc0ddd8406b3c94995cb8eeb4
99d tree:             fda0f1cd7119dbc52d4cb31820e249d6dee899c3
99d parent:           5ae913129d5a0a9af65a56aafb0a8e6931d2a92a
old URL-only parent:  9f88ca2167fcd5dec94e27e1cb4f320a449102f9
```

`git diff --stat 99d..main -- cache.py core.py TOOL_EXECUTION_POLICY.md` is
empty: the canonical cache/core/contract are the 99d implementation. The 99d
parent `5ae9` contains the same `_freshness`; its only difference from 99d in
`cache.py` is **73 additions / 3 deletions** for body-completeness proof:
`_complete_body`, `_valid_head_range` wire bytes, gzip/raw proof and the call
site. No `_freshness`/TTL line changed.

## 1. `Cache-Control: public` without max-age/Expires

### Source/authority

- `packages/tofu-search/tofu_search/fetch/cache.py:196-225` (current) and
  `5ae9:.../cache.py:143-172` (parent) are identical `_freshness`: when no
  `s-maxage`/`max-age`/`Expires` exists, it returns `(True, None)`.
- `cache.py:403-404` requires the final response to carry the `public`
  directive; `private`, `no-store`, `no-cache`, `Set-Cookie` and `Vary` are
  already refused in `_freshness`.
- `cache.py:568-570` computes `expiry_at = now + self._ttl` and shortens it only
  when `proof.valid_until` (origin freshness) is present.
- `docs/contracts/TOOL_EXECUTION_POLICY.md:301-302` says the cache is admitted
  “without changing their existing expiry or capacity”; `:346-347` says “HTTP
  origin freshness can only shorten the existing cache retention, never extend
  it.”
- Old URL-only `9f88:.../utils.py:264-308` used `_FetchCache(ttl=600)` and
  cached successful content until `time.time() + _ttl`, with no HTTP freshness
  checks at all. Thus the 600 s retention for a response with no origin
  freshness is pre-existing; the provenance fix narrows **admission**, not the
  TTL.

### Synthetic real-HTTP baseline/candidate

Both trees were exported with `git archive` and run under the same `env -i`
scratch guard and self-built `127.0.0.1` HTTP server. Each row: one request then
a second request for the same URL. `hit=1 send=0` is reuse; `hit=0 send=1` is
refetch.

| Headers | Parent 5ae9 | Current 99d/canonical |
|---|---|---|
| `Cache-Control: public` (no freshness) | hit1 / send0 | hit1 / send0 |
| `public` + `Age: 9999` (no max-age) | hit1 / send0 | hit1 / send0 |
| `public` + old `Date` (no max-age) | hit1 / send0 | hit1 / send0 |
| `public` + old `Last-Modified` (no max-age) | hit1 / send0 | hit1 / send0 |
| `public, max-age=60` + old `Date` | hit0 / send1 | hit0 / send1 |
| `public, max-age=60` + stale `Age: 61` | hit0 / send1 | hit0 / send1 |
| `public, max-age=60` + old `Last-Modified` | hit1 / send0 | hit1 / send0 |
| `public` + `Vary: Accept` | hit0 / send1 | hit0 / send1 |
| `public, no-cache` | hit0 / send1 | hit0 / send1 |
| `public, max-age=0` | hit0 / send1 | hit0 / send1 |
| `private` | hit0 / send1 | hit0 / send1 |

Both probes exited **0**; the only rows that differ from a naive expectation
are the ones without an explicit origin lifetime.

### Judgment, not invented policy

- **Public no max-age/Expires using the existing 600 s TTL is pre-existing
  behavior**, not introduced by 99d. Parent and current are byte-identical in
  `_freshness` and produce identical matrix results; the old URL-only cache
  already retained successful content for the same TTL. The contract explicitly
  says existing expiry/capacity are unchanged and origin freshness may only
  shorten retention.
- **Vary/no-cache/private/max-age=0/stale explicit Age** are refused in both
  parent and current; this is consistent with the contract and is a safe
  conservative behavior. No regression.
- **Age/Date/Last-Modified without explicit max-age/Expires**: observed reuse
  for TTL. The project contract does not define heuristic freshness from these
  headers, and no authority says `Last-Modified` must be a freshness lifetime.
  This is **undefined/owner-policy**, not a pass. `Last-Modified` is ignored
  even with `max-age`; `Date` with `max-age` correctly shortens/refuses; `Age`
  with `max-age` correctly refuses when stale.
- No minimal behavior difference exists between 5ae9 and 99d for any row above.
  The only 99d change is body-completeness (gzip/chunked/close/no-wire/PV
  proof); that was already audited separately.

## 2. Host-policy reentry and concurrent rule updates

### Source boundary

- `cache.py:524-534`: `get` reads/evicts under `_lock`, releases it, then calls
  `_admitted` (which reads `_policy_identity` and `current_blocked_url`), and
  reacquires `_lock` only to publish the hit/miss.
- `cache.py:545-573`: `put` computes the proof, calls `_admitted` before taking
  `_lock`, and only then enters the capacity/insertion lock.
- The code comment at `cache.py:532-533` states the invariant explicitly:
  “Never execute configuration or policy code while holding the cache lock.”

### Controlled reentry probe

`tests/search/fetch_cache_lock_reentry_probe.py` (explicit-only):

- Real `_FetchCache`, real loopback HTTP server, scratch guard.
- A synthetic `SearchConfig` subclass overrides `__getattribute__` for
  `skip_domains`; reading it re-enters the real `cache.get()` and `cache.put()`
  (the nested put has no provenance, so it is a no-op admission call).
- One thread repeatedly toggles the synthetic `skip_domains` set while the main
  thread performs 100 cache reads.
- Entire probe ran under `timeout 30s`.

Observed (exit **0**, no timeout):

```text
seed: cache_size=1 sends=1 text=preserved
get_reentry: hit=true policy_reads=5 cache_size=1
put_reentry: text=preserved policy_reads=12 cache_size=2 sends=1
concurrent: hits=16 misses=84 thread_alive=false thread_errors=[]
cache_stats: hits=114 misses=172 puts=2 size=2
LOCK_REENTRY ... "result": "PASS"

(A separate 99d-export run produced 18/82 concurrent hits/misses; the split is
non-deterministic. Both exited 0 without a stuck thread.)
```

The nested get/put completed while policy was being read; no lock was held
across the callback. Normal hit/content and put insertion were preserved. The
concurrent toggler ended cleanly with no thread error, and the mixed hit/miss
counts are expected while the synthetic policy changes.

### Limits / unknown

- The callback is synthetic (`__getattribute__` on a config subclass), not a
  real host provider or settings service. It exercises the actual lock boundary
  and `_policy_identity`/`current_blocked_url` call path, not arbitrary host
  side effects.
- A host callback that itself blocks forever or mutates proof/capture state
  cannot be proven safe by this probe; that remains **unknown**.
- The guard is process-level; OS-level isolation (namespace/cgroup/MAC) is not
  proven. No external DNS/network/browser/real data was used.
- This does not re-audit the full candidate; it closes only the TTL/freshness
  interpretation and lock-reentry questions. The earlier 99d/f401 findings
  (body completeness, owner isolation, query fail-closed) remain the reference.

## Reproduce

`tests/search/fetch_cache_freshness_probe.py` was run against the 5ae9 and 99d
exports under the same `env -i` scratch guard; both exit 0 and produce the table
above. `tests/search/fetch_cache_lock_reentry_probe.py` was run with:

```sh
timeout 30s <project-python> tests/search/fetch_cache_lock_reentry_probe.py
```

under the guard; exit 0. Both probes are explicit-only and are not collected by
default.

## Checkpoint

Evidence is recorded in the task checkpoint after delivery; no product file was
modified. The prior 18/7 evidence remains at checkpoint
`4b9c4318e577816b797aae41c880261756e58a10`. This report does not claim deployment
or resolve the undefined heuristic-freshness policy.
