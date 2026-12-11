# False-success landing report — acceptances that claimed a landing the target never received

Assignment: `asgn-099b67295bb5` (read-only damage audit).
Audit window: measured 2026-12-12 06:40–07:20 (+08). Repos under `/mnt/rangehow/github-recovery-2026-11/`.
Everything below is reproducible from the committed evidence tables in `data/` plus plain `git`
read-only commands (see [§8 Reproduce](#8-reproduce)).

Verdict in one line: **14 acceptances are proven false landings — `landed_sha` is literally the
assignment's base commit and the worker branch has zero commits — another 4 acceptances report a
`landed_sha` that belongs to someone else's merge; and 127 branches carrying 369 commits (including
all 88 commits of `diffusion-restored`) are not in any target branch.**

---

## 1. What was checked

| # | Population | Source of the claim | Size |
|---|---|---|---|
| A | Delegations whose record carries an explicit landing assertion (`landed_sha`, `review_status=accepted`) | storage namespace `project.worker.assignment.v1` (written by the Coordinator tool `review_project_work`) | **33** |
| B | Project-dispatch review decisions (accept / rework / reject) | storage namespace `project.dispatch.documents.v2`, collection `assignments`, 8 projects | **1 517** (849 accept / 88 rework / 7 reject / 573 unreviewed) |
| C | Durable git evidence of unlanded work | local branches vs. target branch in the 7 repositories | **407 branches**, of which **127 unmerged** / **369 commits** |
| D | Where the unlanded work physically is | 118 assignment worktrees + 209 project-integration worktrees | 118 / 209 worktrees |

Ground truth is always git: a claim "landed" is true only if the worker's tip commit is an ancestor
of the project's target branch (`git merge-base --is-ancestor <tip> <target>`).

### 1.1 Where assignments are persisted — and what that costs this audit

* `data/tofu.db` (sqlite, the path the assignment suggested) is a **stale mirror**: readable with
  `sqlite3 'file:tofu.db?mode=ro&immutable=1'`, 25 316 `storage_records` rows, newest `updated_at`
  **2026-11-29 07:01:22Z** (oldest 2026-11-24). It contains **zero** records in any
  `*.worker.assignment.*` namespace (so no `landed_sha`, no `review_status`), and only 5 008
  `project.dispatch.documents.v2` rows of which 4 709 are assignment docs (the live store has 1 517
  assignment docs today). Anything read from it would describe a pre-December state.
* The live authority is the LSM store `data/tofudb-authority/` served over the `storage.v2`
  protocol; the resident client config is `data/native-storage-connection.json`. All numbers in this
  report come from that live service through read-only `record.list` / `record.get` /
  `project.dispatch.list` / `project.dispatch.get` calls (`tools/record_read.rs`).
* **Retention caveat that bounds every conclusion below:** `project.worker.assignment.v1` currently
  holds exactly **118** records for owner 1, `created_at` spanning 2026-12-11T11:43Z →
  2026-12-11T22:48Z (2026-12-11 19:43 → 2026-12-12 06:48 local, +08).
  Records older than that are gone from the namespace, so "every acceptance that ever claimed a
  landing" cannot be enumerated from records — for earlier periods only the git census in §6 is
  admissible, and the dispatch docs (which never store `landed_sha`) are the only review trail.
* Consequence for the ToFu project specifically: **zero** of its 41 live assignment records carry
  `review_status=accepted` or a `landed_sha`; ToFu's accepted population exists only in the dispatch
  ledger (350 accepts, §5) and in git (§6).

## 2. Damage — class A: proven false landing (14)

Definition (all four must hold, all verified): `review_status = accepted`, `landed_sha` present,
`landed_sha == base_commit`, and `git rev-list --count base..worker_branch = 0`.
So the acceptance asserts a landing, but the commit named as "landed" is the commit the delegation
started from and the worker produced **no commit at all**.

| assignment | project | base = landed_sha | worker branch commits | uncommitted files left in worktree (tracked-modified / untracked) | what was accepted |
|---|---|---|---|---|---|
| asgn-0a838462043a | parallel-restored | 365770d9d | 0 | 0 / 1 | Read publish script usage and hash |
| asgn-0f77fd8d5444 | parallel-restored | 365770d9d | 0 | 0 / 2 | Page-limit and mandatory-section compliance for both PDFs |
| asgn-10cc3d6bfe09 | parallel-restored | 8dcb18c5c | 0 | 0 / 1 | Probe reachable accelerators and write evidence report |
| asgn-1d7c9dca6af4 | parallel-restored | 8dcb18c5c | 0 | 0 / 2 | Make the blocked Table 27 measurement launchable and costed |
| asgn-3c05d49d7456 | parallel-restored | 365770d9d | 0 | 21 / 10 | Publish verified fixes into the canonical project folder |
| asgn-4236a8e28ffe | parallel-restored | 8dcb18c5c | 0 | 0 / 1 | Find the access path to the returned GPU server |
| asgn-45ec47faf4f6 | parallel-restored | 365770d9d | 0 | 21 / 9 | Restore dropped fix files and pin Paper A build date |
| asgn-4812eee3b9f3 | parallel-restored | 8dcb18c5c | 0 | 0 / 1 | Anonymity self-identification audit plus submission-eligibility checklist |
| asgn-519381c50696 | parallel-restored | 365770d9d | 0 | 11 / 1 | Repair Paper 3 float provenance and cross-references |
| asgn-542e01556897 | parallel-restored | 8dcb18c5c | 0 | 0 / 1 | Inventory papers, build guards, and GPU-blocked work items |
| asgn-72223bb669af | parallel-restored | 365770d9d | 0 | 0 / 1 | Paper 3 blocking items and ranked objections (small scope) |
| asgn-a2fbe01a2660 | parallel-restored | 365770d9d | 0 | 0 / 1 | Quick page check after landed fixes |
| asgn-d80db3926cdb | parallel-restored | 8dcb18c5c | 0 | 0 / 1 | Establish stated venue targets for Paper B and C4L |
| asgn-fc43537119b5 | parallel-restored | 365770d9d | 0 | 0 / 1 | Draft AI Disclosure Statement grounded in commit audit |

Column 2–5 are in `data/claims_verdicts.tsv` (`audit_class = NO_OP_FALSE_SUCCESS`); columns 6–7 come
from `data/assignment_worktrees.tsv`. `claims_verdicts.tsv` also carries the `audit_class` and
`requested_label` columns used in §4 for every one of the 33 rows.

**Severity split inside class A.** Nine of the fourteen are investigation/report tasks whose result
legitimately need not be a code commit (`…write evidence report`, `…ranked objections`,
`…venue targets`, `Quick page check…`). For those the false statement is "landed", not "done", but
the deliverable is still *unlanded*: in every one of the nine the accepted artefact survives only as
an **untracked `reports/` entry inside the worktree**, e.g.

```
asgn-0a838462043a  ?? reports/publish_usage.md
asgn-0f77fd8d5444  ?? reports/check_page_and_sections.py  ?? reports/page_and_section_compliance.md
asgn-10cc3d6bfe09  ?? reports/
asgn-1d7c9dca6af4  ?? reports/  ?? scripts/table27/
asgn-72223bb669af  ?? reports/mock_review_paper3.md
asgn-a2fbe01a2660  ?? reports/page_check_now.md
```

So the accepted evidence exists *only* on this disk, in a worktree that the integration janitor
prunes once the assignment is considered done — the acceptance has already marked it done.

The remaining five carried file-mutating briefs (`Publish verified fixes…`, `Restore dropped fix
files…`, `Repair Paper 3 float provenance…`, `Make the blocked Table 27 measurement launchable…`,
`Draft AI Disclosure Statement…`) and their work **was produced but never committed**:
`asgn-519381c50696` left 11 files modified + 1 untracked, `asgn-3c05d49d7456` 21 + 10,
`asgn-45ec47faf4f6` 21 + 9, e.g.

```
$ git -C ToFu/data/worktrees/asgn-519381c50696 status --porcelain
 M paper3/BUILD_REPORT.md
 M paper3/README.md
 M paper3/appendix/appendix_extra.tex
 M paper3/appendix/tab_pilot.tex
 M paper3/generated/appendix.tex
 M paper3/generated/body.tex
 M paper3/scripts/audit_corrections_2026_11_27.py
 M paper3/scripts/check_glyphs.sh      … 12 entries in total
```

The worker said so itself (`asgn-519381c50696` final answer):

> `integration_checkpoint` returned `LANDING_ERROR: the repository has no configured integration
> checkout`, so … I left the worktree uncommitted rather than running raw git commands.

That is the mechanism of this damage class: for the sibling projects there is no integration
checkout configured, the worker therefore cannot land, and the Coordinator's
`review_project_work(accept, land:true)` returns `ok:true` with the **base commit** as
`landed_sha` instead of failing. Damage is *silent* (acceptance looks successful) but *recoverable*
(the bytes are still in the worktree).

## 3. Damage — class B: `landed_sha` misattributed to another assignment's merge (4)

Worker branch has zero commits, and `landed_sha` is a commit that came from other work already on
the target branch (`git rev-list --count base..landed = 2`).

| assignment | landed_sha reported | worker commits | uncommitted files (tracked-modified / untracked) | what was accepted |
|---|---|---|---|---|
| asgn-8e389a39142c | 365770d9d (a prior merge) | 0 | 0 / 2 | Paper A contingency: what survives without Table 27 |
| asgn-c175ab87d984 | 365770d9d | 0 | 0 / 1 | Verify ICML 2027 and ACL/ARR calls from saved HTML |
| asgn-d0c4293cbb04 | 365770d9d | 0 | 0 / 0 | Salvage audit of the quarantined Table 27 checkpoints |
| asgn-ed133c9f164e | 365770d9d | 0 | 21 / 20 | Fix Paper 3 and Paper A anonymity breaches at source, then rebuild |

`asgn-ed133c9f164e` is the worst of these: a source-level fix brief, 41 uncommitted file changes
sitting in its worktree, accepted as "landed" on a merge commit that is 2 commits past this
assignment's own base and was authored by other work.

## 4. Classes C and D — for completeness (not damage)

* **C — 11 acceptances verified as genuinely landed**: worker tip is an ancestor of both
  `landed_sha` and the target branch (1–3 commits each). Examples: `asgn-06cd368aa526`,
  `asgn-72682cc639e1`, `asgn-ca0e397cad2b`, `asgn-e83525bd3079`.
  Caveat: "reached the target" is proven; that the *content* is what was accepted is not audited here.
* **D — 4 accepted records with no `landed_sha` at all**: `asgn-536b848baf65`,
  `asgn-a8cd5a07b643` (branch recorded, 0 commits), `asgn-8e9eae1eb5b5` and `asgn-be74af72a63b`
  (no branch recorded, 41 untracked scratch files each). These are accepted-but-unverifiable by
  record; git shows no worker commit for any of them either.

**Totals for the 33 record-level landing assertions:** 14 false (A) + 4 misattributed (B) +
4 unverifiable/empty (D) = **22 of 33 (67 %) contain no evidence that the accepted work reached the
target**; 11 (33 %) pass.

Mapping to the three labels requested by the assignment:

| requested label | rows here | count |
|---|---|---|
| `LANDED` (tip is ancestor of `landed_sha` **and** `base..landed_sha` > 0) | C | 11 |
| `NO-OP-FALSE-SUCCESS` (`tip == base`, `base..landed_sha == 0`) | A (14) + B (4) | **18** |
| `UNVERIFIABLE` (record/branch missing, or no `landed_sha` written) | D | 4 |

## 5. The dispatch ledger: 849 acceptances, 61 traceable, 14 provably unlanded

`project.dispatch.documents.v2` stores review decisions but **no landing evidence** (no
`landed_sha`, and `git_landing_publication` writes nothing into this namespace), so for this
population git plus the worker worktree is the only falsifier:

`project.dispatch.get` → `record.execution.taskId` = `project-worker:<uuid>` →
`ToFu/data/integration/worktrees/<project>/u1/project-worker-<uuid[:32]>*` → `HEAD`.

| project | accepts | worktree HEAD is ancestor of target (landed) | worktree HEAD **not** in target (unlanded) | worktree pruned (untraceable) |
|---|---|---|---|---|
| diffusion-restored | 14 | 2 | **11** | 1 |
| knowledge-restored | 137 | 25 | 0 | 112 |
| parallel-restored | 213 | 13 | 0 | 200 |
| resume | 82 | 1 | **1** | 80 |
| ToFu/data/router/1 | 13 | 2 | 0 | 11 |
| /mnt/rangehow/github-recovery-2026-11 (root) | 32 | 1 | 0 | 31 |
| ToFu | 350 | 2 | **2** | 346 |
| mtr-restored | 8 | 1 | 0 | 7 |
| **total** | **849** | **47** | **14** | **788** |

Reading rule (important, and the reason this table cannot be read as "788 false landings"):
integration worktrees are *pruned as work lands*, so `NO_WORKTREE` is consistent both with
"landed long ago and cleaned up" and with "never produced anything". Only the 61 matched rows are
positive evidence, and 14 of them (23 %) show accepted work whose commit is still outside the
target. `data/dispatch_acceptance_trace.tsv` lists all 849 rows with the matched worktree head,
dirty count and ancestry verdict.

## 6. Durable git census — what is still unlanded (127 branches / 369 commits)

Full table: `data/unmerged_branches.tsv` (repo, branch, commits ahead, commits behind, first/last
commit date, first/last subject). Summaries:

| repo | target | local branches | merged | **unmerged** | **commits outside target** |
|---|---|---|---|---|---|
| ToFu | main | 293 | 201 | **91** | **245** |
| knowledge-restored | main | 49 | 32 | **16** | **20** |
| diffusion-restored | master | 12 | 0 | **11** | **88** |
| parallel-restored | main | 39 | 32 | **6** | **10** |
| mtr-restored | master | 2 | 0 | **1** | **4** |
| root `/mnt/…/github-recovery-2026-11` | main | 9 | 6 | **2** | **2** |
| resume | main | 3 | 2 | 0 | 0 |
| **total** | | **407** | 273 | **127** | **369** |

Highest-value unlanded work (ordered by commits that never reached a target):

1. **diffusion-restored — 11 branches / 88 commits, and *nothing* is merged into `master`.**
   `notes/recovery-status` (20), `release/recovered-v1` (19), `work/silentfix` (19),
   `work/niucompat` (6), `work/cpt` (5), `work/sft` (5), `work/tf5` (5), `work/base` (3),
   `work/fp64` (3), `work/eval` (2), `recovered/full` (1). All 13 traceable dispatch
   acceptances in this project rest on branches in this list — the review notes literally cite them
   ("Accepted on `work/sft @ 60351b9`") — yet `master` (7f1a75b) contains none of them.
   **This project's acceptance flow never merged anything at all.**
2. **ToFu — 91 branches / 245 commits**, dominated by feature work with no merge into `main`:
   `fix/native-attended-token-budget` (39), `feat/rust-novelty-ccfa-engine` (12),
   `fix/native-browser-turns` (10), `fix/native-coordinator-report-authority` (10),
   `fix/native-image-message-foundation` (10), `fix/native-scheduled-compaction-resident` (8),
   `fix/native-scheduled-model-route` (8), `fix/execution-admission-integrity` (7),
   `audit/native-media-catalog` (6), `fix/native-conversation-catalog-etag` (6), … each tens to
   thousands of commits behind `main`, so none of them re-merges cleanly without work.
3. **knowledge-restored — 16 branches / 20 commits**, including four *fresh* `worker/asgn-*`
   single-commit deliveries from 2026-12-12 (`asgn-31b7726c1ba8`, `asgn-a2af80bdb436`,
   `asgn-bc529b456c38`, `asgn-e7284a3eb02f`) that are still unreviewed (`review_status` absent) and
   therefore will be accepted-or-rejected against unlanded branches.
4. **parallel-restored — 6 branches / 10 commits** plus the 18 record-level false/misattributed
   landings of §2–§3 whose payload is uncommitted in the worktrees.
5. **mtr-restored — `reconcile/wip-2026-11-15` (4 commits, "fix: address review round 1 (D1-D8)")**
   and the **root repo — `worker/asgn-1eff114b882f` ("Paper A′: handoff patch …") and
   `worker/asgn-7f7a01ae815c` ("Reconcile ICML 2027 venue record …")**, each 1 unmerged commit.

### 6.1 `worker/*` branches in the sibling repositories (read-only check)

| repo | target | `worker/*` branches | merged into target | unmerged (commits beyond merge base) |
|---|---|---|---|---|
| knowledge-restored | main | 35 | 31 | **4** — `worker/asgn-31b7726c1ba8`(1), `worker/asgn-a2af80bdb436`(1), `worker/asgn-bc529b456c38`(1), `worker/asgn-e7284a3eb02f`(1) |
| parallel-restored | main | 34 | 34 | 0 |
| diffusion-restored | master | 0 | 0 | 0 (its work is on `work/*` / `notes/*`, see above) |
| mtr-restored | master | 0 | 0 | 0 (its work is on `reconcile/wip-2026-11-15`) |
| resume | main | 1 | 1 | 0 |
| root `/mnt/…/github-recovery-2026-11` | main | 8 | 6 | **2** — `worker/asgn-1eff114b882f`(1), `worker/asgn-7f7a01ae815c`(1) |

No repository was locked; all six were readable and quiescent, and no command in this audit mutated
any of them (no fetch, no checkout, no reset, no gc).

The four knowledge-restored `worker/asgn-*` deliveries are the most actionable single item in the
whole census: they are 1-commit, same-day, `status=completed`, `review_status` still absent — i.e.
work that is about to be reviewed against a target branch that does not contain it.

## 7. Where the unlanded bytes are, and what blocks re-landing

* **118/118 assignment worktrees still exist** under `ToFu/data/worktrees/asgn-*` (registered
  against the sibling repos). **76 are dirty; 16 carry edits to tracked files.**
  → Full inventory: `data/assignment_worktrees.tsv`.
* **209 project-integration worktrees** under `ToFu/data/integration/worktrees/<project-hash>/u1/`:
  **113 dirty, 98 with `HEAD` outside the target, 19 both dirty and unlanded.**
  → `data/integration_worktree_census.tsv`, `data/integration_worktree_dirty.tsv`.
* **Project checkouts are clean enough to receive merges** — per-project dirty state
  (`data/project_checkout_state.tsv`), split as tracked-modified / deleted / untracked:

| repo | target | modified | deleted | untracked | blocks a re-merge? |
|---|---|---|---|---|---|
| ToFu | main | 0 | 0 | 0 | no |
| parallel-restored | main | 0 | 0 | 0 | no |
| resume | main | 0 | 0 | 0 | no |
| mtr-restored | master | 0 | 0 | 0 | no |
| diffusion-restored | master | 0 | 0 | 1 | no |
| knowledge-restored | main | 2 | 0 | 7 | no (2 modified files only) |
| root `/mnt/…/github-recovery-2026-11` | main | 0 | 0 | 41 | no (untracked only) |

  Interactive merges are therefore **not** blocked by dirty trees in any of the seven repos.
* One observed transient worth recording: at 06:36 the ToFu checkout reported **1 186**
  `git status --porcelain` entries and at 07:02 reported 0 — a landing/`cargo`-scale rewrite was in
  flight on the shared checkout while this audit started. No audit command wrote to any repo.

## 7.1 Immediate recovery order (proposed, ordered by damage × recoverability)

1. `diffusion-restored`: merge `work/base` → `work/cpt` → `work/sft` → `work/tf5` →
   `work/niucompat` → `work/silentfix`/`release/recovered-v1` → `notes/recovery-status` in lineage
   order (they are 1 commit behind `master`, so a fast-forward chain is plausible); nothing has ever
   been merged there. 88 commits, 14 dirty worktrees.
2. ToFu: re-base/merge the 14 `fix/native-*` and `feat/*` branches with >3 commits (**39 + 12 + 10 +
   10 + 10 + 8 + 8 + 7 + 6 + 6 + 5 + 4 + 4 + 4 = 133 commits**), each thousands of commits behind
   `main` → expect conflicts, schedule them as regular re-land tasks rather than bulk merges.
3. `parallel-restored`: commit the unlanded worktree payloads first (§2/§3: 21+10, 21+9, 11+1,
   21+20 files), then merge the 6 leftover `work/*` branches. The 18 false/misattributed acceptances
   all point at this project.
4. `knowledge-restored`: commit and land the four fresh 2026-12-12 `worker/asgn-*` deliveries
   (`asgn-31b7726c1ba8`, `asgn-a2af80bdb436`, `asgn-bc529b456c38`, `asgn-e7284a3eb02f`) before they are
   reviewed against a target that lacks them; then the 12 older `work/*` branches.
5. `mtr-restored` `reconcile/wip-2026-11-15` (4 commits) and the root repo's two 1-commit
   `worker/asgn-*` branches.
6. Process fixes implied by the data: make `review_project_work(accept, land:true)` **fail closed**
   when no integration checkout exists or when the worker tip is not a descendant of the branch the
   acceptance claims; require a non-empty commit range before writing `landed_sha`; and stop pruning
   unlanded worktrees (or commit their residue to the worker branch) so accepted-but-unlanded
   evidence is not disposable.

## 8. Reproduce

Evidence tables (all plain TSV, committed with this report):

| file | contents |
|---|---|
| `data/claims_verdicts.tsv` | the 33 landing assertions + per-row git verdict + worktree residue |
| `data/dispatch_acceptance_trace.tsv` | 849 dispatch acceptances + worktree-head ancestry verdict |
| `data/unmerged_branches.tsv` | 127 unmerged branches with commit counts, dates, subjects |
| `data/assignment_worktrees.tsv` | 118 assignment worktrees, dirty/tracked-edit counts |
| `data/integration_worktree_census.tsv` | 209 integration worktrees: head, dirty, ancestry |
| `data/integration_worktree_dirty.tsv` | per-worktree modified/deleted/untracked split |
| `data/project_checkout_state.tsv` | dirty state of the 7 project checkouts |
| `tools/record_read.rs` | the read-only storage reader used to obtain the records |

Read-only storage access (works against the live service, no writes):

```bash
# copy tools/record_read.rs to packages/tofu-storage-client/src/bin/record_read.rs, then
cargo build --locked -p tofu-storage-client --bin record_read
B=target/debug/record_read
C=data/native-storage-connection.json
$B $C record.list '{"namespace":"project.worker.assignment.v1","user_id":1,"prefix":"1:","limit":1000}' --page
$B $C project.dispatch.list '{"project_path":"/mnt/rangehow/github-recovery-2026-11/parallel-restored","collection":"assignments","prefix":"","limit":64}' --page
$B $C project.dispatch.get  '{"project_path":"…/parallel-restored","collection":"assignments"}' --ids ids.txt
```

Per-row git verdict (the definition used by `data/claims_verdicts.tsv`):

```bash
R=<repo>; B=<worker branch>; L=<landed_sha>; T=$(git -C $R rev-parse --abbrev-ref HEAD)
git -C $R rev-list --count <base>..$B                                 # 0 ⇒ worker produced nothing
git -C $R merge-base --is-ancestor $B $T                             # exit 0 ⇒ work is in target
[ "$L" = "<base>" ]                                                  # true ⇒ landed_sha is the base commit
```
