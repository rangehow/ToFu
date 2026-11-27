# Historical synthetic backend samples: limitations and corrections

[`backend_before.json`](backend_before.json) is preserved **byte-for-byte** from
assessment commit `86830ffa2bb6de68fea55a0c146c414c27a74c2d`; its SHA-256 is
`f675945e4d0bab0e9e4fad6860c0842df0e1398683bc3c70c901955e6e47458f`.
It contains 360 structured sample records: elapsed time, HTTP status, target
and body lengths, observed call counts and a hash of canonicalized **decoded
JSON**. It does not contain raw HTTP bodies, full warmup records, or original
execution logs. The platform's arithmetic review reported 360/360 HTTP-200
records and all 18 saved nearest-rank p50/p95 pairs internally consistent;
that verifies the saved-field arithmetic, not the original run or its origin.

The JSON reports application HEAD `840f739ac4602d9c16114d1f5c94d24413b755d0`;
the harness files were committed later in `86830ffa`, not in that app tree.
The four saved app-file hashes match the reported Git commit, but neither the
actual historical `lib.__file__`, `server.__file__`, `sys.path`, wall-clock
run time, host load, nor independently recorded global execution order was
preserved. They **cannot be retroactively supplied**. The restored assignment
fixture differs from the recorded fixture hash by one removed trailing space:
adding that space after the `checks; not SQL statements` line reproduces
`2eeb8d4217345b87b2abada72d90ba4a0fe8edb2c88c484e9aa6120edc93f7ca`;
the restored file hash is
`e188986cf507a01dd34f53380166dd8b44b2598a7d8521136f56d46d510fc673`.

The historical fixture *specified* one warmup and 20 serial in-process Quart
GETs per group, with `perf_counter_ns` around `client.get`. That interval
includes synchronous client/event-loop work **and the storage/client and,
where used, `read_point` observer wrappers**. Wrapper setup and later JSON
inspection were outside the interval. No uninstrumented control quantified
observer overhead; current traced measurements are a separate experiment,
not a correction of this historical data. No production timing is inferred.

The table's absolute body-byte values are **recorded observations from that
historical run**, not independently reconstructed response bytes or universal
sizes. They depend on synthetic tmp/project path lengths; the exact generated
project path and raw response bodies were not retained, so independent
recomputation of the absolute values is **unknown**. A fresh path cannot be
used to represent the old path.

| Historical unassigned tasks | Progress p50 / p95 ms | recorded body bytes | History p50 / p95 ms | recorded body bytes |
| ---: | ---: | ---: | ---: | ---: |
| 0 — **no board published** | 3.15 / 4.90 | 408 | 4.15 / 6.39 | 431 |
| 1 | 12.54 / 15.15 | 769 | 7.63 / 9.20 | 637 |
| 8 | 25.70 / 28.36 | 2,278 | 13.84 / 17.32 | 2,086 |
| 32 | 61.31 / 64.69 | 7,438 | 35.56 / 37.41 | 7,055 |

The zero case was **not** a persisted empty board. The saved coordinator
`/progress` samples report a 166-byte ASCII target and empty body. The recorded
binding, report and history targets were respectively 157, 165 and 174 bytes;
the linked-assignment progress target was 163 bytes. These are path-dependent
recorded fields for that run only: the exact synthetic project path and raw
HTTP targets were not retained, so their absolute lengths cannot independently
be reconstructed (**unknown**). They exclude HTTP headers and wire framing.

For the separate historical eight-task layouts, each **measured request**
recorded 8 `read_point` calls: 160 across 20 samples in each arm. One layout
had 1 distinct ID per request and the other had 8; warmup read counts were not
saved. Their links and payloads differ, and their fixed-order timings are not
an equivalent-output before/after comparison. Storage attempts are observed
client calls, not SQL statement counts or proven physical round trips.

Earlier pytest/ruff/strace/browser outcomes and exact push counts were author
reports with no delivered raw transcript. They must not be relabeled as
independently verified evidence; the previous unisolated Chromium launch and
possible outbound traffic remain explicitly disclosed in the main README.
