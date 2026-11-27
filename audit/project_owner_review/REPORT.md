# Independent audit report

Date: 2026-11-27. Worktree: audit worker; no product source was edited.

## Verdict

- **Project-owner progress dedup at `28460f3e402ca5b8937a2c33bcaadac70f5a68fc`:** functional safety passes the synthetic owner/tenant/project/chat-scope, binding/head, repeated-link, failure and final-witness probes. Five route-level probes are red on base `b60c9dbd` and green on the candidate. Shared 32-task reads drop from **206 to 26** storage exchanges; distinct reads stay at **206**.
- **Residual progress defects:** a revocation between `workEvidence` and `progressEvidence` leaves stale `workEvidence` active in the same response; transient Attempt reads can publish `grant.createdAt` as if it were a real event; the final shared witness compares row/phase/time, not the storage document version. All are reproduced in isolation and are either pre-existing or not proven live-reachable.
- **Lifecycle approval at `af69e3d739665c0b1fc7eaa6fecc2a534c876368`:** normal exact lookup, archived replay, owner/revocation, truncation and invalid-row handling pass 114 tests under `env -i` plus a pre-import guard. **One high-severity integrity gap remains:** a same-size content corruption that preserves mtime/size is invisible to the index/seal. A one-digit owner change in one archived JSON line makes an owner-7 approval visible to owner 8 and lets the owner-8 Worker-birth validator accept it.
- **Not verified:** native engine behavior (no source-matched binary), live production root cause, end-to-end cold first paint and a real browser run.

## Fixed inputs

| Role | Commit | Tree |
| --- | --- | --- |
| Progress base | `b60c9dbdebfa7ad174dd14752caec10a8103411d` | `f06598ff61c317a3b543dbd0a4b7ab99b67a034e` |
| Progress candidate | `28460f3e402ca5b8937a2c33bcaadac70f5a68fc` | `ed1ac38c2c39e4203ee3d70ae79a680daab43081` |
| Lifecycle candidate | `af69e3d739665c0b1fc7eaa6fecc2a534c876368` | `5edce7f755f034453c806eb8cbc7f3c4106a89b5` |

Progress product blobs at `28460` (identical to `eba427`, `14212ae`, `0efa54a`):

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

Lifecycle blobs at `af69`:

```
lib/lifecycle_approval.py                                996a79a853d7f647923454dd33d389b786822ef2
tests/router/test_delegation_point_lookup.py             41acc2430f14d9f84fa155272570dda4ab535eb8
tests/router/test_delegation_audit_history.py            c5510f9c965697c352efe20cc5684a54d16812ca
```

`git diff eba427..28460` changes no product file; it appends tests and unrelated search files. `git diff` from `28460` to `af69` adds the lifecycle implementation and the two lifecycle test files, plus unrelated search/chaos/paper files.

## Project-owner progress audit

### What passes

- **Owner / tenant / project:** route-level synthetic bearer keys for owner 7 tenant-a, owner 7 foreign tenant, owner 8, and no-`chat` scope. Foreign tenant gets `phase=unknown`, no `conversationId`/`lastEvidenceAt`; no `chat` keeps the board link but hydrates no receipt; owner 8 gets no board. Base `b60c` fails the foreign-tenant and binding probes.
- **Conversations/chat scopes:** the route requires `conversations`; receipt hydration additionally requires `chat`. This is a route/principal check, not a per-conversation ACL; the route test uses the ordinary bearer auth boundary.
- **Shared vs distinct:** shared 32 tasks link one assignment and perform one initial + one final point read (2), not 32; distinct 32 tasks retain one read each. The request-local `observed`/`reused` sets contain no module/global state.
- **Per-request lifetime:** `observed`/`reused` are locals in `read_progress_evidence`; a second request re-reads and reflects a new Attempt status. No cross-request evidence cache exists.
- **Grant/binding/head:** every linked assignment is checked for owner, exact tenant (including missing tenant), project, coordinator, and `bindingRevision`; final shared reuse also checks the row, phase and last evidence. The outer fence rechecks scope and board head version after both projections. Base `b60c` fails the binding-race and final-fence probes.
- **Failure/repeat/terminal:** a shared initial read failure is not memoized; the next task retries. A final witness failure marks reused open rows unknown and removes conversation/time. Terminal `completed`/`cancelled` and missing Attempt/Turn receipts are projected as `awaiting_review`/`ended`/`unknown`, never queued. Archived/latest replay behavior is covered by the checked-in tests.
- **No data loss in the measured fixture:** all 32 shared rows survive with the same assignment ID, phase, conversation/time and response bytes as the distinct/base semantic projection. The benchmark compares full response JSON for every sample.

### Independent red-before-green evidence

Default route probes: candidate **11 passed, 5 skipped, exit 0**; base **5 failed, 6 passed, 5 skipped, exit 1**. The five base failures are:

1. foreign-tenant hydration (`active` + conversation on base);
2. binding change after `workEvidence` leaves stale evidence on base;
3. three linked tasks cause three point reads on base vs two on candidate;
4. phase change before the final witness leaves mixed `active`/`awaiting_review` on base;
5. final witness read failure keeps a positive row on base.

Full checked-in relevant tests plus default probes on candidate: **36 passed, 24 skipped**. The skips are native-parameterized nodes and the explicitly isolated reproducers. Isolated reproducers with `TOFU_AUDIT_REPRODUCERS=1`: candidate **3 failed, 13 passed**, base **8 failed, 8 passed**. The three candidate failures are residual behavior, not default-suite pollution.

### Residual progress findings

**P1 — Revocation between the two evidence reads (pre-existing, real route).** `read` calls `read_evidence` first and `read_progress_evidence` second (`coordinator_progress.py:919-929`). If a grant is revoked between them, the same 200 response can contain `workEvidence.phase=active` with a conversation ID while `progressEvidence.phase=ended`. The outer head/binding fence does not observe grant revocation. The route-level reproducer fails on both base and candidate. Severity: medium (stale positive work status; not a false success). A single evidence verdict or a post-workEvidence grant revalidation would close it.

**P2 — Transient Attempt-read fallback amplified by shared reuse.** `_last_evidence` catches missing/failed Attempt and Turn reads, then falls back to `grant.createdAt` (`coordinator_progress_evidence.py:98-102`) even when the assignment has a bound execution. With the first two Attempt reads failing, candidate reports that grant time for all three shared rows; base reports it for two of three and the real event for the third. The fallback predates the dedup, but the cache duplicates the false timestamp across the shared rows. Severity: medium/low; it contradicts the contract that `lastEvidenceAt` is a real Attempt/Turn event, or grant creation while queued.

**P3 — Final witness is not versioned.** The final reused check compares the full row dict, phase and last evidence (`coordinator_progress_evidence.py:213-222`), not the segmented document version. A same-byte A/ABA/B replacement with an unchanged row could pass. The isolated equal-row probe passes as a characterization; live writer reachability was not proven. Severity: low after the monotonic revision writes, but the claim “generation fence” is stronger than the witness actually establishes.

**P4 — Grant checks are field-level, not `validate_own`.** `_linked_row` checks owner/tenant/project/coordinator/binding fields (`:112-117`); it does not call `validate_own`, `validate_grant_binding`, or the live Stop check. A revoked grant is projected as `ended` by `_phase`, but a Stop not yet materialized as `grant.revoked` can still read active. This is the same boundary as P1; no cross-owner/project response leak was found.

### Performance

Both runs: 32 synthetic tasks, 32 shared links or 32 distinct assignments, same prebuilt SQLite bytes, 61 alternating pairs per cell, one outstanding request, in-process Quart route, real SQLite semantic operations. Percentiles are nearest-rank over individual request ns: `sorted[ceil(p*n)-1]`, no interpolation; n=61 makes p95 the 58th value. Full raw samples, counters and response digests are in `samples-61a.json` and `samples.json`.

| Cell (32) | Run | base p50/p95 ms | candidate p50/p95 ms | paired candidate−base p50/p95 ms | wins/losses |
| --- | --- | --- | --- | --- | --- |
| shared 0 ms | A | 87.07 / 110.58 | 59.42 / 79.78 | −26.38 / −7.69 | 61/0 |
| shared 1 ms | A | 338.67 / 375.54 | 96.19 / 121.02 | −241.32 / −201.16 | 61/0 |
| distinct 0 ms | A | 80.80 / 108.25 | 84.71 / 105.09 | +0.44 / +23.49 | 29/32 |
| distinct 1 ms | A | 339.47 / 368.33 | 344.57 / 362.73 | −0.59 / +34.39 | 31/30 |
| shared 0 ms | B | 97.77 / 106.23 | 58.87 / 80.47 | −28.13 / −7.40 | 59/2 |
| shared 1 ms | B | 345.35 / 369.04 | 94.08 / 117.73 | −248.48 / −221.92 | 61/0 |
| distinct 0 ms | B | 93.00 / 111.87 | 84.86 / 109.34 | −2.98 / +21.07 | 38/23 |
| distinct 1 ms | B | 338.89 / 370.46 | 348.88 / 369.15 | +5.34 / +39.70 | 26/35 |

Exchanges: shared base **206**, candidate **26**; distinct base **206**, candidate **206**. The candidate shared breakdown is `project.dispatch.get 5`, `turn.attempt.get 4`, `turn.get 4`, plus board/history/binding reads; base shared is `project.dispatch.get 65`, `turn.attempt.get 64`, `turn.get 64`. No writes are issued during measured GETs.

The two independent 61-pair runs show a stable, large shared win and **no consistent distinct regression**: distinct p50 deltas range from −2.98 to +5.34 ms, with p95 absolute values equal or lower for the candidate. The paired p95 difference is positive because pairing is retained and a few slow base samples change rank; it is not evidence of an absolute p95 regression. There is a possible small CPU/bookkeeping cost in distinct, not proven.

The author's own 32/32 SQLite measurement nodes were independently re-run: **2 passed**. Its raw lines are `author_measurement_32_sqlite.jsonl`; its baseline is `840f739...`, not `b60c`, and it uses 20 samples. In that harness shared p50/p95 is 131.14/145.11→78.42/81.36 and distinct is 153.79/173.83→176.05/183.63 (76→76 exchanges, 32→32 point reads). That is a real regression **in that author harness**, but it did not reproduce as a stable regression in the independent b60-vs-final direct-SQLite run. The distinction is material: 32/32 shared/32 distinct in the author harness is not the same fixture or baseline.

**Native is unknown.** `TOFUDB_BIN`/`TOFU_TEST_TOFUDB_BIN` were unset and `packages/tofu-db/target/release/tofu-db` did not exist. No source-matched engine could be verified; 92 native-parameterized nodes were skipped. No binary was borrowed, rebuilt or run, and no production service was contacted. The author's 14 native-direct results and native p95 divergence remain unverified here.

## Lifecycle approval audit

### Passes

`env -i` with a scratch HOME/TMPDIR/XDG/TOFU_DATA_DIR and a `sitecustomize` pre-import guard (no INET sockets/connect, no reads under the real data root, no writes outside scratch/archive) ran:

- checked-in point lookup + audit-history + lifecycle approval tests and the independent corruption probe: **114 passed, 5 skipped, exit 0**;
- with `TOFU_AUDIT_REPRODUCERS=1`: **1 failed, 114 passed, 4 skipped** (the expected cross-owner reproducer).

This covers:

- **Exact archived lookup:** index shard/manifest/seal, no full scan on a valid archived hit, rebuild on a stale/damaged/missing shard/manifest, full-history verification after a corrupt suffix.
- **Sealing:** document `delegatedHistorySeal`, manifest history signature and shard root; read-only repair of a torn tail outside committed bytes; no repair inside committed bytes.
- **Archived source/idempotency:** archived lead authority is accepted at Worker birth under the live grant; same key replays the archived record without a new write; a different action ID or target cannot authorize the archived Turn; a replacement same-key action is refused.
- **Owner/revocation:** owner+1 lookup is None on the normal path; a foreign retained copy cannot mask the owner archive; live revocation raises `DispatchGrantRevoked`; the live Turn identity/owner check remains.
- **Corruption/truncation:** missing, shorter, same-size-shorter, invalid UTF-8, duplicate JSON keys, truncated committed history, unreadable history, absent settlement and invalid retained records fail closed; archive write failure does not drop retained records; short writes retry.
- **Restart singleton:** in-flight restart is pinned beyond the document bound; an archived lost restart settles `failed` before a replacement; the holder process check is used. Cross-process/cross-host behavior is not directly exercised.
- **Index reclamation:** no test or code path deletes obsolete shard files. The index is bounded by 2-hex-prefix shard names (at most 256 live names), and stale shards are ignored after a rebuild, but **reclamation is not implemented/verified**.

### High finding — same-size content corruption can restore an old approval for another owner

The history file has no per-record content digest. The seal/manifest signature is `[mtime_ns, size]`; shard entries carry only `(id, offset, length)` and the shard digest covers those entries, not the history bytes. A content-only corruption that does not change size or mtime is therefore invisible.

Reproduction (synthetic tmp directory, no real files):

1. Create owner 7's standing grant and 51 delegated actions; the oldest is archived and the index is published.
2. In one archived JSON line replace exactly `"owner":7` with `"owner":8`; file size is unchanged.
3. Restore the previous `atime/mtime_ns` (a raw content corruption does not change mtime).
4. The index manifest and document seal still validate.
5. `gate.delegated_action(8, action_id)` returns the old owner-7 record as owner 8; `gate.delegated_action(7, action_id)` returns `None` even though owner 7 created it.
6. A synthetic owner-8 `ProjectDispatchRepository._validate_delegated_source` with a matching synthetic owner-8 Turn accepts the corrupted source (`None`, no exception). This is the protected Worker-birth authorization boundary.

The default characterization test passes; the explicit reproducer (`TOFU_AUDIT_REPRODUCERS=1`) fails at the cross-owner assertion. This is not a claim that a real disk was corrupted or that a real Worker was born; it is a concrete synthetic counterexample to “damage fails closed” and “old approvals cannot be restored across owners”. The same mechanism can change a schema-valid target/turn or other field without changing mtime/size. It requires local content modification of the approval history (raw corruption or a writer that preserves metadata), not merely an untrusted HTTP caller.

### Other lifecycle findings

- **P5 (low/medium): index reclamation absent.** Stale shards are ignored but not deleted; no `unlink`/reclamation path and no test. Disk use is bounded by 256 shard names, but “index reclamation” is not evidenced.
- **P6 (unknown): cross-host restart liveness.** `_holder_alive` treats another host's holder as alive forever. This is a safe denial (no double restart), but there is no cross-host settlement test; a lost remote holder can block restarts until manual state change.
- **Normal owner/revocation:** no cross-owner leak was found without content corruption; missing history is refused when a seal/manifest proves committed bytes, and invalid matching rows raise rather than becoming absence.

## Tests and commands

Progress correctness (exact archive, synthetic SQLite, default):

```sh
.venv/bin/python3 audit/project_owner_review/correctness.py \
  --candidate /tmp/.../final3 --base /tmp/.../base
# 36 passed, 24 skipped

.venv/bin/python3 audit/project_owner_review/correctness.py \
  --candidate /tmp/.../final3 --base /tmp/.../base --route-only
# 11 passed, 5 skipped; base --baseline-run --route-only: 5 failed, 6 passed, 5 skipped

TOFU_AUDIT_REPRODUCERS=1 .venv/bin/python3 audit/project_owner_review/correctness.py \
  --candidate /tmp/.../final3 --base /tmp/.../base --route-only
# 3 failed, 13 passed (isolated expected reds)
```

Progress core suite selected 135 non-native nodes from `test_coordinator_board_work_evidence.py`, `test_coordinator_parallel_evidence_boundary.py`, `test_coordinator_progress_evidence.py`, `test_coordinator_board_attribution.py`: **133 passed, 2 failed, 92 deselected**. Both failures were reproduced on the base product with the final tests copied in: one test forbids the `read_point`/`_load` path now used by progress evidence; one fixture publishes a pending task without a typed blocker. They are stale test expectations, not candidate-only product regressions.

Author 32/32 SQLite load nodes: **2 passed** (`test_assignment_load_measurement[32-shared-sqlite]`, `[32-distinct-sqlite]`), with `git show` against the author's `840f739...` baseline.

Lifecycle:

```sh
env -i ... HOME="$scratch" TMPDIR="$scratch" TOFU_DATA_DIR="$scratch/tofu-data" \
  PYTHONPATH="$scratch/guard:$archive" \
  .venv/bin/python3 audit/project_owner_review/lifecycle_audit.py --archive "$archive"
# 114 passed, 5 skipped, exit 0

TOFU_AUDIT_REPRODUCERS=1 env -i ... same command
# 1 failed, 114 passed, 4 skipped, exit 1 (cross-owner corruption reproducer)
```

The lifecycle audit verifies `lib/lifecycle_approval.py` and the two named test blobs before import. Raw logs for these runs are outside the product tree under the audit scratch; the committed artifacts are scripts, reports and raw benchmark samples.

## Unverified and limitations

- **No native engine:** no source-matched binary, no native tests; native p95 and 14 native-direct claims are UNKNOWN.
- **No real production root cause, live database, real owner data, logs or credentials:** all correctness and lifecycle probes are synthetic; performance is an in-process route + real SQLite backend, not a real HTTP/sidecar/browser.
- **No cold first paint or real browser:** not measured; these results do not prove the live “project owner always loading” symptom is fixed end to end.
- **Performance environment isolation for the earlier progress runs:** the child processes used explicit synthetic HOME/TMPDIR/PYTHONPATH and no browser/network, but they predate the `env -i` + pre-import guard requirement. Their results are not claimed as fully environment-proof; the code paths and fixtures remain synthetic. The lifecycle result above does use `env -i` and the guard.
- **The lifecycle corruption finding is a local-content integrity failure, not a remote unauthenticated exploit.** Its practical severity depends on the deployment's local-storage integrity and threat model.
