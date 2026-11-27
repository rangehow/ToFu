# Independent offline Studio owner audit

## Reproduction and scope

From the repository root run:

```bash
fnm exec --using 22.23.5 -- bash audit/independent-owner-studio/run.sh
```

This is an intentionally non-default test, not a product change. It checks for local `node`, `jsdom` and `esbuild` and does not install anything. The supported-version rerun used preinstalled Node v22.23.5, jsdom 25.0.1 and esbuild 0.28.1; the initial results under Node v22.6.0 are retained, but that Node is below the declared minimum. It uses `git archive` of the **fixed** commits into a unique private `$TMPDIR` scratch directory, never checks out or resets the worktree, and removes only that fresh source scratch on exit. It leaves the manifest and the complete logs (including every failed assertion and synthetic DOM/request counterexample) in `runs/run.XXXXXXXX/`. Exit 1 means one or more audit assertions failed; exit 2 indicates unavailable local prerequisites.

The test compiles the archived production `mountWorld` and `createWorldLive` with esbuild in memory and mounts the **actual Studio owner**, project/folders endpoint facades and `apiTransport` in jsdom. The fake push port, scheduled animation frames and fake `fetch` supply exclusively synthetic fixtures (`/fixture/project-A`, `lead-fixture-A`). Fake fetch rejects unhandled API calls, forbids non-GET methods and never reaches any network; image loading and canvas drawing are disabled. Delayed fake HTTP deliberately ignores abort so the generation fencing is exercised. No browser, real server, user data or installer is used.

Canonical run and raw evidence:

- `runs/run.NVJiyirD/{candidate,old}.log` and `manifest.txt` — final supported Node v22.23.5 run after moving disposable source snapshots to `$TMPDIR`; candidate 15 PASS / 3 FAIL, old 8 PASS / 10 FAIL, exit 1. `runner-node22.23-tmpdir.log` is the combined runner output.
- `runs/run.OTg3s7q1/` and `runner-node22.23.log` — the earlier Node v22.23.5 rerun using the previous temporary source location, retained unchanged.

- `runs/run.kPRH0h3V/manifest.txt` — fixed commit and production blob identities for both versions.
- `runs/run.kPRH0h3V/candidate.log`, `runs/run.kPRH0h3V/old.log` — all individual assertions and, on failure, the stack and raw synthetic request status/query/abort records, projected state, documents and DOM.
- `runner-final.log` — unfiltered combined command output. Earlier runs are retained separately.
- `studio-audit.cjs` — independent executable specification; it does not import existing product tests or fixtures.

`bootstrap-invalid-url.log` records an early test-harness esbuild CJS `import.meta.url` setup error, fixed by resolving inert assets against a synthetic origin. `candidate-incoherent-fixture.log` records an earlier inconsistent fake server which returned different facts at the same stream and seq. **Neither is a product failure.** They are retained rather than hidden. `candidate.log`, `old.log`, `*-v1.log` and `runner.log` are intermediate runs; their case lists/selectors may differ from the final run.

## Fixed sources

- Candidate commit: `a6ff46ec93155332991e34e5b3e4d06c5345900e`
- Old commit: `b60c9dbdebfa7ad174dd14752caec10a8103411d` (requested abbreviation `b60c9db`)

| Production path | Candidate Git blob | Old Git blob |
| --- | --- | --- |
| `frontend/src/features/world/app.ts` | `83e5ada7e415d4883a1cf5b8a9662275d2d7d290` | `4f7c2a25e07da77e810584159d2d2b3fa7f167a7` |
| `frontend/src/features/world/live.ts` | `e832b5c2c3059eb0abf28ed05d6d9632fb21e11d` | `9b0eb6c625ff31b960d9ae62f1707c5daef6571c` |
| `frontend/src/features/world/journal.ts` | `165b5a53145dccb47e5d05fa6eb026385671b11a` | `7614ae034cc2739c9ad88f5e94be6a65a6b2482a` |
| `frontend/src/features/world/facts.ts` | `b7ef58477061990e714f6ccaffbf6709fd9a69b9` | `fe4e0c073e65d39a393decf65b9d5633389c8339` |
| `frontend/src/features/world/panel.ts` | `62062221716c12a1473adda3f3d4e230946698f4` | `b5884eb49c2d729f7ff47ceb4387360a0aa262b7` |
| `frontend/src/api/endpoint-registry/project.ts` | `7b9ac7ec474093727cf81dddf6e6700008e12e5c` | same |
| `frontend/src/api/transport.ts` | `3734bdb999ea24d7de887281838f3e18e6a64693` | same |

The manifest also records `brief.ts`, `model.ts`, `office.ts`, `scene.ts`, `errors.ts`, `folders.ts` and `ports.ts` blobs.

## Results

Final Node v22.23.5 run: candidate **15 pass / 3 fail**; old **8 pass / 10 fail**. A case stops at its first failed assertion, so later checks within a failed case are not separately established.

Candidate passes the exercised journeys: first office snapshot stuck followed by reconnect and late old response; duplicate reconnect burst (at most one active recovery plus one trailing read), buffered reversed old sequence, duplicate sequence, old-stream frame on a new generation, and a lower same-stream snapshot; a hung journal's reconnect and stale result; close/reopen; journal cancel, pending-read disposal and push unsubscription; first-snapshot Stop/disposal; retry focus across loading and another failure; same-content warning DOM identity/focus; journal 401/403 redaction; and valid empty journal and empty-office cases. The old version fails several of these lifecycle cases, including not starting a replacement for a hung first office snapshot and failing to preserve a later seq against an older same-stream snapshot. Both versions pass identical-repaint journal identity/focus in the final, version-neutral selector test.

### Candidate and old both fail: report 401/403 leaves cached report visible

The synthetic report endpoint first returns 200 with `private-fixture-report`, then, after a production project hint, returns 401 or 403 while the journal first page is pending. In both fixed versions the resulting report slot is `error`, but `app.office().documents` still contains that report and the actual Studio brief still includes both its synthetic title and body. The candidate source retains `slot.value` in the error branch (`frontend/src/features/world/live.ts:161-169`); `app.ts:65-70` still projects it, and `panel.ts:440-468` uses the report as the pending journal's provisional entry.

The failing assertion encodes the security expectation that an explicit 401/403 from this report endpoint revokes continued presentation of that endpoint's cached content. Actual production authentication/session behavior and whether a particular 401/403 implies revocation rather than a transient intermediary failure are **unknown**; this test does not prove a real user's access was revoked or that data crossed a user boundary. The contrasting journal endpoint itself does hide its previously displayed page and reports HTTP 401/403 under the tested conditions.

### Candidate and old both fail: discovery outage looks like valid empty data

With facts readable but folders, router and watchdog discovery each returning HTTP 503, the Studio ends at `state.error === 'no-teams'` and displays the same `world.empty` state used by the separate successful-empty fixture. Candidate `frontend/src/features/world/live.ts:372-399` catches these errors as empty/null before assigning `no-teams`. The failed assertion, all three response statuses and DOM are in both logs. This is not an assertion that every partial-discovery or backend-error combination was covered.

## Important limits

- Results are synthetic integration observations of the real owner/client, **not** a live browser, server, storage, push implementation, authorization policy, performance or deployment verification. No real user's permission or data was inspected.
- jsdom does not paint the game canvas; accessible targets, the brief DOM and focus were exercised, not graphics/layout/pixels, actual translations, screen readers or browser-specific event behavior. The harness leaves i18n unloaded, so labels in its DOM are translation keys.
- Fake HTTP intentionally permits a response to arrive despite abort, strengthening lifecycle race coverage but not modelling all browser/network cancellation details. The scripted scheduler does not exhaust every interleaving, hidden-tab case, pagination path or independent endpoint failure. Old results after a case's first failed assertion remain unknown.
- Duplicate reconnects are bounded in this fixture but may result in one trailing snapshot. This is not a claim of exactly one total GET.
- The assignment covers the Studio world owner. Other surfaces, including the Project Coordination drawer/sidebar and the real backend, are outside this test's evidence unless independently audited.
