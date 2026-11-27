# Native search extension: post-recovery acceptance (2026-11-27)

Read-only acceptance after the owner-approved restart that followed an abnormal
execution-host handover. It records what was observed at one time; it is not a
deployment, a data-integrity finding, or proof of per-kernel runtime work.

## What was verified, and what was not

| Proposition | Result |
|---|---|
| Installed disk package contains the native extension | **verified** (91 Python files + `_native.abi3.so`, matching the retained wheel) |
| A *fresh* process of the service interpreter would bind four kernels natively | **verified for that fresh process only** |
| The running services have mapped the native library | **not mapped** in any observed new-generation process at 08:08 and 08:12 UTC |
| The kernels are actually invoked per call in the live service | **unknown** — no search was triggered and no non-invasive per-kernel diagnostic exists |

The first two rows are disk/import facts. The third is a process-address-space
fact for a moment in time. The fourth cannot be derived from any of them.

## 1. Recovery restart is an observed fact, not a data verdict

`server-manager-state.json` (`read_restart_outcome`, `server_manager.py:248-258`)
held one completed record: `outcome=spawned`, `source=application-restart`,
`workerPid=3716106`, requested `07:42:51Z`, started `07:42:52Z`, settled
`07:43:14Z`, and **one** `uncleanCloses` entry naming the `execution` service.
No recovery sub-record was present. That is a manager-authored account of an
abnormal execution handover followed by a replacement worker. The project's own
read-only control independently agreed (selected fields only):

```text
commandOk=True health=True applicationReachable=True
desired=running externalOwner=supervisor
executionService_pid=3716075 state=ready
lastRestart={'outcome': 'spawned', 'source': 'application-restart', 'workerPid': 3716106}
```

It says nothing about user data: neither loss nor preservation is established
here, and this task did not read any user store or conversation. The
coordinator-reported generation id
`ee85166248c14930bce7a70654846e4b` was **not** found in the two state files
this task read (`server-manager-state.json`, `execution-service.json`), so it is
recorded as a coordinator assertion that the local record set does not
independently corroborate; the differing execution `serviceId` and PIDs do
corroborate that a new generation exists.

Two distinct changes must not be conflated: the package-preserving in-place
installation, and the reviewed search-fix wheel. The measured package is the
earlier native 0.12.28 content, **not** a deployed code-fix release.

## 2. Processes of the new generation (all read-only)

```text
PID      PPID     started (local)       role
3716106  254154   Fri Nov 27 15:43:14   API host, argv[1]=server.py
3716075  254154   Fri Nov 27 15:43:14   execution host, -m serverctl_pkg.execution_host
3718036  3716075  Fri Nov 27 15:43:58   fork server, execution_shard_boot.py --fork-server
+ 15 child PIDs of 3718036, from 15:44:00   forked shard hosts
```

Every one of these resolved `exe` to
`.tofu-install-cache/python/cpython-3.12.16-linux-x86_64-gnu/bin/python3.12`
and `argv[0]` to the installer-owned `.tofu-envs/uv.YJliUc/bin/python`. Shards
were enumerated through `/proc/<primary>/task/*/children` and the recorded
`fork_server_pids`/shard relationship (`serverctl_pkg/execution_shards.py:143-172`),
not by guessing PIDs.

The manager reported `workerRuntime.replica=false` with
`python=.tofu-envs/uv.YJliUc/bin/python`, so the API worker ran the source
interpreter rather than a replica generation.

## 3. Disk package and extension

```text
marker SHA-256      2331b78c6692e94988a7e59004aac6ae1c5551f920a94cd054c3a0172fe218b6
backend             uv        owned_by_tofu_install  true
environment         .tofu-envs/uv.YJliUc
installed Python    91 files
native SHA-256      f0991f895bbfe5ace92ff5bec5fc5f30afa0bcbe630e08fbfcb8310a6a4d82de
retained wheel SHA-256 86d10d66705d84b77a5f75ece1727d26ad34cefd3c021dbc77a4ac2bdbecbb53
wheel Python files vs installed: 91 compared, 0 differing, 0 missing
```

The retained wheel is still the temporary `/tmp` candidate described in
`../native-search-install-20261127/source-update-rehearsal.md`; the durable copy
is the project-attachment ZIP recorded there. Disk agreement proves the
package, not any process.

The execution plan recorded in `data/execution-service.json`
(`prepare_plan`, `serverctl_pkg/execution_plan.py:45`) now matches the current
installation fingerprint:

```text
admitted env fingerprint = f5a67262890eff0a1e8d96a3223b62fb60c3f37c87ace792cee0eb0193c58d14
current disk fingerprint = f5a67262890eff0a1e8d96a3223b62fb60c3f37c87ace792cee0eb0193c58d14
match = True          (the pre-restart generation had recorded 928579dd...
                       against that same disk fingerprint: mismatch)
```

`fingerprint` reads directory listings and distribution metadata, not every
byte (`serverctl_pkg/runtime_replica.py:375-418`). The match therefore shows
that this generation was admitted against the environment that contains the
native package; it does not show which modules the process later imported.

## 4. Fresh-process binding check (not the serving process)

A separate one-shot process of the **service interpreter**, `-I -B` from an
unrelated directory, imported the installed package:

```text
python=3.12.16
package=.../.tofu-envs/uv.YJliUc/lib/python3.12/site-packages/tofu_search/__init__.py
native=.../site-packages/tofu_search/_native.abi3.so
native_sha256=f0991f895bbfe5ace92ff5bec5fc5f30afa0bcbe630e08fbfcb8310a6a4d82de
bindings={'lexical': True, 'passages': True, 'dedup': True, 'bm25': True}
loader_is_native=True
```

That is the expected four-kernel selection on the 3.12.16 gate
(`tofu_search/_native_kernels.py:9-33`). It is evidence about the installed
artifact and interpreter version. It is **not** evidence that any serving
process imported `tofu_search`.

## 5. Live mapping: absent in every observed process

`/proc/<pid>/maps` was scanned for `tofu_search/_native` in all 18 processes
listed in section 2, at 07:56, 08:08 and 08:12 UTC:

```text
checked=18  mapped=0  gone=[]  unreadable=[]
```

This is consistent with lazy import: the extension is loaded when
`tofu_search` is first imported, and no search had been triggered in this
generation. It does **not** show that search is broken, and it does **not**
show the Python fallback is in use — an unimported module is neither.

Mapping would also not be sufficient on its own: a mapped `.so` proves the
library is in that address space, not that `lexical`, `passages`, `dedup` and
`rerank` each bound to it, and still less that a given request called them. The
binding identities of the fresh process in section 4 are the closest available
substitute for the bindings a serving process would compute on import, which is
why they are reported separately rather than merged into a deployment claim.

## 6. Rejected evidence and diagnostics

- No authenticated non-invasive interface was found that reports the running
  host's imported package, extension load, or per-kernel binding. The private
  `retained_source_fingerprint` control returns frozen primary source pins, not
  loaded modules (`docs/modules/task_engine.md:418-425`); no tool for it is
  exposed to this Worker and no credential was read.
- `serverctl.py status --json` yields manager-observed API/execution PIDs and
  health (section 1), but no import or binding fields. Running it under `-I`
  fails on root imports (`ModuleNotFoundError: tofu_db`); `-B` with
  `PYTHONPATH` is the working read-only form, and only selected fields were
  printed.
- Search logs corroborate that search was handled at some point; they carry
  query/URL payloads and were therefore not copied. They cannot prove native
  binding.
- No process was injected, no request was sent, no environment, database,
  authorization or wheel was changed, and nothing was restarted.

## 7. Conclusions to report

1. The new generation is real and runs the installer-owned CPython 3.12.16
   environment; it was admitted against the environment that contains the
   native extension.
2. The disk package is the previously verified native 0.12.28 content: 91
   Python files plus the `f099...82de` extension, matching the retained wheel.
3. A fresh process of that interpreter binds all four kernels natively; the
   gate accepts 3.12.16.
4. In the observed generation the native library is not yet mapped, because the
   search package has not been imported. Native loading, and per-kernel
   invocation, remain **unverified in the live service** and must not be
   reported as deployed or exercised.
5. The restart is recorded as recovery after an unclean execution handover.
   This record makes no claim about user data.
6. The reviewed search-fix wheel was not deployed by this observation; the
   measured package is the earlier native content.
