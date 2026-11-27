# Post-capture annotation for `backend_current.json`

This is a **later interpretation**, not part of the 2026-11-27 measurement
stdout and not a replacement for its raw fields. No performance request was
repeated for this annotation. The original artifacts remain byte-for-byte
unchanged from assessment commit `3c826f5a34ca715a918974481ad597840d37e1f5`:

| Artifact | SHA-256 |
| --- | --- |
| `backend_current.json` | `93c4854a85f640d5ca9409f75e09a6f3dc546561b92894172479ea9555405909` |
| `evidence/backend-current/test-output.txt` | `17d47daed75e3d556f9e6101287159e4e1806e28477a1df6f47e0e38c5e2a052` |
| `backend_before.json` | `f675945e4d0bab0e9e4fad6860c0842df0e1398683bc3c70c901955e6e47458f` |

The superseded `a4bd` annotation is preserved verbatim under
[`evidence/superseded-annotations/`](evidence/superseded-annotations/) with
its prior SHA-256; its superseded source-binding claims are not authoritative.

## Raw field qualification

`environment.timer` in the unmodified JSON reads `perf_counter_ns around
client.get only, including sync event-loop setup`. It identifies the timing
boundary, **not an exhaustive breakdown of its contents**. The bracket also
includes synchronous test-client/event-loop and application/SQLite Sidecar
work. In observed samples, the `read_point`, storage `_attempt`, and
`_pipeline` wrappers execute inside the bracket; the unobserved samples omit
those wrappers. The Python guard and network strace were active in both modes
and could perturb the measured work; no guard, tracer, or wrapper cost was
independently calibrated or subtracted. Wrapper installation, fixture seeding,
and post-response JSON checks/serialization occur outside the bracket.
Differences between conditions also contain order, cache, scheduling and other
noise; they do not calibrate wrapper-only or tracer-only cost. This is a
single-host synthetic in-process test-client measurement, not browser,
real-line, or production latency.

The raw record's absolute `request_target_bytes` and `response_body_bytes`
are numeric observations from the original run, not preserved raw HTTP bytes.
They depend on generated synthetic tmp/project path lengths; the exact per-arm
project paths were not retained. Thus their absolute values cannot be
independently reconstructed and are **unknown** beyond the stored fields. A
new tmp path cannot be substituted as proof of the old lengths. The separate
0/1/8/32 correctness-run size table has the same path-dependent limitation;
its logged data root is not the complete per-case project path. The historical
360-sample size table likewise lacks the exact generated project paths and raw
bodies. See the table-specific warnings in the main and backend notes.

## Source and isolation qualification

The raw empty `tracked_app_status_porcelain` and empty-diff hash apply **only**
to tracked Git changes under `lib`, `routes`, `contracts`, `server.py`,
`runtime_guards.py`, and `bootstrap_pkg`. Untracked files were excluded from
status. The fixture checks that its start and end snapshots match; it does not
itself reject a stable dirty tracked state. This is not evidence that the
complete checkout, installed packages, first-party `packages/tofu-search`,
native libraries, or Sidecar child was clean or identical to the reported Git
tree. The record's `selected_source_sha256` covers the explicitly named 17 source files;
`loaded_app_module_files_at_end` hashes only the then-on-disk `.py` files
resolved under the measurement checkout's `lib/`, `routes/`, and `server.py`
that the main process reported loaded. It excludes other roots, native modules
and the Sidecar child, does not prove previously executed bytes or unchanged
bytes between snapshots, and is not a checkout-wide clean check. `lib.__file__`,
`server.__file__` and `sys.path` are recorded observations, not a complete
loaded-code attestation. The offline verifier checks the lexical relationship
of the two recorded module paths and rehashes only the selected named files;
its reported app Git HEAD is copied from the JSON, and it does not verify the
historical Git state or the end-of-run loaded-module inventory.

The author reported that the later offline verifier ran at checkout HEAD
`032325d74a543bb2047a75e6e37ab4153f4e51c8`; its retained stdout does **not**
record that process's HEAD, so the actual verifying HEAD is **unknown**. The
stdout's `app_git_head` is copied from the saved benchmark record, not a
verifier HEAD. Separately, a retrospective Git comparison of the `032325d`
and `9f88ca` commit objects shows no differences under the six clean-check
pathspecs or `frontend/src`, but changes under `packages/tofu-search`; this
comparison does not bind either object to the later process or repair original
untracked/loaded-byte gaps.

The previous delivery `a4bd79286e270441d4166d20450e4dbcaf377d1f` is a merge
with Git tree `d1c3b1c281c9590ba0a758a0faa956094804aeca`, different from the
backend record's measured tree `28c53a9b1597867f9d7cd08cee373c8ab89e0ab9` at
reported app HEAD `9f88ca2167fcd5dec94e27e1cb4f320a449102f9`. A tracked-tree
comparison shows five changed first-party `tofu_search/fetch` files. No
runtime measurement on the `a4bd` delivery tree is established; a later Git
comparison is not proof of the bytes loaded in the original measurement or of
the actual frontend test sources.

The Python guard's path allowlist and its exceptions are documented in the
[main report](README.md#isolation-and-reproducible-commands). In particular,
it allows several system and interpreter roots and is not a native or OS
filesystem sandbox. The original raw `guard_reported_checks` is a handshake
with the launcher, not independent proof that no external file was read.
Likewise, whether the earlier unisolated browser made an outbound connection
is unknown: the retained evidence cannot prove either occurrence or absence.

## Later, separately captured offline verification

The original `verify_saved.sh` tool receipt from the prior task was not
included in the delivered files. It cannot be recreated as the original
receipt. A **new** offline invocation, reported with the script's own `env -i`
and socket-denying guard, has retained combined stdout/stderr, recorded shell
exit 0 and stdout SHA-256 separately at [`evidence/review-followup/`](evidence/review-followup/).
Its actual checkout HEAD is not recorded in that stdout; `032325d` is only the
author's report. The author also reported an output-file modification time of
2026-11-27 22:11:16 +0800, not independently recoverable as the original file
metadata from this delivery and not a measurement start time. The command
recomputes saved samples and checks
selected current file hashes and saved traces; it does not rerun the original
benchmark or independently certify isolation. It consumes path names from its
input and is not a filesystem sandbox, so it is **not safe for arbitrary
untrusted records**. The saved verifier reported the known current self-test
comment/hash mismatch and checked its retained measured bytes instead of
silently equating them.
