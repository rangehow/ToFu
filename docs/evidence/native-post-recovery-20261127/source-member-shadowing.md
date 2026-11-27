# Root cause: the serving process imports the source member, not the wheel

Follow-up to `live-trigger.md` and `loader-contract.md`. No network request was
issued. This record identifies why no process ever mapped the extension, corrects
an earlier claim about what a restart alone proves, and lands the minimal fix.

## 1. Root cause (real code, real checkout)

`server.py:281-289` (before this change) prepended the monorepo member whenever
the directory existed:

```python
_TOFU_SEARCH_PATH = os.environ.get('TOFU_SEARCH_PATH', '').strip()
if not _TOFU_SEARCH_PATH:
    _TOFU_SEARCH_PATH = os.path.join(_PROJ_DIR, 'packages', 'tofu-search')
if _TOFU_SEARCH_PATH and os.path.isdir(_TOFU_SEARCH_PATH):
    sys.path.insert(0, _TOFU_SEARCH_PATH)
    _APPLICATION_IMPORT_ROOTS.append(_TOFU_SEARCH_PATH)
```

The comment said "when it is not pip-installed", but the condition never checked
that. The member exists in every checkout and contains no `_native.abi3.so`
(build output), so `tofu_search` resolved to the member and
`_native_kernels` took its `ModuleNotFoundError` branch silently.

Observed on the live checkout with the service interpreter, fresh process:

```text
# before (member prepended, as the old server.py did)
package=…/ToFu/packages/tofu-search/tofu_search/__init__.py
native_is_none=True

# after (helper declines the member because the distribution is installed)
fallback_chosen=''
package=…/uv.YJliUc/lib/python3.12/site-packages/tofu_search/__init__.py
native_is_none=False
```

Smoke evidence that the running service really imports the member: the member's
own bytecode cache exists
(`packages/tofu-search/tofu_search/__pycache__/_native_kernels.cpython-312.pyc`,
written 2026-11-27 11:22 local) while `site-packages/tofu_search` has **no**
`__pycache__` at all.

This supersedes the earlier synthetic hypothesis: a pinned-source shadow was
shown to be possible, but the live checkout has no root-level `tofu_search`; the
member prepend in `server.py` is the actual and unconditional path.

## 2. Fix and verification

New owner `lib/runtime/tofu_search_source.search_source_path(project_dir, *,
explicit='', installed=None)`: an operator-named tree always wins, the member is
used only when `tofu_search` is **not** importable, and `importlib.util.find_spec`
probes without importing. `server.py` now calls it.

```text
tests/startup/test_tofu_search_source_fallback.py
  installed distribution keeps the member out of sys.path      passed
  missing installation keeps the source checkout working       passed
  explicit override still wins                                 passed
  absent member names nothing                                  passed
  production probe (skipped here: dev bridge has no install)   skipped
4 passed, 1 skipped
neighbors: test_startup_stdcxx_forensics + test_production_startup_boundary
13 passed, 5 skipped
```

Fallback semantics are unchanged: a source-only checkout still resolves
`tofu_search` from the member, and an import failure still raises exactly as
before.

## 3. Correction: a restart alone does not produce the backend record

Measured in one clean process with a capture handler at INFO (dev interpreter
3.12.2, so the classification itself is visible):

```text
A before any import                       lines=0  tofu_search loaded=False
A after `import lib.tasks_pkg.handlers`   lines=0  tofu_search loaded=False
B after `import tofu_search`              lines=1  tofu_search loaded=True
C after `lexical.tokenize(...)`           lines=1
RECORD: [NativeKernels] backend=python reason=unsupported-interpreter
        interpreter=3.12.2 extension=None
```

`lib/tasks_pkg/handlers/__init__.py:59` imports the search **handlers**, but
`_handlers.py` does not import `_core` at module level; `_core.py:25` (which does
`from tofu_search import …`) is imported lazily on the first search/fetch. So:

- **precondition**: the record appears once per process, at the first import of
  `tofu_search` in that process — i.e. on the first search/fetch (or any other
  capability that calls `ensure_search_runtime()`), **not** at startup;
- the earlier statement "ship it, restart, read the startup line, no query
  needed" was wrong and is withdrawn; one ordinary search/fetch is required
  after restart before any record exists;
- A/B/C each emit at most one line; repeated imports do not add lines
  (`sys.modules`), and a fork inherits the parent's already-imported module
  without re-emitting, so a shard that forks after import is silent — read the
  line from the process that actually imported, not from its children.

## 4. What the record can and cannot classify

- `reason=loaded` with `extension=<path>` — the process imported the extension;
  the path is `native.__file__`, the file the loader actually opened, so it maps
  the real `.so` (symlinks resolved by the loader). This is **load**, not
  bindings and not invocation.
- `reason=extension-absent` — the resolved package has no `_native` module
  (source member or pure wheel). This is exactly the state the root cause above
  produced.
- `reason=unsupported-interpreter` — 3.12.0–3.12.12 and other minors.
- ABI/linkage or permission failures are **not** classified by this line: a
  present-but-unloadable extension raises `ImportError`, which is re-raised
  (not caught by the `ModuleNotFoundError` branch), so no record is written and
  the existing loud failure plus `_linkage_diagnostic` path applies. No failure
  changes the fallback: Python is used only for the absent/unsupported cases,
  exactly as before.

Cost and privacy: one INFO line per importing process, no user data, no query
text; it contains a filesystem path, so it belongs to ordinary operational logs
(alongside the paths already logged at startup) and will appear in support
bundles that include `app.log`. If a deployment treats install paths as
sensitive, log only `os.path.basename` — not done here because the path is the
evidence.

## 5. Status and next step

- **Fix not deployed.** It needs the normal host release and a restart.
- After that restart, the first search/fetch in a process writes exactly one
  record; `backend=native` there is the first real proof that the serving path
  uses the extension, and `reason=extension-absent` would mean the member (or a
  pure copy) is still winning.
- Still unknown: which process executed the accepted query (the root cause now
  explains why none of them mapped the extension), and per-kernel invocation.
  A mapping would still prove only load.
- No production environment, wheel, database or authorization was changed; the
  other owner's unlanded `CHANGELOG.md` edit was left untouched.
