# Native tofu-search wheel: the canonical install path (2026-11-27)

> **Later search-fix release preparation:** the pre-existing service package now
> includes the owner's native wheel. The pure-wheel rollback below applied only
> to undoing the historical installation described here; it is **not** the
> rollback for a subsequent search-fix deployment. Preserve and verify the
> immediately-before native package instead. The latest scratch-only evidence,
> unresolved platform selection, and process-level proof limits are in
> [`source-update-rehearsal.md`](source-update-rehearsal.md).

> **Executed 2026-11-27 11:12 +08:00:** the owner chose Route B and the
> in-place install was performed. Command, before/after evidence, the
> running-process distinction and the rollback path are in
> [`install-record.md`](install-record.md). The analysis below is the
> pre-execution investigation; the "no service-environment file was changed"
> statement describes the state before that execution. The service has not
> been restarted.

Scope: answer whether an existing installer-owned path can install the verified
`tofu_search._native` wheel into the live service environment, without unzip,
`PYTHONPATH`, `.pth`, a second install mechanism, new switches, or a restart.
No service-environment file was changed and no process was restarted.

## Bottom line

1. **The canonical owner is `install.sh`.** Every install run admits exactly one
   search wheel through `bootstrap_pkg.install_artifacts.prepare_search_wheel`,
   pins it into a generated `install.lock`, and installs it with
   `uv pip install --no-index --find-links ... -r install.lock` (uv backend) or
   `pip install --no-deps --no-index --upgrade <wheel>` (conda backend).
2. **There is no narrow reinstall/upgrade entry.** `serverctl.py` has none
   (`install-recovery` explicitly does not install dependencies), the in-app
   self-update installs changed requirements from the index, and the boot repair
   loop does the same. Every `install.sh` run creates a **fresh** environment and
   atomically selects it; it never reuses or repairs the selected `uv.YJliUc`.
3. **The existing installer can install the built wheel only by rebuilding the
   whole environment from a changed release input**:
   `vendor/install-manifest.json` + the wheel it names. This was rehearsed and
   works (the admission gate accepts the native wheel and records its sha256).
   But the release slot is checkout-global and does not filter by wheel tag; a
   Linux-only wheel there is selected on macOS/Windows too. Committing it to
   `main` is a release-semantics decision, not a mechanical placement.
4. **The minimal in-place operation is the installer's own package-manager
   primitive**, applied to the selected env:
   `uv pip install --python <env> --no-deps --reinstall-package tofu-search
   <wheel>`. It is the uv analogue of `install.sh:2241` (the conda branch's
   per-package search install), but it is **not an installer transaction** and
   is not reflected in the installer lock. It is one command, one-command
   rollback, and needs a restart to become live.
5. **The built wheel is not just `.so`.** It is the same 0.12.28 distribution
   with 91 Python files (byte-identical to the checkout source at this worktree's
   HEAD) plus `_native.abi3.so`. Compared with the installed pure 0.12.28 wheel, six Python
   files differ: `_native_kernels.py`, `config.py`, `search/diagnostics.py`,
   `search/engines/bing.py`, `search/orchestrator.py`, `search/quality.py`.
   Installing it also moves those five non-native modules to current `main`.
6. **The live process does not see any of this until it restarts.** The extension
   binding is import-time. `/proc/<pid>/maps` is the only proof of live
   deployment; a file on disk or a fresh-process probe is not.

## 1. Canonical owner and full call chain

### 1.1 Who calls it, and when

`install.sh` is the only application installer. It resolves the target checkout
from the caller's CWD, its own directory, or `--dir` (`install.sh:320-336`) and
takes one directory lock beside the checkout (`install.sh:531-540`). The uv fast
path then creates a **new** candidate environment; the comment is explicit that
the selected environment is never reused:

```text
install.sh:930  # The uv fast path. Sets ENV_PYTHON / ENV_PREFIX and stages a candidate marker
install.sh:932  # on success and returns 0; returns non-zero on ANY failure so the caller falls
install.sh:933  # back to conda. Never calls fail() — a failure here is recoverable.
install.sh:934  _try_uv_install() {
install.sh:936      _venv="$(mktemp -d "${INSTALL_DIR}/.tofu-envs/uv.XXXXXX")" || return 1
```

The search artifact is admitted **before** any install into that candidate:

```text
install.sh:980      _TOFU_SEARCH_WHL="$(_install_run 360 "$_uvpy" -m bootstrap_pkg.install_artifacts \
install.sh:981          --root "$INSTALL_DIR" --python "$_uvpy" | tail -1)" || return 1
install.sh:982      [[ -f "$_TOFU_SEARCH_WHL" ]] || return 1
install.sh:985      sed '/^[[:space:]]*tofu-search[<>=]/d' "$REQ_FILE" > "$_uv_requirements" || return 1
install.sh:986      printf '%s\n' "$_TOFU_SEARCH_WHL" >> "$_uv_requirements" || return 1
install.sh:988      local _wheelhouse="${INSTALL_DIR}/.tofu-install-cache/wheels/uv"
install.sh:992  from bootstrap_pkg.install_artifacts import prepare_python_wheels
install.sh:993  prepare_python_wheels(sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3]))
install.sh:999      _install_run 900 uv pip install --no-config --python "$_uvpy" --no-index --find-links "$_wheelhouse" --no-deps --require-hashes -r "${_wheelhouse}/install.lock" 2>&1 || {
```

Timing: **install time only**. The server boot path imports `tofu_search` but
never installs or re-probes it; there is no runtime install hook.

The conda fallback has the same admission and lock, then installs the search
wheel as its own step:

```text
install.sh:1579  step "Preparing required search artifact before creating the environment"
install.sh:1580  _TOFU_SEARCH_WHL="$(_install_run 360 "${CONDA_BASE}/bin/python" -m bootstrap_pkg.install_artifacts \
install.sh:1581      --root "$INSTALL_DIR" --python "${CONDA_BASE}/bin/python" | tail -1)" \
install.sh:1584  CONDA_ENV_PREFIX="$(mktemp -d "${INSTALL_DIR}/.tofu-envs/conda.XXXXXX")"
...
install.sh:2173  printf '%s\n' "${PDF_STACK_PKGS[@]}" "${PIP_ONLY_PKGS[@]}" "$_TOFU_SEARCH_WHL" > "$_PIP_STAGE_REQUIREMENTS"
install.sh:2175  _install_run 1900 "$ENV_PYTHON" - "$ENV_PYTHON" "$_PIP_STAGE_REQUIREMENTS" "$_WHEELHOUSE" <<'PYEOF' \
install.sh:2182  _safe_pip_install --no-index --find-links "$_WHEELHOUSE" --no-deps --require-hashes \
install.sh:2183      -r "${_WHEELHOUSE}/install.lock" \
...
install.sh:2241      _safe_pip_install --no-deps --no-index --upgrade "$_TOFU_SEARCH_WHL" \
```

`install.sh:2241` is the **only** per-package search install (as opposed to the
whole-lock install) in the installer. It belongs to the conda branch and targets
the **new** conda candidate, not an existing selected environment. The uv branch
has no equivalent per-package step.

### 1.2 Inputs

| Input | Authority | Current value |
|---|---|---|
| Compatibility floor | `requirements.txt:178` | `tofu-search>=0.12.28` |
| Release artifact declaration | `vendor/install-manifest.json` | schema 1, `tofu_search` filename/version/sha256, `tofu_version` 0.19.4 |
| Release artifact | `vendor/tofu_search-*.whl` | `tofu_search-0.12.28-py3-none-any.whl` |
| Source fallback | `packages/tofu-search/` | setuptools project (`pyproject.toml:1-3`) |
| Whole-env lock inputs | `requirements.txt`, local wheel, `VERSION`, `uv.lock` | see `bootstrap_pkg/python_wheels.py:53-68` |

`prepare_search_wheel` reads the floor (`bootstrap_pkg/install_artifacts.py:43`),
hashes the retained package inputs (`:48-59`), and then:

```text
install_artifacts.py:60  release_manifest = root / 'vendor/install-manifest.json'
install_artifacts.py:61  if release_manifest.is_file():
install_artifacts.py:65      declared = release['artifacts']['tofu_search']
install_artifacts.py:69      artifact = root / 'vendor' / filename
install_artifacts.py:70      if (wheel_version(artifact) != declared['version']
install_artifacts.py:71              or hashlib.sha256(artifact.read_bytes()).hexdigest() != declared['sha256']):
install_artifacts.py:72          raise ValueError('Release search artifact hash/version mismatch; refusing installation')
install_artifacts.py:73      if _version(declared['version']) < _version(floor):
install_artifacts.py:74          raise ValueError('Release manifest search version is below application floor')
```

When the manifest exists it is authoritative: `suitable = [artifact]`
(`:96-99`), so other bundled wheels and the source tree are ignored. Without a
manifest, a bundled wheel at/above the floor wins, and only then is the member
built (`:94-101`).

### 1.3 What the lock contains (real read from the service checkout)

The uv requirements file is `requirements.txt` with the `tofu-search` floor line
deleted and the **absolute admitted wheel path** appended. Real tail of
`/mnt/rangehow/github-recovery-2026-11/ToFu/.tofu-install-cache/uv-requirements.txt`:

```text
wasmtime==49.0.0
/mnt/rangehow/github-recovery-2026-11/ToFu/.tofu-install-cache/search/bece27f16494445be0dad1b841b270549fc0fb8de1175435a2a042da3a674e22/tofu_search-0.12.28-py3-none-any.whl
```

The admitted-wheel receipt, `.../search/bece.../manifest.json`:

```json
{
  "schema": 1,
  "version": "0.12.28",
  "filename": "tofu_search-0.12.28-py3-none-any.whl",
  "sha256": "b9665f5f64913b1b64fd97b37422b14fde12d31b21e1fd7d1668d22b720f3017",
  "input_sha256": "bece27f16494445be0dad1b841b270549fc0fb8de1175435a2a042da3a674e22"
}
```

`prepare_python_wheels` resolves that requirements file into a wheelhouse and
writes the final lock from the **wheelhouse inventory**, not from uv's path
syntax (`install_artifacts.py:218-237`): each row is
`name==version --hash=sha256:<wheel bytes>`. Real line 92 of
`.tofu-install-cache/wheels/uv/install.lock`:

```text
tofu-search==0.12.28 --hash=sha256:b9665f5f64913b1b64fd97b37422b14fde12d31b21e1fd7d1668d22b720f3017
```

That hash is the pure vendor wheel. The wheelhouse manifest binds the lock, the
requirements digest, the target interpreter, and every wheel hash
(`.tofu-install-cache/wheels/uv/manifest.json`):

```text
requirements_sha256 e9c1ca7d99e548a21a47b5cfcda822d3ec867143791687284e942816c8f9432b
target {'machine': 'x86_64', 'platform': 'linux', 'python': 'cpython-312'}
lock_sha256 a36ef5d23fb62b9aebcf940069d0d42d0b94a61c66e12eedae768ec496965f62
wheels 111
tofu_search-0.12.28-py3-none-any.whl b9665f5f64913b1b64fd97b37422b14fde12d31b21e1fd7d1668d22b720f3017
```

Consequence: **the lock is an output, not an input.** Hand-editing its
`tofu-search` hash does not redirect the installer. `reuse` rejects a lock whose
digest differs from the wheelhouse manifest (`python_wheels.py:121-123`) and
rejects an undeclared extra wheel (`:124-126`). The input to change is the
requirements file / admitted wheel, not `install.lock`.

## 2. Is there an upgrade/reinstall entry?

| Candidate | Verdict | Evidence |
|---|---|---|
| `serverctl.py restart` / `status` / `doctor` / `prepare-frontend` | No install; lifecycle/diagnostics only | `serverctl.py:3039-3171` |
| `serverctl.py install-recovery` | Explicitly "does not install the application or its dependencies" | `serverctl.py:3173-3179` |
| `install.sh --reset-env` | Destructive full env rebuild; no search-only mode | `install.sh:190`, `:245`, `:905-925` |
| `install.sh` re-run | Creates a fresh env and atomically selects it; never reuses `uv.YJliUc` | `install.sh:930-936`, `install_transaction.py:32-63` |
| In-app Update (`lib/self_update`) | `git pull`, then `pip install -r requirements.txt` only when requirements changed; index-based, floor already satisfied is a no-op | `lib/self_update/_requirements.py:43-50`, `:78-84` |
| Boot repair (`bootstrap.py` / `bootstrap_pkg.install`) | `pip install -r requirements.txt` from the index; no vendor/lock artifact | `bootstrap_pkg/install.py:207`, `launcher.py:378-390` |
| Edit `install.lock` | Fail-closed: lock hash and wheel inventory are bound to the wheelhouse manifest | `python_wheels.py:107-127` |

There is no `--only-search`, `--reinstall-search`, or equivalent flag in the
installer's option list (`install.sh:170-200`). **No existing entry reinstalls
only the search wheel into the selected environment.**

## 3. Can the existing installer install the built wheel?

### 3.1 Rehearsal: the release-manifest slot admits it

The native wheel is
`/tmp/native-wheel/tofu_search-0.12.28-cp310-abi3-manylinux_2_34_x86_64.whl`:
905,934 bytes, sha256
`86d10d66705d84b77a5f75ece1727d26ad34cefd3c021dbc77a4ac2bdbecbb53`,
metadata `Name: tofu-search`, `Version: 0.12.28`, `Requires-Python: >=3.10`,
91 Python files byte-identical to `packages/tofu-search` at this worktree's
HEAD, and one member `tofu_search/_native.abi3.so` (1,578,840 bytes).

A scratch root with the checkout's `requirements.txt`, its
`packages/tofu-search` source, and a `vendor/` manifest declaring the native
wheel was fed to the installer's own CLI:

```text
$ PYTHONPATH=$PWD .venv/bin/python3 -m bootstrap_pkg.install_artifacts \
    --root "$ROOT" --python "$PWD/.venv/bin/python3"
.../search/084cf03cc54181a77bf3db5598228b508bc129b363286a44f8f1c957970b7122/tofu_search-0.12.28-cp310-abi3-manylinux_2_34_x86_64.whl

$ sha256sum <that path>
86d10d66705d84b77a5f75ece1727d26ad34cefd3c021dbc77a4ac2bdbecbb53
```

The receipt written by the gate:

```json
{
  "schema": 1,
  "version": "0.12.28",
  "filename": "tofu_search-0.12.28-cp310-abi3-manylinux_2_34_x86_64.whl",
  "sha256": "86d10d66705d84b77a5f75ece1727d26ad34cefd3c021dbc77a4ac2bdbecbb53",
  "input_sha256": "084cf03cc54181a77bf3db5598228b508bc129b363286a44f8f1c957970b7122"
}
```

Negative control (manifest sha256 tampered): the gate refuses before any cache
write:

```text
ValueError: Release search artifact hash/version mismatch; refusing installation
```

Selection control (native and pure wheels present, **no** manifest): the pure
wheel wins, so a new wheel in `vendor/` alone is not enough:

```text
.../search/660c21652506fab236d290bb0e70fb9f4764e786efeb8b004450bd66f45a5e73/tofu_search-0.12.28-py3-none-any.whl
```

The existing test suite pins this behavior:
`tests/installer/test_install_transaction.py:226-238`
(`test_release_manifest_requires_exact_version_and_hash`). Focused run:

```text
35 passed, 1 skipped
```

(`tests/installer/test_install_transaction.py`,
`tests/installer/test_python_wheels.py`,
`tests/installer/test_python_wheel_release.py`.)

### 3.2 The source-build path cannot produce the native wheel

`build_search_wheel` runs `uv build <member>` or `pip wheel <member>`
(`install_artifacts.py:123-136`). The member's build backend is setuptools
(`packages/tofu-search/pyproject.toml:1-3`), which does not declare the
extension. An experiment that copied `_native.abi3.so` into
`packages/tofu-search/tofu_search/` and built the member produced:

```text
wheel: tofu_search-0.12.28-py3-none-any.whl 335642
native-related: ['tofu_search/_native_kernels.py']
total members: 97
```

No `.so` member. Native requires the separate maturin builder
`packages/tofu-search/rust/scripts/build_wheel.py`, which the release/installer
build path does not call. Therefore the installer can only get the extension as
a **prebuilt artifact in the release slot**.

### 3.3 The release slot is platform-global

`prepare_search_wheel` never checks wheel tags. It selects the manifest-declared
file regardless of the target interpreter (`install_artifacts.py:60-99`); the
only `_compatible` check is for whole-wheelhouse bundle reuse
(`python_wheels.py:119`). `install.sh` runs on Linux and macOS, and the desktop
workflow installs `vendor/tofu_search-*.whl` on Windows and macOS runners
(`.github/workflows/build-desktop.yml:404-405`, `:783-784`, `:1027-1028`).

The native wheel is `cp310-abi3-manylinux_2_34_x86_64` only. Putting it in the
single `vendor/` manifest would make every other platform select an
incompatible wheel. **It must not be committed to `main` without a per-platform
release-artifact mechanism.** That mechanism does not exist today; adding one is
a release-engineering change, not a placement of this file.

### 3.4 What the wheel changes

The native wheel's 91 `.py` files are byte-identical to the checkout source at
this worktree's HEAD, but six of them differ from the installed pure 0.12.28
wheel:

```text
tofu_search/_native_kernels.py
tofu_search/config.py
tofu_search/search/diagnostics.py
tofu_search/search/engines/bing.py
tofu_search/search/orchestrator.py
tofu_search/search/quality.py
```

The four kernel modules themselves (`lexical.py`, `passages.py`,
`search/dedup.py`, `search/rerank.py`) are unchanged. Installing the wheel is
therefore "add the extension + move five non-native modules to current `main`",
not "add one `.so`". The owner should decide whether that same-version content
update is acceptable.

### 3.5 Route A — canonical installer, full environment

Use this when a repeatable, installer-transaction deployment matters more than
blast radius. It is **not** a search-only reinstall: it creates a new env,
re-resolves the dependency set (the new wheel changes the requirements digest, so
the old wheelhouse is not reused), and runs the whole install tail.

Preconditions:

- Run from the shared checkout (owner/shared-checkout process): workspace
  isolation refuses this Worker's writes there (`workspace_delivery.py:1127-1146`,
  `:1149-1171`; `docs/contracts/TOOL_EXECUTION_POLICY.md:1220-1230`). The literal
  refusal this Worker received for the service path is recorded in
  `docs/evidence/native-service-install-20261127/README.md`.
- No installer running: `../.ToFu.install-lock` must be absent
  (`install.sh:531-540`).
- Network for the dependency re-resolution, or a matching local bundle.
- The native wheel's sha256 must be
  `86d10d66705d84b77a5f75ece1727d26ad34cefd3c021dbc77a4ac2bdbecbb53`.

Input changes (temporary; do not commit — see 3.3):

1. Place `tofu_search-0.12.28-cp310-abi3-manylinux_2_34_x86_64.whl` in `vendor/`.
2. Point `vendor/install-manifest.json` at it (same version, new filename and
   sha256). No version bump is required: the manifest accepts the same version
   with a different hash, and 0.12.28 satisfies the floor.
3. Leave the pure wheel in place; the manifest is authoritative for admission.
   (Other build paths that glob `vendor/tofu_search-*.whl` would see both, which
   is one more reason not to commit this state.)

Record rollback state first:

```sh
cd /mnt/rangehow/github-recovery-2026-11/ToFu
cp .tofu_env.json /tmp/tofu-env-before.json
cp .env /tmp/tofu-env-before.env        # if it exists
sha256sum /tmp/native-wheel/tofu_search-0.12.28-cp310-abi3-manylinux_2_34_x86_64.whl
```

Run the installer:

```sh
./install.sh --no-update --no-launch --non-interactive --skip-playwright
```

Expected on success:

- a new `.tofu-envs/uv.XXXXXX` directory;
- `.tofu_env.json` now points at it (`install_transaction.py:32-63`);
- its `site-packages/tofu_search/_native.abi3.so` exists;
- a fresh process of that interpreter reports the four kernels native (section
  5.2).

Rollback:

- Before a restart: restore `/tmp/tofu-env-before.json` to `.tofu_env.json`
  (and `.env` if the installer changed it). The old `uv.YJliUc` is preserved;
  `commit()` never deletes the previous environment, and `discard_candidates`
  only removes candidates created by the current run (`install_transaction.py:66-105`).
- After a restart: restore the same pointer and restart again.
- Alternatively, restore the vendor inputs and re-run the installer; that is
  canonical but creates yet another environment.

Not executed end-to-end here: the full run rebuilds the environment and
downloads the dependency set. The admission step, the lock shape, the refusal
controls, and the focused installer tests were executed; the full run is the
owner's action.

### 3.6 Route B — minimal in-place, package-manager primitive

Use this when the goal is "this host now, smallest reversible change". It is the
uv analogue of the installer's conda per-package search install
(`install.sh:2241`), but it is **not an installer transaction**: no lock update,
no receipt, no environment swap. It is still package management, not a file copy.

Preconditions:

- Run from the shared checkout (owner/shared-checkout process; same isolation
  boundary as Route A).
- The wheel's sha256 must match the recorded build.
- `uv` 0.13.9 (`uv --version`).

Steps:

```sh
cd /mnt/rangehow/github-recovery-2026-11/ToFu
W=/tmp/native-wheel/tofu_search-0.12.28-cp310-abi3-manylinux_2_34_x86_64.whl
sha256sum "$W"   # expect 86d10d66705d84b77a5f75ece1727d26ad34cefd3c021dbc77a4ac2bdbecbb53
uv pip install \
  --python .tofu-envs/uv.YJliUc/bin/python \
  --no-deps --reinstall-package tofu-search "$W"
```

Dry-run from this investigation (no write):

```text
Using Python 3.12.16 environment at: .../.tofu-envs/uv.YJliUc
Resolved 1 package in 2ms
Would download 1 package
Would uninstall 1 package
Would install 1 package
 - tofu-search==0.12.28
 + tofu-search @ file:///tmp/native-wheel/tofu_search-0.12.28-cp310-abi3-manylinux_2_34_x86_64.whl
```

The dry-run proves the `cp310-abi3-manylinux_2_34_x86_64` wheel is accepted by
the 3.12.16 interpreter's tags and that only `tofu-search` is uninstalled and
reinstalled. `uv 0.13.9` also accepts `--force-reinstall` as an alias (verified
by dry-run), but `--reinstall-package` is the documented spelling.

Rollback (also dry-run verified):

```sh
uv pip install \
  --python .tofu-envs/uv.YJliUc/bin/python \
  --no-deps --reinstall-package tofu-search \
  vendor/tofu_search-0.12.28-py3-none-any.whl
```

The pure vendor wheel's 91 `.py` files are byte-identical to the installed
package (verified: 91 wheel files, 0 differing, 0 disk-only; no
`_native.abi3.so`), so package files return to the exact pre-install bytes. The
`dist-info` may record a `direct_url.json` pointing at the direct wheel; that is
metadata only. A later `install.sh` run creates a fresh environment and
supersedes this in-place state either way.

## 4. Owner decision vs owner action

| Item | Kind | Why |
|---|---|---|
| Write the shared checkout / service env | **Action** (permission boundary) | Workspace isolation refuses this Worker; only a process started from the shared checkout can write. This is not a decision. |
| Choose Route A vs Route B | **Decision** | Route A is atomic and installer-owned but rebuilds the env and temporarily changes a release input; Route B is minimal but is not an installer transaction. |
| Accept the five non-native module updates in the wheel | **Decision** | The wheel is current `main`, not pure 0.12.28 + `.so`. |
| Commit a Linux-only wheel to `vendor/` on `main` | **Decision** (release semantics) | The slot is platform-global; it would break macOS/Windows. |
| Restart the service | **Decision + action** | The Worker is forbidden to restart; until then the live process keeps `native = None`. |
| Run the chosen install command | **Action** | Owner/shared-checkout process only. |
| Post-restart `/proc` and probe checks | **Action** | Read-only verification. |

Recommended default if the owner wants this host now: **Route B**, because it is
one command, one-command rollback, and does not touch the release slot. Schedule
the per-platform release-artifact work separately if native search should become
the installer default.

## 5. Before/after proof, and what each check actually proves

### 5.1 Before (real state of the service checkout)

```text
$ PIDS=$(ps -eo pid=,args= | awk '/\/\.tofu-envs\/uv\.YJliUc\/bin\/python/ && !/awk/ {print $1}')
$ echo $PIDS
254154 4000235 4000236 4000237 4000245 4000965 4001173 4001181 4001415 4041214
$ for p in $PIDS; do grep -q 'tofu_search/_native' /proc/$p/maps && echo "$p native" || echo "$p none"; done
254154 none
4000235 none
4000236 none
4000237 none
4000245 none
4000965 none
4001173 none
4001181 none
4001415 none
4041214 none
$ ps -eo pid=,lstart=,args= | awk '/server\.py/ && !/awk/'
4000237 Fri Nov 27 03:52:10 2026 .../.tofu-envs/uv.YJliUc/bin/python server.py
```

Fresh process of the service interpreter (not the live server):

```text
service interpreter: 3.12.16
tofu_search: .../uv.YJliUc/lib/python3.12/site-packages/tofu_search/__init__.py
version: 0.12.28
native: None
four native: False False False False
```

Installed package vs the pure vendor wheel: 91 wheel `.py` files, 0 differing,
0 disk-only; `_native.abi3.so` absent. The environment is exactly the pre-native
0.12.28 state.

`serverctl.py status --json` currently reports `applicationReachable: true`,
`lastRestart.workerPid: 4000237`, `executionService.pid: 4000236`.

### 5.2 After install, before restart: environment proof, not deployment

A fresh process of the same interpreter must report:

```text
service interpreter: 3.12.16
_native: .../site-packages/tofu_search/_native.abi3.so
native: <module 'tofu_search._native' ...>
four native: True True True True
oracles kept: True True True True
```

This proves the **installed artifact and interpreter**. It does **not** prove the
running server uses it: a process that imported `tofu_search` before the install
still has `native = None`, because the binding is import-time
(`_native_kernels.py:25-31`; `lexical.py:152-156`; `passages.py:196-198`;
`search/dedup.py:289-291`; `search/rerank.py:237-239`).

### 5.3 After restart: live deployment proof

```sh
cd /mnt/rangehow/github-recovery-2026-11/ToFu
ENV_PY=.tofu-envs/uv.YJliUc/bin/python
PID=$(./$ENV_PY serverctl.py status --json \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["lastRestart"]["workerPid"])')
echo "worker pid: $PID"
grep -m1 'tofu_search/_native.abi3.so' /proc/$PID/maps \
  || { echo 'FAIL: native extension is not mapped in the live worker'; exit 1; }
```

Expected: one mapped line naming the site-packages
`tofu_search/_native.abi3.so`. This is the decisive check: it reads the live
process's address space, not a probe process. `serverctl status --json` is
preferred over `ps` guessing because it names the manager-observed worker PID.

Then combine with the fresh-process four-kernel identity check from 5.2:
`/proc` proves the `.so` is mapped into the live worker; the import-time binding
in the cited lines proves the four public names use it when the module imported.
Run the check once per process that actually imports `tofu_search`; do not
require every service-env PID (an execution host that never runs search may not
map it).

Service log: there is **no native-selection log line**. `_native_kernels.py` has
no logger, and `search/diagnostics.py` has no native field. A post-restart
`tofu_search.search.orchestrator` line in `logs/app.log` only corroborates that
the process executed search; it is not native proof. Do not claim one.

### 5.4 The distinction to keep

| Evidence | Proves |
|---|---|
| Rehearsal copy with `.so`: four native | The artifact behaves as built. |
| Fresh service-interpreter process after install: four native | The environment is installed correctly. |
| `/proc/<live-worker-pid>/maps` contains the `.so` | The running server has the extension deployed. |
| `logs/app.log` search line | The process executed search (corroboration only). |

"Measured" is the first two rows. "Deployed" is the third. The task requirement
"not measured as deployed" is exactly this boundary.

## 6. Constraints honored

- No write to the service environment or shared checkout; every rehearsal used a
  task-owned scratch root and was removed.
- No `PYTHONPATH`, `.pth`, unzip, ownership, or permission change; no new
  switch, threshold, or install mechanism.
- No service restart and no install command against the service env (only
  `uv ... --dry-run`).
- The artifact gate, lock generation, refusal controls, and focused installer
  tests were exercised; the full installer run and post-restart live check are
  explicitly left to the owner.

## Appendix: commands used

```sh
# admission rehearsal (scratch root, removed)
PYTHONPATH=$PWD .venv/bin/python3 -m bootstrap_pkg.install_artifacts \
  --root "$ROOT" --python "$PWD/.venv/bin/python3"

# focused installer tests
PYTHONPATH=$PWD .venv/bin/python3 -m pytest -q -p no:cacheprovider \
  tests/installer/test_install_transaction.py \
  tests/installer/test_python_wheels.py \
  tests/installer/test_python_wheel_release.py

# no-write install/rollback shape
uv pip install --python <env>/bin/python --no-deps \
  --reinstall-package tofu-search --dry-run <wheel>

# live state
ps -eo pid=,args= | awk '/\.tofu-envs\/uv\.YJliUc\/bin\/python/ && !/awk/ {print $1}'
grep -m1 'tofu_search/_native.abi3.so' /proc/<pid>/maps
```
