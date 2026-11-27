# Source member vs installed wheel: the trade-off, and why the preference patch is on HOLD

Status: **HOLD**. The `server.py` change that preferred the installed
distribution was reverted (`f6495a3f` reverses `9181f55a`). Nothing was
installed, published, restarted or searched. This record keeps the root-cause
finding, quantifies what the patch would have reverted, and states the two
viable release shapes with their boundaries.

## 1. Root cause (unchanged finding)

`server.py:281-289` prepends `packages/tofu-search` whenever the directory
exists, and only an empty `TOFU_SEARCH_PATH` skips it. The member contains no
`_native.abi3.so` (build output), so the serving process imports the member and
`_native_kernels` silently keeps Python. Smoke evidence from the live checkout:
the member has its own `__pycache__/_native_kernels.cpython-312.pyc` while
`site-packages/tofu_search` has no `__pycache__` at all.

## 2. Why "prefer the installed wheel" is not safe yet

Canonical `packages/tofu-search/tofu_search` versus the installed
`tofu-search==0.12.28` (both 91 modules, no extra/missing files):

```text
13 differing modules
  _native_kernels.py          fetch/core.py            fetch/http.py
  fetch/playwright_pool.py    fetch/utils.py           generated_url_blocklist.py
  providers.py                search/browser_fallback.py  search/candidates.py
  search/diagnostics.py       search/format.py         search/orchestrator.py
  search/quality.py
```

These are the accepted search and fetch/security fixes (redirect bans, skip
domain and blocklist handling, candidate merging, diagnostics, browser
fallback). Preferring the installed wheel would restore the **older** bytes for
all thirteen, silently reverting them. That is the risk the HOLD addresses.

## 3. What is genuinely compatible

Native kernels and their Python counterparts are byte-identical between the
member and the installed wheel:

```text
SAME  lexical.py  passages.py  search/dedup.py  search/rerank.py
SAME  fetch/html_extract.py  verify/parse.py  search/authority.py
DIFF  search/candidates.py      (host index logic, not a native kernel)
```

Rust sources, `Cargo.toml` and `Cargo.lock` have **no** changes since the
installed extension's build commit `3cbb1139`, and no kernel Python file changed
either. The installed `_native.abi3.so`
(SHA-256 `f0991f89…82de`) therefore still matches canonical kernel semantics —
today. That equality is incidental, not guaranteed: any future kernel change
invalidates it.

## 4. Same-process proof (both conditions in one interpreter)

One process, canonical source copied into a scratch package plus the installed
extension, run under the serving interpreter (3.12.16):

```text
suite/test_same_process_bindings.py + suite/test_fetch_redirect_bans.py
7 passed
```

That single process imported the **canonical** modules (the redirect-ban fix
tests pass) **and** bound all four kernels to the installed extension
(`lexical.tokenize`, `passages.select_relevant_passages`,
`dedup._group_indices`, `rerank._bm25_scores` are the native objects). The two
facts come from one interpreter, not from two probes glued together.

It does not prove the extension was built from the current Rust tree — only
that the kernels it implements are unchanged, which section 3 verifies
separately.

## 5. Two viable shapes

**A. Rebuild the platform wheel from canonical source (recommended).** One
artifact carries the current Python fixes and an extension built from the
current Rust tree; `install.sh`/B then installs it atomically with the existing
rollback (candidate env, marker swap, previous env retained). After that,
preferring the installed distribution is harmless because it equals the
member. Deployment and rollback use only the already-authorized B path; no
`sys.path` or extension-path change is involved. Requires a build, a hash
record, parity/golden runs under 3.12.16, and multi-platform selection that does
not put a Linux-only wheel in the shared slot.

**B. Keep the member for Python and load only a verified extension.** Prepend
the member as today, then make `tofu_search._native` importable from the
installed distribution **only** after explicit identity checks: distribution
version equal to the member's, the seven kernel modules byte-identical, the
extension's ABI tag compatible with the running interpreter, and the extension
hash equal to the verified build. Feasible today (section 4), but it is an
import indirection that must be re-verified on every kernel change and must fail
closed to Python when any check fails. Do not extend `sys.path` implicitly and
do not let any module other than `_native` resolve from the older wheel.

Neither shape may ship the current preference patch on its own.

## 6. Boundaries and rollback

- Static path boundary: the member stays `sys.path[0]` for Python; the installed
  package may supply **only** `_native`, never other modules.
- Artifact identity: record wheel SHA-256, extension SHA-256, source commit,
  `Cargo.lock` hash and toolchain; refuse a mismatch rather than falling back
  silently.
- Rollback: shape A returns through the installer's candidate-environment swap;
  shape B returns by disabling the extension lookup, which is a config-free code
  path and restores the exact previous behavior (Python kernels).
- Observability: keep the per-process backend record from `88deed3b`; it names
  `reason=loaded|extension-absent|unsupported-interpreter` and the extension
  path, and it appears at the first import of `tofu_search` in a process — i.e.
  after the first search/fetch, not at startup.

## 7. Internal next steps (no user action needed)

1. Rebuild the wheel from canonical source and verify: four bindings, kernel
   parity, the redirect-ban/browser/skip-domain suites, and golden extraction
   under 3.12.16.
2. Only then re-evaluate the installed-preference rule (or ship shape B with the
   identity checks above).
3. Until either lands, the serving path keeps the source member: the search
   fixes are live, the native extension is not. That is the honest current
   state, and it must not be reported as native being in effect.
