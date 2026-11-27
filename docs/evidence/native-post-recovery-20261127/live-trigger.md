# Live trigger of web_search: what it did and did not prove (2026-11-27)

One ordinary `web_search` call, issued to see whether the serving path loads the
installed native extension. It ran one public, fixed query and observed
`/proc/<pid>/maps` only. No attach, ptrace, injection, browser, credential, user
record or environment change was involved.

## Result in one line

The query really executed and returned engine results, but **no process of this
owner mapped `tofu_search/_native` at any sample**, so live loading remains
unproven and per-kernel invocation remains unknown. Native acceleration is
**not** demonstrated; search itself works.

## 1. Identity of the executing path

The task's own process ancestry, read from `/proc/<pid>/stat` and `cmdline`:

```text
PID      role
254154   supervisor (manager, bash → python)
3716075  execution host      -m serverctl_pkg.execution_host
3718036  shard fork server   execution_shard_boot.py --fork-server
3718310  this task's shard   (parent of every run_command child)
3716106  API host            server.py
```

All resolve `exe` to
`.tofu-install-cache/python/cpython-3.12.16-linux-x86_64-gnu/bin/python3.12`
with `argv[0]` = the installer-owned `.tofu-envs/uv.YJliUc/bin/python`.
The shard has no `PYTHONPATH` or `PYTHONHOME` in its environment, and the
environment has no `.pth` or editable finder that mentions tofu-search, so an
import of `tofu_search` there would resolve to
`site-packages/tofu_search`, which contains `_native.abi3.so`
(SHA-256 `f0991f89…82de`). A fresh process of that interpreter binds all four
kernels (recorded in `README.md`, section 4).

`web_search` in this task's authorized tool list needs no new human approval and
uses the deployment's configured search service; no provider, model or domain
was chosen by this task.

## 2. The single call

Query: `HTTP 429 status code meaning` — public, fixed, contains no user data.
Issued once, sequentially, at about `08:42:50Z` (16:42 local). No repeat, no
concurrency, no follow-up `fetch_url`.

Tool envelope: `status: partial`, with the package's own coverage line —
result-bearing engines `Bing, DDG-HTML`; failed `Brave` (its own HTTP 429),
`Marginalia`, `SearXNG`; empty `DDG-API`. The call therefore performed real
network searches and returned listings. No result content is reproduced here.

## 3. Observation

A read-only sampler read `/proc/3718310/maps` every 25 ms for 30 s, spanning the
call, recording only whether any line contained `tofu_search/_native`:

```text
traces: mapped=0 (start) → … → mapped=0 (end)
samples=1131 errors=0 final_mapped=0
```

Subsequent scans, each a fresh read of `maps` for the token:

```text
this shard 3718310                     native_mappings=0   (08:43:19Z)
API 3716106, execution 3716075, fork 3718036, shard 3718310   0 (08:43:47Z)
all 18 new-generation PIDs (incl. 15 shard children)          0 (08:12 earlier, 0)
all 29 service-python processes                                0 (08:44:57Z)
all 115 processes of this uid (4 maps unreadable)              0 (08:45:51Z)
```

The last row also scanned processes whose executable is not the service
interpreter, and matched the bare library name anywhere in the mapping line, so
a relocated or `(deleted)` mapping would still have been found.

## 4. The four layers, kept separate

| Layer | Status | Evidence |
|---|---|---|
| Identity of the serving path | **established** | ancestry, exe, interpreter above |
| Source/environment fingerprint | **partly established** | execution plan fingerprint equals current disk (`README.md`); the shard's frozen source pins were not re-read |
| Extension **loaded** in the live path | **not observed** | no mapping in any scanned process, including 1,131 in-window samples |
| Four **bindings** in a live process | **unknown** | requires a loaded extension; only the fresh-process check exists |
| Per-kernel **invocation** | **unknown** | not observable without injection or an authenticated diagnostic |

A mapping would have proven load only. Its absence here proves that these
processes had not mapped the library at those times; it does not by itself
explain why.

## 5. What the absence does and does not mean

Established: the search pipeline executed and returned real results while no
scanned process had the extension mapped. So the native path was **not in
effect** in the observed serving processes at those times.

Not established — and not claimed — is the mechanism. Two candidates remain open:

1. the import resolved to a `tofu_search` copy without the extension (the
   `ModuleNotFoundError` branch in `_native_kernels.py:25-31` would then select
   Python silently); or
2. the executing process was momentary and outside the scanned set.

One suggestive but inconclusive datum: `site-packages/tofu_search` has **no
`__pycache__`**, while `lxml`, `requests`, `trafilatura` and `bs4` do, even
though the shard sets neither `PYTHONDONTWRITEBYTECODE` nor `-B`. Those other
bytecode caches could, however, predate any runtime bytecode policy, so this is
not proof that the package was never imported from site-packages.

No authenticated interface exposes the running process's imported modules or
kernel bindings; `retained_source_fingerprint` returns frozen primary source
pins, not loaded state. `py-spy`/ptrace would settle some of this but is
excluded by the task and by the no-injection rule.

## 6. Boundaries respected

- One query only; no repeat, no concurrency, no extra fetch, no browser, no
  credentials, no other user's process or data.
- No environment, wheel, database, authorization or process mutation; nothing
  restarted; test-time `/proc` reads only.
- The measured package is the earlier native 0.12.28 content. It is **not** the
  reviewed search-fix wheel, which remains undeployed.

## 7. What to report upward

- User-facing search worked for a real public query in this generation.
- The installed native extension is present and matches its wheel, and a fresh
  process of the service interpreter binds all four kernels.
- In the actual serving path it was **not observed loaded**, so "native is in
  effect" must not be claimed; the reason is unknown.
- Turning this into a definite answer needs one of: a supported diagnostic that
  reports a running process's imported package and bindings, or authorization
  for a process-inspection method the current rules exclude.
