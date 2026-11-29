# Independent audit: scoped project-owner progress evidence

This directory is an audit artifact, not product code and not a test suite for
the repository. It reviews the progress route→repository change at the exact
Git pins below using only synthetic principals, synthetic boards and disposable
SQLite instances.

## Fixed inputs

| Role | Commit | Tree |
| --- | --- | --- |
| Base | `b60c9dbdebfa7ad174dd14752caec10a8103411d` | `f06598ff61c317a3b543dbd0a4b7ab99b67a034e` |
| Final author submission | `28460f3e402ca5b8937a2c33bcaadac70f5a68fc` | `ed1ac38c2c39e4203ee3d70ae79a680daab43081` |

The final tree contains the same product blobs as the earlier `eba427`,
`14212ae` and `0efa54a` pins. Only tests and unrelated search files changed:

```
lib/conversations/coordinator_progress.py               871ef1fe50752f6e8f8ba41f53fde562c7763083
lib/conversations/coordinator_progress_evidence.py      6f3281aa44fec2304b110cc0ab93ca94350ebeeb
lib/conversations/coordinator_work_evidence.py          712106ee19afbdfa3edf80093151fd569b5b2bf8
lib/conversations/coordinator_parallel_evidence.py      6af87380493840223cc460423a5b8ee356f84dbf
lib/project_dispatch/repository.py                       73d268b30d2dd6eaee21eba03039691b7a7d6d66
lib/project_dispatch/segmented.py                        c5537e5b5c33a903095077dc72504addc049137d
lib/project_dispatch/service.py                          c9510b38a6d95e16b42939b52ccff63c605ea8c9
routes/api_v1/project_brain.py                           61e5940d64a6bf2f46cd159aa3e421e5978a04bf
serverctl_pkg/native_engine.py                           84ebf2f9fc003d6f67dcb7400edbe9600e5b0ae3
```

`correctness.py` verifies the two reviewed blobs before pytest can import
anything. `benchmark.py` verifies the reviewed evidence module digest for both
trees before measuring.

## Reproduce

From the audit worktree, using its `.venv/bin/python3`:

```sh
scratch=$(mktemp -d "${TMPDIR:-/tmp}/progress-audit.XXXXXX")
mkdir -p "$scratch/base" "$scratch/final3"
git archive b60c9dbdebfa7ad174dd14752caec10a8103411d | tar -x -C "$scratch/base"
git archive 28460f3e402ca5b8937a2c33bcaadac70f5a68fc | tar -x -C "$scratch/final3"

.venv/bin/python3 audit/project_owner_review/correctness.py \
    --candidate "$scratch/final3" --base "$scratch/base"

TOFU_AUDIT_ARCHIVES="$scratch" \
    .venv/bin/python3 audit/project_owner_review/benchmark.py --pairs 61
```

`correctness.py` appends its probe file inside the archived candidate tree and
deletes it on exit. It starts SQLite in temporary HOME/TMPDIR directories and
does not use a browser, network, production endpoint, credentials, real
conversation logs or a real database.

For the author's own 32-shared/32-distinct SQLite measurement (it reads an
older baseline through `git show`), create the ephemeral gitdir link in the
archive before running it:

```sh
printf 'gitdir: /path/to/ToFu/.git\n' > "$scratch/final3/.git"
cd "$scratch/final3"
HOME=$(mktemp -d) TMPDIR="$HOME" PYTHONPATH="$PWD" \
  /path/to/audit-worktree/.venv/bin/python3 -m pytest -s -q -p no:cacheprovider \
  tests/storage/test_coordinator_progress_load_measurement.py::test_assignment_load_measurement[32-shared-sqlite] \
  tests/storage/test_coordinator_progress_load_measurement.py::test_assignment_load_measurement[32-distinct-sqlite]
```

That measurement's raw `BOARD_MEASUREMENT` lines are preserved in
`author_measurement_32_sqlite.jsonl`. Its baseline is the author test's
`840f739...`, not `b60c9dbd`, and its p95 method is its own 20-sample
nearest-rank implementation. It is reported separately from the independent
b60-vs-final benchmark.

## Lifecycle approval audit

A second, independent read-only audit covers
`af69e3d739665c0b1fc7eaa6fecc2a534c876368`:

```sh
.venv/bin/python3 audit/project_owner_review/lifecycle_audit.py \
    --archive /tmp/tofu-1000-tmp/96637f2c6e22/progress-audit.BNIdOFSF/lifecycle
```

For the required pre-import isolation, copy `guard/sitecustomize.py` and
`lifecycle_audit.py` into a scratch directory and run with `env -i` (see
`REPORT.md`). The guard rejects INET sockets/connect, reads under the real data
root, and writes outside the scratch/archive roots. Historical progress runs
predate this guard and are marked as not fully environment-proof in the report.

## Output files

- `samples.json`, `samples-61a.json`: two independent 61-pair raw runs,
  including every request sample, counters and response digests.
- `author_measurement_32_sqlite.jsonl`: raw output of the author's own
  SQLite 32/32 measurement nodes in this environment.
- `guard/sitecustomize.py`: pre-import file/network guard used for the
  lifecycle rerun.
- `REPORT.md`: findings, tables, exact commands and pass/fail/skip.

## Scope limits

- The benchmark uses an in-process Quart test client, a real route blueprint,
  real semantic SQL operations and a real SQLite backend. It is not a real
  HTTP server, SQL sidecar wire, browser or production storage.
- The 1 ms delay is a synthetic delay per semantic exchange, not a network
  measurement.
- Native tests are unknown here: no `TOFUDB_BIN` was set and no source-matched
  engine existed at the expected path. No binary was borrowed or rebuilt.
- No production cold first paint, real browser, real owner data or actual live
  root cause is claimed.
