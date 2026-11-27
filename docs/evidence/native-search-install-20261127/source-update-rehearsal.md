# Search source updates with the previously installed native wheel

Investigation and scratch-targeted rehearsal, 2026-11-27. This is **not a release or
a production deployment**. The first build used a no-behavior-change marker;
the second used the accepted but incomplete `e4894ce0` patch subset. More
search/browser/tool changes were still in progress. Neither wheel is the final
fix. Do not reuse the hashes below as final-release identities.

## Outcome and immediate safety boundary

- The service interpreter's installed `tofu-search==0.12.28` already has the
  native extension. A future search-fix release must preserve it and its
  immediately preceding rollback identity. The old pure vendor wheel is **not**
  that rollback. The earlier Route B approval was for one historical operation,
  not standing permission to replace the service package or bypass isolation.
- A native wheel containing updated Python sources can be built by the existing
  `packages/tofu-search/rust/scripts/build_wheel.py` owner. In a separate Python
  3.12.16 environment, both a harmless marker and an accepted partial source
  snapshot were built, installed, checked, and rolled back to the earlier native
  wheel. The native wheel did not need manual extraction or `PYTHONPATH` to be
  imported from that environment.
- The existing installer accepts a native wheel through a **target-specific
  scratch copy** of its single manifest, generates a hash-locked wheelhouse,
  and installs that lock into a fresh scratch interpreter. This does not supply
  an automatic, platform-aware native release mechanism: the shared manifest
  has one artifact and is consumed on all platforms. Nor is a search-only
  installer transaction present. Do not put a Linux-only wheel in the shared
  slot or invoke a full installer with the present pure manifest and call that a
  native-preserving update.
- A same-version hash-locked install can leave an already installed old package
  unchanged. Verify actual imported file hashes and native identity after every
  future install, and handle version/reinstallation through an authorized
  owner-controlled path rather than inferring success from the lock or exit code.
- In the subsequent preservation follow-up, the previous wheel was rechecked
  against the then-selected installation and delivered through the project
  attachment pipeline as `att_media_84c163e57deb46a7b0dc8f680081d2e4`.
  Independent readback verified the original wheel bytes (section 6). This is an
  **early candidate**, not the future immediately-before state or a complete
  environment backup. Before a real cutover the release/deployment owner must
  recheck the package, dependencies, selected interpreter/environment pointer,
  launch generation and retained artifact. Refuse the cutover if rollback cannot
  be verified.

## 1. Observed source, vendor, installation and live generation

At the initial worktree revision `3cbb1139`, the 91 Python files under
`packages/tofu-search/tofu_search` were byte-identical to the service's installed
Python files. After merging the accepted snapshot `e4894ce0`, this read-only
comparison found three changed files:

```text
$ <.venv/bin/python3 comparison of package source and service site-packages>
e4894ce0 source vs current service disk: 91 files; 3 different:
fetch/core.py
fetch/utils.py
search/candidates.py
```

Source hashes in `e4894ce0`:

```text
ea93de3e454b457a768ce54dc21ee85a88604ea463ef49462d74c5e1dfdae57f  tofu_search/fetch/core.py
66f8d09cc067dec12b9066b2aabf0d96458a8e8f9ddd35631005d23fb53dacfb  tofu_search/fetch/utils.py
0749d169596333b7c6fafbf27c12ca0cbaf66ba74ca4fa5dc1fe2d2d7063c840  tofu_search/search/candidates.py
```

The installed package is not the vendor wheel, despite both reporting 0.12.28:

```text
$ <read vendor manifest and hash wheel>
version  0.12.28
filename tofu_search-0.12.28-py3-none-any.whl
sha256   b9665f5f64913b1b64fd97b37422b14fde12d31b21e1fd7d1668d22b720f3017

$ <compare old native wheel's package files with installed package>
previous native wheel sha256  86d10d66705d84b77a5f75ece1727d26ad34cefd3c021dbc77a4ac2bdbecbb53
91 Python files; differing=0
native_binary_equal=True
```

The vendor wheel differs from the installed package in six `.py` files:
`_native_kernels.py`, `config.py`, `search/diagnostics.py`,
`search/orchestrator.py`, `search/quality.py`, `search/engines/bing.py`; it has
no native `.so`. The previous native wheel's 91 Python files and native binary
match the service installation byte for byte, but the temporary wheel's origin
and availability must be re-verified before any future production operation.

A **fresh process**, invoked with the service interpreter and `-I -B` so the
worktree cannot shadow site-packages, reported:

```text
python=3.12.16
prefix=.../.tofu-envs/uv.YJliUc
version=0.12.28
package=.../uv.YJliUc/lib/python3.12/site-packages/tofu_search/__init__.py
core sha256=36102d9d2c981d5af52c71ef17f1a381505e7d57be6fcc9da6f66ecd44caaf51
native sha256=f0991f895bbfe5ace92ff5bec5fc5f30afa0bcbe630e08fbfcb8310a6a4d82de
bindings={'loader': True, 'lexical': True, 'passages': True, 'dedup': True, 'bm25': True}
```

The marker identifies an installer-owned uv env. The process above is **not**
the serving process. At observation time the API worker `4000237`, execution
host `4000236` and their long-lived fork-server/shard predecessors had started
at 03:52, before the historical 11:12 package installation; their
`/proc/<pid>/maps` contained no `tofu_search/_native` mapping. No mapping does
not distinguish an unloaded module from a Python fallback, but it is not proof
of live native execution. A read-only comparison through the existing
`runtime_replica.describe_environment` / `fingerprint` owner gave:

```text
running execution PID=4000236 state=ready
admitted env fingerprint=928579dd3d62262ea4715acaaa548c5afdb3deb191c93c0335f4e3fa308a5c82
current disk env fingerprint=f5a67262890eff0a1e8d96a3223b62fb60c3f37c87ace792cee0eb0193c58d14
match=False
```

This establishes a generation/disk mismatch, not exactly which package caused
it (`serverctl_pkg/runtime_replica.py:375-418`). The owner reads directory and
metadata identity, not every installed byte; in-place edits of ordinary files
are not detected. The execution host keeps pinned source and its fork server
preloads an image (`serverctl_pkg/execution_host.py:31-73`,
`serverctl_pkg/execution_shards.py:1-26,132-140`). An API-worker-only restart is
not sufficient evidence that every execution incarnation has changed.

## 2. Supported build and installer owners

- Pure wheel: `uv build --wheel <member>` using setuptools
  (`packages/tofu-search/pyproject.toml:1-3`,
  `bootstrap_pkg/install_artifacts.py:123-136`).
- Native wheel: `rust/scripts/build_wheel.py:58-95` stages the member Python
  sources, Rust sources and metadata, then calls maturin. The wheel tag in this
  rehearsal is `cp310-abi3-manylinux_2_34_x86_64`; that tag means the wheel can
  be installed for matching platforms, **not** that native is activated for all
  Python versions. The wheel's `cp310-abi3` tag targets CPython; the loader's
  explicit `sys.version_info` gate (`_native_kernels.py:9-33`) accepts only
  versions 3.12.13–3.12.x. Use the actual target interpreter and platform.
- `prepare_search_wheel` validates the single manifest filename, version,
  SHA-256 and floor, but does not select by compatibility tags
  (`bootstrap_pkg/install_artifacts.py:41-101`). The current shared manifest is
  `py3-none-any`; the requirement floor is `tofu-search>=0.12.28`
  (`requirements.txt:178`). `install.sh:980-999` and `:1579-1584,2171-2184`
  consume the admitted artifact in a new env. `install.sh:2241` is a separate
  conda-candidate wheel step, not a selected-env repair entry.
- The single `vendor/install-manifest.json` cannot describe one native artifact
  per platform. The desktop build also globs vendor wheels
  (`.github/workflows/build-desktop.yml:394-408,773-787,1017-1031`). The
  current publish workflow builds the pure member and has no native platform
  matrix (`.github/workflows/publish-workspace-package.yml:27-85`). A one-target
  manifest in a disposable target-specific export can exercise the existing
  owner, but it is not a universal export or a finished release strategy.
- Pure `py3-none-any` is the current compatible fallback on other platforms; it
  intentionally provides Python kernels, **not native parity or a claim that
  every platform was tested**. To preserve native on other supported platforms,
  build and test matching wheels on those platforms, and have the existing
  release/installer owner select verified compatible artifacts. That selection
  and its cross-platform publication matrix do not exist yet.
- Search cache keys include retained Python sources, the manifest and vendor
  bytes, not the Rust source tree/Cargo lock/toolchain. Wheelhouse identity
  binds the target, requirements and wheel/lock hashes
  (`bootstrap_pkg/python_wheels.py:39-68,96-127`). Record the exact commit,
  Rust/Cargo.lock and toolchain separately; do not edit generated `install.lock`
  or treat a cache hit as a source attestation. The native builder copies
  `Cargo.lock` but does not pass `--locked` to maturin.

## 3. Scratch build, install, parity and rollback

The explicit build, installation and venv targets below were under a random
task-owned directory `/tmp/tmp.kzFf049ooL`; these are historical paths, not
promised to survive this task. **A shared-cache side effect was subsequently
confirmed:** the task inherited `UV_CACHE_DIR` pointing to the shared
`.tofu-install-cache/uv`, so uv also wrote reconstructible cache entries outside
the scratch target (section 5). Do not describe this as a fully scratch-only
filesystem operation. The host's 3.12.16 interpreter and existing 111-wheel
lock were read-only inputs. The local maturin builds created binaries actually
executed in scratch on this host; no service interpreter or selected
site-packages was modified. The service's 3.12.16, not the dev bridge's
3.12.2, executed the installed-wheel checks.

### 3.1 Marker experiment

A copy of `packages/tofu-search` at initial revision `3cbb1139` received only
this comment in `tofu_search/fetch/core.py`:

```python
# release-rehearsal marker: no behavior change; not a production fix
```

The copy was passed to the existing builders:

```sh
uv build --wheel --out-dir "$SCRATCH/pure-wheel" "$SCRATCH/member"
TMPDIR="$SCRATCH/build-tmp" .venv/bin/python3 \
  "$SCRATCH/member/rust/scripts/build_wheel.py" \
  --out "$SCRATCH/native-wheel" --interpreter "$SERVICE_PYTHON"
```

Observed artifact and source identities:

```text
old native wheel  86d10d66705d84b77a5f75ece1727d26ad34cefd3c021dbc77a4ac2bdbecbb53
marker native     c8d4d4705b1ce9f7e18b9d666fbc97c6ddc50afd4c38a0b7eafc73ab453e2d64
marker pure       fde8bc7f37c33723c1f968426784a16b0528fbeb244610aeb6f16e301249b537
marker core.py    fee1fefbaa5ee47ee673aa28865604705546dcb353a76ca1ba539077dc62a727
native .so        f0991f895bbfe5ace92ff5bec5fc5f30afa0bcbe630e08fbfcb8310a6a4d82de
```

Archive checks found all 91 `.py` files matched the marker source in **each**
wheel; only the native wheel contained `_native.abi3.so`. A new scratch venv
was populated with the prior hash-locked dependency set, then the exact old
native wheel was installed, then the marker wheel with:

```sh
uv pip install --no-config --python "$SCRATCH/env/bin/python" \
  --no-index --no-deps --reinstall-package tofu-search "$MARKER_NATIVE_WHEEL"
"$SCRATCH/env/bin/python" -I -B <identity-and-binding-check>
```

Real output (paths abbreviated):

```text
phase=MARKER_NATIVE python=3.12.16
package=.../env/lib/python3.12/site-packages/tofu_search/__init__.py
core_sha256=fee1fefbaa5ee47ee673aa28865604705546dcb353a76ca1ba539077dc62a727
marker=True
native=.../env/lib/python3.12/site-packages/tofu_search/_native.abi3.so
native_sha256=f0991f895bbfe5ace92ff5bec5fc5f30afa0bcbe630e08fbfcb8310a6a4d82de
nk.native is native=True
four_bindings={'lexical': True, 'passages': True, 'dedup': True, 'bm25': True}
```

The package's existing parity tests were copied into scratch and run against
the **installed** wheel with pytest `--import-mode=importlib`, `-I`, no source
path injection and plugin autoload disabled. The HTML corpus fixtures were
also copied. Output:

```text
31 passed, 2 skipped, 5 warnings in 63.15s
```

The two golden-corpus cases skipped because the golden records trafilatura
2.3.1 while the service-derived dependency set has 2.4.0; the golden also
records Python 3.12.13, while this run uses 3.12.16. They are **not passing
release evidence**. The parity tests themselves ran, rather than skipping for a
missing native extension. A second scratch env installed the marker pure
wheel: the same core hash and marker were observed, and `native=None`.

Rollback used the *previous native wheel*, not the pure vendor wheel:

```text
phase=ROLLBACK_TO_PREVIOUS_NATIVE
core_sha256=36102d9d2c981d5af52c71ef17f1a381505e7d57be6fcc9da6f66ecd44caaf51
marker=False
native_sha256=f0991f895bbfe5ace92ff5bec5fc5f30afa0bcbe630e08fbfcb8310a6a4d82de
four_bindings={'lexical': True, 'passages': True, 'dedup': True, 'bm25': True}
rollback package members=92 missing=[] different=[]
```

The 92 member comparison covers all `tofu_search/` package files in the old
wheel, including the extension. It does not prove identical `dist-info` or
full-environment state; capture those separately before an actual deployment.

### 3.2 Installer admission and hash lock

An isolated mini-root had a single `vendor/install-manifest.json` entry for the
marker native wheel. `prepare_search_wheel` accepted it, and
`prepare_python_wheels` generated a 28-package wheelhouse. The initial offline
attempt failed: uv resolved cached `httpx==0.29.0` while the read-only
wheelhouse available to pip contained only 0.28.1. A second attempt used the
existing `install-constraints.txt` input supported by the wheelhouse owner,
populated from the original lock's exact dependency pins. It succeeded:

```text
lock=.../admission-root/wheelhouse/install.lock
$ grep '^tofu-search==' .../wheelhouse/install.lock
tofu-search==0.12.28 --hash=sha256:c8d4d4705b1ce9f7e18b9d666fbc97c6ddc50afd4c38a0b7eafc73ab453e2d64
wheel inventory count=28; target={machine: x86_64, platform: linux, python: cpython-312}
```

The existing install command was then used on a **fresh scratch** env:

```sh
uv pip install --no-config --python "$SCRATCH/lock-env/bin/python" \
  --no-index --find-links "$SCRATCH/admission-root/wheelhouse" \
  --no-deps --require-hashes -r "$SCRATCH/admission-root/wheelhouse/install.lock"
```

Output: `Installed 28 packages`; imported `tofu_search` from the new env's
site-packages, marker core hash `fee1...a727`, and all four native bindings
`True`. This rehearses the package/wheelhouse chain, **not** the entire
application's `install.sh` transaction, nor cross-platform release.

### 3.3 Same-version replacement trap

In the scratch environment already holding old native 0.12.28, a dry run of the
new marker hash lock, without an explicit reinstall, showed:

```text
Checked 28 packages in 5ms
Would make no changes
```

The same dry run with `--reinstall-package tofu-search` showed one uninstall
and one install. The new lock's hash governs fetched wheel bytes but did not
cause uv to replace an installed distribution with the same version. The
installer's fresh-candidate environment does not have this exact no-op, but
using the existing selected environment does. This evidence supports an
installation postcondition, not an authorization for production in-place use.

### 3.4 Accepted but incomplete real source subset

After merging canonical `e4894ce043ba9ffe6e1d2da9575574b9e4a04310` into the
isolated worktree, a fresh source copy was built by the same native owner. Its
wheel SHA-256 was
`880879c5c898d895f68aa687a788e3da52cdaee23a7fbe300bea74a5cf86ad9f`;
all 91 wheel Python files equalled this source snapshot, and its native binary
SHA-256 was the same `f099...82de` as the previous wheel. Toolchain: maturin
1.16.0, cargo/rustc 1.100.0, uv 0.13.9; `rust/Cargo.lock` SHA-256
`8806a92a9d79e175e9110375df12be9b3a29be38fbc4b2fc417375adab6cafa3`.

Installation into the separate 3.12.16 scratch env printed the three source
hashes listed in section 1 from `.../site-packages`, and four native bindings
were true. The new `test_fetch_redirect_bans.py` and
`test_cross_engine_listing_merge.py` were copied to scratch. Their existing
fixtures were retained, while the source-checkout path injection in their
`conftest.py` was replaced by an assertion that the imported package is inside
the scratch venv. This adaptation matters: otherwise these are source tests,
not installed-wheel tests. Output:

```text
13 passed, 2 warnings in 0.63s
```

The existing `test_native_parity.py` and `test_native_layers_parity.py` run
against this second installed wheel gave `30 passed, 4 warnings in 63.29s`.
Afterwards the old native wheel was reinstalled: all 92 package members matched
its bytes and all four bindings remained native. This partial build predates
other in-flight patches and is **not** deployable as a final release.

## 4. Authorized cutover, rollback and runtime evidence

No production mutation was authorized or attempted in this follow-up. The
previous assignment recorded a genuine literal write refusal at
`../native-service-install-20261127/README.md:19-26`; it is historical evidence,
not a reason to probe or bypass the boundary again. Project Worker's isolation
is enforced by `lib/tasks_pkg/workspace_delivery.py:1127-1146`; saving a Git
checkpoint delivers scoped source changes, not a right to mutate the selected
service env. The uv cache side effect in section 5 was not an authorized
production deployment and must not be hidden or repeated.

The platform's lead has an existing, audited standing delegation for eligible
operations (`docs/ROUTER.md:1168-1203`), and lifecycle control retains its gate
(`serverctl.py:1735-1770,3059-3063`). A lead can coordinate an operation inside
its actual scope and use the approved lifecycle owner; **a Worker must not
convert an isolation refusal into a manual owner chore or bypass it**. The
present request explicitly forbids a service change or restart, regardless of
that delegation. No platform-supported selected-env package-install tool with
this Worker's write authority was identified. The available installer performs
a full candidate-env transaction (`bootstrap_pkg/install_transaction.py:32-63`)
with the platform-global input limitation above; the one-package uv operation
is a package-manager primitive, not a search-only installer transaction.

Once all patches are accepted, the release owner should:

1. Freeze the complete final commit, Python and Rust sources, Cargo.lock and
   target toolchain; generate distinct pure and platform-native wheels using the
   established builders. Check filename tags, metadata, all changed Python file
   hashes, native `.so`, and wheel hash. Do not call the 0.12.28 subset wheel
   above the final fix. Version/floor decisions belong to the existing release
   owner; do not hand-edit the generated lock.
2. Capture the **immediately-before** native wheel/package bytes and complete
   environment/pointer/launch identity in verified durable, access-controlled
   storage; verify both its hash and recovery before touching the target.
   Temporary `/tmp` is not sufficient. Decide how platform-aware artifacts are
   selected by the existing release/installer owner without a global Linux-only
   manifest; until that is implemented or an independently authorized and
   supported target-specific transaction is chosen, the production path is
   **unresolved**.
3. Rehearse candidate installation, the full relevant regressions and native
   parity/golden on the target Python; verify file hashes and four bindings in a
   fresh interpreter **of the candidate**. Preserve the old native baseline on
   rollback. A successful same-version hash-lock command alone is inadequate.
4. When the request actually authorizes cutover and restart, have the eligible
   deployment/lifecycle owner perform the existing gated transition. Verify API,
   primary execution and any relevant shard generations; environment plan and
   runtime-replica freshness matter. On failure use the retained prior native
   environment/package via the same owner and lifecycle gate. No restart or
   rollback was performed on the live service here.

### Runtime evidence is layered, not interchangeable

- A fresh candidate interpreter's `__file__`, file SHA-256, `native is ...` and
  four binding identities prove that **that process** imported the installed
  candidate; parity tests establish behavior for their test inputs. For an
  already authorized **candidate** interpreter (not a service mutation), the
  check used the following form:

  ```sh
  "$CANDIDATE_PYTHON" -I -B - <<'PY'
  import hashlib
  from pathlib import Path
  import tofu_search, tofu_search._native as native
  import tofu_search.fetch.core as core
  from tofu_search import _native_kernels, lexical, passages
  from tofu_search.search import dedup, rerank
  print('package:', tofu_search.__file__)
  print('core SHA-256:', hashlib.sha256(Path(core.__file__).read_bytes()).hexdigest())
  print('native:', native.__file__)
  checks = {
      'lexical': lexical.tokenize is native.tokenize,
      'passages': passages.select_relevant_passages is native.select_relevant_passages,
      'dedup': dedup._group_indices is native.group_indices,
      'bm25': rerank._bm25_scores is native.bm25_scores,
  }
  print('native bindings:', checks)
  assert _native_kernels.native is native and all(checks.values())
  PY
  ```
- `serverctl.py status --json` reports manager-observed API/execution PIDs;
  `/proc/<pid>/maps` can show whether that particular live process mapped the
  native library, including whether it is a deleted old mapping. Mapping alone
  does **not** prove any particular kernel binding or actual invocation.
- The existing authenticated private `retained_source_fingerprint` control
  returns frozen primary source pins, not loaded modules, the installed package
  or shard state (`contracts/command_control_v1.json:22`,
  `serverctl_pkg/execution_host.py:132-145`,
  `docs/modules/task_engine.md:418-425`). This Worker has no direct tool for
  that control and did not read its token. The published execution record's
  plan fingerprint is also not an attestation of the loaded wheel.
- Existing `lib/search/search_runtime.py:82-85` reports bridge installation in
  its own process; `packages/tofu-search/tofu_search/search/diagnostics.py`
  reports search outcomes, not native bindings. Search logs can corroborate
  handling; their query, URL and payload fields must not be copied into a
  report. A read-only count of logger-name matches yielded 345 entries, last
  parseable timestamp `2026-11-27 12:19:40`, not per-kernel proof.
- No existing non-invasive authenticated interface was found that attests the
  **actual running host's individual kernel bindings or invocation counts**.
  Treat those as unknown. Do not inject code into a live process or add a
  second diagnostic authority in order to make the claim.

## 5. Caveats and tool outcome

The earlier rehearsal's wheel source pathname was temporary. Its attempt to
publish the `.whl` directly via `publish_response_file` returned `PermissionError`
because the path was outside verified project roots; the response-file schema
also does not support `.whl` as a direct attachment
(`contracts/response_file_v1.schema.json`, `x-policy.extensions`). That earlier
attempt published no artifact. A later authorized follow-up retained the original
wheel in a ZIP through the **project message attachment** owner, without
weakening that boundary; see section 6. A complete immediately-before rollback
remains a pre-cutover requirement.

### Confirmed shared uv-cache side effect

The task shell inherited
`UV_CACHE_DIR=/mnt/rangehow/github-recovery-2026-11/ToFu/.tofu-install-cache/uv`.
The explicit uv targets were all under scratch, but uv also wrote to this
shared reconstructible cache. Read-only inspection showed:

```text
$ sha256sum <shared uv cache>/wheels-v8/url/b8f2f05d829cdb01/tofu-search/0.12.28-cp310-abi3-manylinux_2_34_x86_64/tofu_search/fetch/core.py
fee1fefbaa5ee47ee673aa28865604705546dcb353a76ca1ba539077dc62a727
```

That exact hash is the task's unique harmless marker, confirming a shared-cache
write from this rehearsal; its directory's displayed mtime was 12:06. Another
cache entry with mtime 12:14 contains the partial `e4894ce0` core hash
`ea93de3e...dae57f`, but timestamps or that non-unique hash alone do not establish
who wrote it. The service env, environment marker and running processes were
not modified. This was unintended and exceeded the scratch-only instruction. The
cache was not cleaned, because other tasks may be using it. The inherited
`PIP_CACHE_DIR` also points to the shared `.tofu-install-cache/pip`, and
`CARGO_HOME` was unset (cargo's ordinary user cache applies); whether those
were written was not established. No claim is made about their write scope.
Subsequent scratch rehearsals must explicitly set `UV_CACHE_DIR` under the
task-owned scratch root and inspect/isolate any other tool cache before use.
The toolchain/workspace owner should review whether inherited cache paths should
be remapped by default; this task was not authorized to change that owner.

**Owner follow-up (2026-11-27).** The review reproduced the inherited-cache
write with a non-secret local wheel and changed the command-environment owner:
a managed task checkout now defaults `UV_CACHE_DIR`, `PIP_CACHE_DIR`,
`XDG_CACHE_HOME` and the npm cache under its own `$TMPDIR/cache`, and a project
`tofu.toolchains.json` declaration still wins. The fix and its real-uv/pip
specifications are recorded in
`docs/RESOURCE_CONTROL.md`, "Worker command scratch and package caches" and
`tests/storage/test_task_command_cache_isolation.py`. This follow-up limits
the finding to this rehearsal's command environment and filesystem effects; it
does not establish that service `site-packages`, the service environment or
any unrelated cache entry was written. The shared cache object quoted above was
left in place and was not cleaned or repaired.

After the cache finding, the partial-wheel install and old-native rollback were
repeated with **explicit** `UV_CACHE_DIR`, `PIP_CACHE_DIR` and `TMPDIR` under
this task's scratch. Actual output:

```text
$ env UV_CACHE_DIR=/tmp/tmp.kzFf049ooL/isolated-uv-cache ... uv cache dir
/tmp/tmp.kzFf049ooL/isolated-uv-cache
Python 3.12.16
scratch candidate: .../env/lib/python3.12/site-packages/tofu_search/__init__.py
  core=ea93de3e454b457a768ce54dc21ee85a88604ea463ef49462d74c5e1dfdae57f
  native=[True, True, True, True]
scratch rollback: .../env/lib/python3.12/site-packages/tofu_search/__init__.py
  members=92 differing=0 native=[True, True, True, True]
```

The two uv install commands explicitly supplied those same three scratch cache
and temp paths, `--python /tmp/tmp.kzFf049ooL/env/bin/python`, and respectively
the scratch `merged-wheel` and `previous-native` wheel paths. This verifies the
corrected command configuration and package result, not a complete syscall
trace of every subprocess or other inherited toolchain caches.

No production package installation, service-environment wheel copy,
interpreter argument change, environment-marker write, service request/restart
or credential output occurred in this follow-up. The tests and build logs
above are task-scoped; their scratch paths may disappear after settlement.


## 6. Earlier native-wheel rollback candidate: preserved and read back

A separate follow-up on 2026-11-27 rechecked the actual selected environment
before preservation. It did not install or reconstruct a wheel, write the service
site-packages or marker, or restart a process. This record describes an
**observed earlier state**, not permission to deploy or an assertion about the
state immediately before a future cutover.

The read-only marker and service-interpreter identity were:

```text
marker SHA-256 2331b78c6692e94988a7e59004aac6ae1c5551f920a94cd054c3a0172fe218b6
backend=uv; owned_by_tofu_install=true
selected environment=.tofu-envs/uv.YJliUc; CPython=3.12.16
tofu-search=0.12.28; installed by uv
```

The old native wheel remained available. Before making the archive, a
standard-library-only verifier opened the marker, wheel and installed files
read-only, compared their file identity before and after the read, and refused
changed sources. Its result was:

```text
wheel SHA-256 86d10d66705d84b77a5f75ece1727d26ad34cefd3c021dbc77a4ac2bdbecbb53
wheel bytes 905934; wheel RECORD 98 entries verified; CRC OK
installed matches: 91 Python files, 1 native extension, 5 wheel-supplied dist-info files
native SHA-256 f0991f895bbfe5ace92ff5bec5fc5f30afa0bcbe630e08fbfcb8310a6a4d82de
```

The installed distribution's `RECORD` differs as expected after installation;
it additionally records installed scripts and metadata such as `INSTALLER`,
`REQUESTED`, `direct_url.json` and `uv_cache.json`. Those installed metadata
files and any environment, user configuration, credentials or data were **not**
packaged. An independent comparison also matched all 91 wheel Python files to
tracked source at historical commit `3cbb1139`. The original wheel contains a
standard software bill of materials with historical temporary build-path
references, but its inspected SBOM did not contain the user's home path. The
wheel and its metadata were kept byte-for-byte intact, not rebuilt.

A one-member ZIP was written under a unique task-owned workspace directory. Its
sole member is the original wheel, with no extraction into site-packages:

```text
ZIP SHA-256 95a887d94496a82eecf4e8bb45c64833968fb9e909869a6df07918c8d4c49184
ZIP bytes 906144; member bytes 905934; local round-trip OK
```

The ZIP was sent to the project coordinator via `send_project_message`'s
`attachments` parameter. The platform returned attachment id
`84c163e57deb46a7b0dc8f680081d2e4`, presented as
`att_media_84c163e57deb46a7b0dc8f680081d2e4`. The recipient acknowledged the
attachment. `read_files(att_media_...)` resolved its name, but its text
projection was **not** treated as a binary hash check.

The coordinator supplied the exact source path reported by the official
owner-scoped attachment pipeline. A read-only `O_NOFOLLOW` open of that source,
with stat identity checked before and after, verified the stored bytes:

```text
retrieved ZIP SHA-256 95a887d94496a82eecf4e8bb45c64833968fb9e909869a6df07918c8d4c49184
retrieved ZIP bytes 906144; stored ZIP equals task-local ZIP byte-for-byte
outer members 1; outer CRC OK
retrieved wheel SHA-256 86d10d66705d84b77a5f75ece1727d26ad34cefd3c021dbc77a4ac2bdbecbb53
retrieved wheel bytes 905934; inner wheel entries 98; inner CRC OK
```

The worktree's `TMPDIR`, `UV_CACHE_DIR`, `PIP_CACHE_DIR` and `CARGO_HOME` were
explicitly set to separate task-owned directories for the relevant Python
commands. No uv, pip or cargo operation was run in this follow-up. The previous
shared-cache incident in section 5 was not cleaned or modified.

This verifies a retrievable **package candidate** only. It does not back up the
whole environment, dependency set, marker or running process, and it does not
prove any process's active native bindings or invocations. Immediately before a
real switch, the authorized release/deployment owner must re-read the selected
environment and compare its package and metadata to this candidate, re-verify
the durable attachment, retain any other required rollback state, and re-run
applicable candidate tests. A later mismatch requires a new candidate, not an
assumption that this older one remains the rollback baseline.
