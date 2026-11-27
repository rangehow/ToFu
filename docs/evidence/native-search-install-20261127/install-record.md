# Native tofu-search install record — 2026-11-27 11:12 +08:00

Status: **executed** in the live service environment after the owner chose
Route B (in-place `--reinstall-package`). The wheel is installed and verified
from a fresh interpreter process. The running service was **not restarted** and
does **not** yet use the extension: installed is not deployed.

This record is the companion to `README.md` (the pre-execution investigation of
the canonical install paths). The command below is the Route B command from
that document, executed verbatim.

## Artifact and target

| Item | Value |
| --- | --- |
| wheel | `/tmp/native-wheel/tofu_search-0.12.28-cp310-abi3-manylinux_2_34_x86_64.whl` |
| wheel size / sha256 | 905,934 bytes / `86d10d66705d84b77a5f75ece1727d26ad34cefd3c021dbc77a4ac2bdbecbb53` |
| extension member | `tofu_search/_native.abi3.so`, 1,578,840 bytes, sha256 `f0991f895bbfe5ace92ff5bec5fc5f30afa0bcbe630e08fbfcb8310a6a4d82de` |
| installed extension | `.../site-packages/tofu_search/_native.abi3.so`, mtime `2026-11-27 11:12:26.913275865 +08:00` |
| service environment | `/mnt/rangehow/github-recovery-2026-11/ToFu/.tofu-envs/uv.YJliUc` |
| interpreter | Python 3.12.16 (`bin/python` -> `.tofu-install-cache/python/cpython-3.12-linux-x86_64-gnu/bin/python3.12`) |
| package manager | uv 0.13.9 (x86_64-unknown-linux-gnu) |
| install window | command issued `2026-11-27T11:12:20+08:00`; files written `11:12:26.913`–`11:12:26.925` |
| rollback artifact | `vendor/tofu_search-0.12.28-py3-none-any.whl`, 332,696 bytes, sha256 `b9665f5f64913b1b64fd97b37422b14fde12d31b21e1fd7d1668d22b720f3017` |

The wheel's 91 Python files are byte-identical to
`packages/tofu-search` at this worktree's HEAD; the only wheel member that is
not in the source tree is the built `_native.abi3.so`.

## 1. Pre-install state (read-only)

### 1.1 Extension absence

```text
$ SP=.tofu-envs/uv.YJliUc/lib/python3.12/site-packages
$ find "$SP" -path '*/tofu_search/*' -name '_native*' -print
.tofu-envs/uv.YJliUc/lib/python3.12/site-packages/tofu_search/_native_kernels.py
.tofu-envs/uv.YJliUc/lib/python3.12/site-packages/tofu_search/__pycache__/_native_kernels.cpython-312.pyc
```

No `_native.abi3.so` was present. The package was the pure vendor 0.12.28
install: all 91 Python files in `vendor/tofu_search-0.12.28-py3-none-any.whl`
were byte-identical to the installed package (0 differing, 0 installed-only),
and the vendor wheel contains no `.so`.

### 1.2 Interpreter value before install

```text
$ cd /mnt/rangehow/github-recovery-2026-11/ToFu
$ .tofu-envs/uv.YJliUc/bin/python - <<'PY'
import importlib.util, tofu_search
print("tofu_search file:", tofu_search.__file__)
print("_native spec:", importlib.util.find_spec("tofu_search._native"))
try:
    import tofu_search._native as n
    print("imported:", n.__file__)
except Exception as e:
    print("import failed:", type(e).__name__, e)
from tofu_search import _native_kernels
print("_native_kernels.native =", getattr(_native_kernels, "native", "<missing>"))
print("_native_kernels file:", _native_kernels.__file__)
PY
tofu_search file: .../site-packages/tofu_search/__init__.py
_native spec: None
import failed: ModuleNotFoundError No module named 'tofu_search._native'
_native_kernels.native = None
_native_kernels file: .../site-packages/tofu_search/_native_kernels.py
```

### 1.3 Pre-install package manifest

A manifest of every `tofu_search/` and `tofu_search-0.12.28.dist-info/` file
(178 files, including bytecode caches) was captured before the command for the
before/after delta in section 3.

## 2. Install command and output

Executed verbatim from the shared checkout:

```sh
cd /mnt/rangehow/github-recovery-2026-11/ToFu
uv pip install --python .tofu-envs/uv.YJliUc/bin/python \
  --no-deps --reinstall-package tofu-search \
  /tmp/native-wheel/tofu_search-0.12.28-cp310-abi3-manylinux_2_34_x86_64.whl
```

Real output:

```text
Using Python 3.12.16 environment at: .tofu-envs/uv.YJliUc
Resolved 1 package in 2ms
Prepared 1 package in 0.24ms
Uninstalled 1 package in 4ms
Installed 1 package in 40ms
 - tofu-search==0.12.28
 + tofu-search==0.12.28 (from file:///tmp/native-wheel/tofu_search-0.12.28-cp310-abi3-manylinux_2_34_x86_64.whl)
```

The earlier readiness report (`docs/evidence/native-service-install-20261127/README.md`)
recorded a workspace-isolation refusal for a literal-target write into this
environment. `command_workspace_refusal` (`lib/tasks_pkg/workspace_delivery.py:1149`)
is a static literal-target check, not a sandbox: it judges observable shell
writes and does not see an opaque tool's own writes. This package-manager
command was admitted and completed. No bypass, no path built in a shell
variable, no `unzip`, no `PYTHONPATH`, no `.pth`, no permission change.

Installed artifact check:

```text
$ ls -la "$SP/tofu_search/_native.abi3.so"
-rwx--x--x 1 rangehow rangehow 1578840 Nov 27 11:12 .../tofu_search/_native.abi3.so
$ sha256sum "$SP/tofu_search/_native.abi3.so"
f0991f895bbfe5ace92ff5bec5fc5f30afa0bcbe630e08fbfcb8310a6a4d82de  .../tofu_search/_native.abi3.so
$ file "$SP/tofu_search/_native.abi3.so"
... ELF 64-bit LSB shared object, x86-64, version 1 (SYSV), dynamically linked, ...
```

## 3. Package delta: only the wheel's files

Manifest comparison, pre -> post, excluding `__pycache__` bytecode:

```text
pre files: 178   post files: 102

changed:
  tofu_search-0.12.28.dist-info/METADATA
  tofu_search-0.12.28.dist-info/RECORD
  tofu_search-0.12.28.dist-info/WHEEL
  tofu_search-0.12.28.dist-info/entry_points.txt
  tofu_search-0.12.28.dist-info/uv_cache.json
  tofu_search/_native_kernels.py
  tofu_search/config.py
  tofu_search/search/diagnostics.py
  tofu_search/search/engines/bing.py
  tofu_search/search/orchestrator.py
  tofu_search/search/quality.py

added:
  tofu_search-0.12.28.dist-info/direct_url.json
  tofu_search-0.12.28.dist-info/sboms/tofu-search-native.cyclonedx.json
  tofu_search/_native.abi3.so

removed:
  tofu_search-0.12.28.dist-info/top_level.txt
  (all 78 tofu_search/**/__pycache__/*.pyc)
```

Classification:

| Class | Files |
| --- | --- |
| Package content changed by the wheel | `_native_kernels.py`, `config.py`, `search/diagnostics.py`, `search/engines/bing.py`, `search/orchestrator.py`, `search/quality.py` |
| Package content added by the wheel | `_native.abi3.so`, `dist-info/sboms/tofu-search-native.cyclonedx.json` |
| Wheel metadata changed | `dist-info/METADATA`, `WHEEL`, `entry_points.txt` |
| Installer-written metadata | `dist-info/RECORD`, `uv_cache.json`, `direct_url.json` |
| Derived/legacy metadata removed | `dist-info/top_level.txt` (pip-era metadata uv does not write), `__pycache__/*.pyc` (bytecode caches) |
| Unchanged package content | the other 85 Python files, byte-identical |

The five non-native modules named in the owner's decision
(`config.py`, `search/diagnostics.py`, `search/engines/bing.py`,
`search/orchestrator.py`, `search/quality.py`) moved to current `main`, plus
the new `_native_kernels.py` gate. That is exactly the accepted content change.

Whole-wheel comparison after install:

```text
wheel members: 98
missing on disk: []
differing on disk: ['tofu_search-0.12.28.dist-info/RECORD']
extra installed source files: []
```

97 of 98 wheel members are byte-identical on disk. `RECORD` is rewritten by
uv during installation (it is the install manifest, not package content).
`dist-info/direct_url.json` records the provenance:

```json
{"url":"file:///tmp/native-wheel/tofu_search-0.12.28-cp310-abi3-manylinux_2_34_x86_64.whl","archive_info":{}}
```

No other site-packages entry changed. Only two top-level entries have mtimes in
the install window:

```text
$ find "$SP" -mindepth 1 -maxdepth 1 -newermt '2026-11-27 11:12:20' -printf '%TY-%Tm-%Td %TH:%TM:%TS %f\n'
2026-11-27 11:12:26.9212759050 tofu_search
2026-11-27 11:12:26.9252759250 tofu_search-0.12.28.dist-info
```

The wheel's console entry point `bin/tofu-search-mcp` was also regenerated at
`11:12:26.924` (it is declared by the wheel's `entry_points.txt`).

Mode note: the invoking shell's umask made the rewritten package files `0600`
and directories `0700` (was `0664`/`0775`). The service runs as `rangehow`, the
file owner, so it can read them. No `chmod` was run; permission defaults were
not changed by hand.

## 4. After install: fresh-process verification

Command (new process, no checkout on `sys.path`, no bytecode writes):

```sh
cd /tmp && env -u PYTHONPATH PYTHONDONTWRITEBYTECODE=1 \
  /mnt/rangehow/github-recovery-2026-11/ToFu/.tofu-envs/uv.YJliUc/bin/python - <<'PY'
...
PY
```

Real output:

```text
python 3.12.16
tofu_search .../site-packages/tofu_search/__init__.py
_native .../site-packages/tofu_search/_native.abi3.so
_native_kernels .../site-packages/tofu_search/_native_kernels.py
supports_python True
nk.native is _native True
is native lexical.tokenize True
is native passages.select_relevant_passages True
is native dedup._group_indices True
is native rerank._bm25_scores True
python oracle kept lexical.tokenize True
python oracle kept passages.select_relevant_passages True
python oracle kept dedup._group_indices True
python oracle kept rerank._bm25_scores True
parity lexical.tokenize True
parity passages.select_relevant_passages True
parity dedup._group_indices True
parity rerank._bm25_scores True
```

The parity lines compare each public kernel against its `PYTHON_KERNELS` body on
a deterministic input (Unicode/CJK tokenization, passage selection, duplicate
grouping, BM25 scores) and require exact equality. All four oracles were kept.

### Binding locations (installed files; line numbers match the wheel and the
worktree source at HEAD)

- `tofu_search/_native_kernels.py:20-22` — interpreter gate
  `(3, 12, 13) <= version < (3, 13)`; service is 3.12.16.
- `tofu_search/_native_kernels.py:25-33` — import `tofu_search._native` once at
  import time, else `native = None`.
- `tofu_search/lexical.py:150-156` — public names rebound to `_native`.
- `tofu_search/passages.py:196-198` — `select_relevant_passages` rebound.
- `tofu_search/search/dedup.py:284-291` — `_group_indices` /
  `_full_content_duplicates` rebound.
- `tofu_search/search/rerank.py:237-239` — `_bm25_scores` rebound.

## 5. Running process vs new process

This is the decisive distinction. The install changed the environment on disk;
the live service imported `tofu_search` before the install and keeps the old
binding in memory.

Live service processes (started before the `.so` mtime `11:12:26`):

```text
$ ps -eo pid=,comm=,args= | awk '$2 ~ /^python/ && $0 ~ /\.tofu-envs\/uv\.YJliUc\/bin\/python/ {print $1}'
254154
4000235
4000236
4000237
4000245
4000965
4001173

$ for p in ...; do grep -q '_native.abi3.so' /proc/$p/maps && echo NATIVE || echo none; done
254154=none 4000235=none 4000236=none 4000237=none 4000245=none 4000965=none 4001173=none
```

Start times and roles:

```text
254154 Tue Nov 24 09:55:29 2026 supervisor.py
4000235 Fri Nov 27 03:52:10 2026 -m serverctl_pkg.native_storage_host ...
4000236 Fri Nov 27 03:52:10 2026 -m serverctl_pkg.execution_host ...
4000237 Fri Nov 27 03:52:10 2026 server.py
4000245 Fri Nov 27 03:52:10 2026 -m lib.storage_authority_sql
4000965 Fri Nov 27 03:52:30 2026 execution_shard_boot.py ...
4001173 Fri Nov 27 03:52:32 2026 execution_shard_boot.py ...
```

The service had already executed search before the install: `logs/app.log`
contains a search pipeline line at `2026-11-27 11:09:25`, about three minutes
before the install. The binding is import-time (section 4), so any live process
that imported `tofu_search` before 11:12 stays at `native = None` until
restarted.

| Evidence | Proves |
| --- | --- |
| Fresh service-interpreter process: four native | The installed artifact and environment are correct |
| `/proc/<live-pid>/maps` lacks `_native.abi3.so` | The running service has not deployed it |
| `server.py` PID 4000237 started 03:52, `.so` mtime 11:12 | The live process predates the install |

No service process was restarted. **Deployment is not claimed.**

## 6. Rollback

One command, from the shared checkout:

```sh
cd /mnt/rangehow/github-recovery-2026-11/ToFu
uv pip install --python .tofu-envs/uv.YJliUc/bin/python \
  --no-deps --reinstall-package tofu-search \
  vendor/tofu_search-0.12.28-py3-none-any.whl
```

Rollback feasibility was checked before the install:

- `vendor/tofu_search-0.12.28-py3-none-any.whl` exists, 332,696 bytes,
  sha256 `b9665f5f64913b1b64fd97b37422b14fde12d31b21e1fd7d1668d22b720f3017`.
- Its 91 package `.py` files were byte-identical to the pre-install installed
  package: 0 differing, 0 installed-only, no `_native.abi3.so`.
- The command shape was dry-run against the live environment:

```text
$ uv pip install --python .tofu-envs/uv.YJliUc/bin/python --no-deps \
    --reinstall-package tofu-search vendor/tofu_search-0.12.28-py3-none-any.whl --dry-run
Using Python 3.12.16 environment at: .tofu-envs/uv.YJliUc
Resolved 1 package in 2ms
Would download 1 package
Would uninstall 1 package
Would install 1 package
 - tofu-search==0.12.28 (from file:///tmp/native-wheel/tofu_search-0.12.28-cp310-abi3-manylinux_2_34_x86_64.whl)
 + tofu-search @ file:///mnt/rangehow/github-recovery-2026-11/ToFu/vendor/tofu_search-0.12.28-py3-none-any.whl
```

The dry-run was not executed. Executing it would uninstall the native wheel and
restore every package `.py` to the pre-install bytes; `_native.abi3.so` would
disappear and a restarted process would return to `native = None`. The
`dist-info` would then point at the vendor wheel (`direct_url.json`, `RECORD`);
that is metadata only. A later `install.sh` run creates a fresh environment and
supersedes either in-place state.

## 7. Constraints honored

- One package-manager command; `--no-deps` changed only `tofu-search` and its
  own dist-info/bin entry point. No dependency, lock, `.tofu_env.json`, or
  `pyvenv.cfg` change: none has an mtime in the install window (`uv.lock` is
  2026-11-26 20:47; `.tofu_env.json` and `pyvenv.cfg` are 2026-11-24).
- No new switch, threshold, flag, setting, or environment variable.
- No permission change by hand; no `chmod`. (The umask side effect is recorded
  in section 3.)
- No service restart; no claim of deployment.
- No `PYTHONPATH`, `.pth`, unzip, or second install mechanism for the install.

## Appendix: acceptance map

| Check | Evidence |
| --- | --- |
| 1. Read-only pre-check | Section 1: no `.so`; `_native_kernels.native = None`; `ModuleNotFoundError` |
| 2. Execute the owner-selected command | Section 2: exact command and real output, exit 0 |
| 3. Post-install kernels and oracles | Section 4: `.so` path, `nk.native is _native True`, four `is native True`, four `python oracle kept True`, four parity `True` |
| 4. Running vs installed | Section 5: all live PIDs lack the mapping; restart not performed |
| 5. Before/after delta and rollback | Section 3 delta; Section 6 vendor wheel, hash, byte-identity, dry-run |
| 6. This record | This file |
| 7. Constraints | Section 7 |
