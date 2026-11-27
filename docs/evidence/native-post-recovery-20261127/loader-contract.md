# Why no process showed the native extension: routing trace and the observability fix

Follow-up to `live-trigger.md`, which used the one allowed public query. This
record adds no network request: it traces the tool route in code, compares the
process topology, synthesizes the import-priority contract, and lands the
smallest testable fix for the reason the question could not be answered.

## What the route says about the process

`lib/tasks_pkg/handlers/search/_core.py:150-164` runs the search in the calling
process: a `ThreadPoolExecutor(max_workers=1)` exists only for the optional
vertical plan, and `perform_web_search(...)` is a direct call. Search workers
are threads (`lib/search/search_runtime.py:36-61` submits to a caller-supplied
pool), not processes. So if the tool ran in this task's loop, the extension would
have been mapped in that loop's process, permanently.

Process topology at the observation time:

```text
classification of service PIDs (same interpreter):
  24  execution_shard_boot.py
   1  server.py (API host)
   1  serverctl_pkg.execution_host
   1  serverctl_pkg.native_storage_host
   1  lib.storage_authority_sql
   1  supervisor.py
   1  -c
   0  any tofu_search / MCP host
```

There is no separate search or MCP server process and no replica
(`workerRuntime.replica=false`), so no long-lived process was missed by role.
All 24 shards were rescanned: `with_native=0`. The registry classifies search as
an in-process handler, yet the loop's own shard showed zero mappings across
1,131 samples spanning the call. Those two facts are inconsistent unless the call
executed somewhere outside the sampled set or imported a copy without the
extension; the route alone cannot decide which.

## Import-priority contract (synthetic, reproducible)

`PinnedImportSource` pins checkout source ahead of `PathFinder`
(`lib/runtime/pinned_import_source.py:216-226`). A synthetic root proved the
consequence for a name that also exists as an installed distribution:

```text
root/tofu_search/__init__.py   MARK="CHECKOUT"     (no extension)
site/tofu_search/__init__.py   MARK="WHEEL"
PinnedImportSource([root]).install(); freeze(); import tofu_search
→ imported_from=…/root/tofu_search/__init__.py   marker=CHECKOUT
```

**A source copy under a pinned root shadows the installed wheel**, and
`_native_kernels` then hits its `ModuleNotFoundError` branch and keeps Python
without any signal. The live checkout has no root-level `tofu_search`
(`ls -d` → absent), so this is a real hazard of the mechanism but **not** the
observed cause.

A second concrete candidate exists on disk: `.tofu-envs/uv.hucvIw` still holds a
`tofu_search` **without** `_native.abi3.so`. Nothing observed selects that
environment (every service `argv[0]` is `uv.YJliUc/bin/python`, `replica=false`),
but it is the only other installed copy that would produce the same silent
fallback if an entry point ever resolved there.

## The defect this exposed, and the minimal fix

`_native_kernels` selected a backend silently, so no deployment could state
which backend a serving process chose; the investigation stalled exactly there.
The fix records the decision once per process and changes no selection logic:

```text
[NativeKernels] backend=native reason=loaded interpreter=3.12.16 extension=…/_native.abi3.so
[NativeKernels] backend=python reason=extension-absent interpreter=3.12.16 extension=None
```

Red → green, from this worktree:

```text
# red (before the change)
FAILED …test_loader_records_selected_backend_and_interpreter
1 failed, 1 skipped

# green (after)
1 passed, 1 skipped
neighbors: test_import_graph.py + test_native_parity.py → 8 passed, 16 skipped
```

The `loaded` branch was also exercised with the real service interpreter and the
real extension copied into a temporary package, so the record is known to carry
the actual file path:

```text
INFO tofu_search.native_kernels [NativeKernels] backend=native reason=loaded
     interpreter=3.12.16 extension=/tmp/…/tofu_search/_native.abi3.so
```

Files: `packages/tofu-search/tofu_search/_native_kernels.py`,
`packages/tofu-search/tests/test_native_kernels_backend_log.py`, and one
CHANGELOG line. Owner is the search package; no host, install or release file is
touched. **Not deployed**: it takes effect only in a future build and restart of
the serving environment.

## What remains unknown, and the smallest next step

- The executing process of the accepted query is still not identified. The two
  candidates above are documented; neither is proven, and the earlier scans are
  consistent with both.
- Whether the four kernels were bound or invoked in that process cannot be
  recovered after the fact. The new record will answer it on the next release,
  per process, at first import — without injection and without another query.
- Minimal next step under existing permissions: ship this observability change
  through the normal search release path, restart under the existing lifecycle
  approval, then read the one startup line per process. If it says
  `backend=python reason=extension-absent`, the copy-resolution candidates become
  the object of the next investigation; if it says `backend=native`, the earlier
  absence was a transient-process artifact.

No production environment, wheel, database or authorization was changed here;
no search was issued in this follow-up.
