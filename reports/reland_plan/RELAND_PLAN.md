# Re-landing plan — knowledge-restored and diffusion-restored

Assignment `asgn-4cefe0db1fab`, following the false-success audit
`asgn-099b67295bb5` (`reports/landing_audit/false_success_report.md`).
Measured 2026-12-12 against the live repos at `/mnt/rangehow/github-recovery-2026-11/`.
All numbers below are reproducible with the read-only commands in [§8](#8-reproduce);
per-branch rows are in `knowledge_restored_branches.tsv` and
`diffusion_restored_branches.tsv` in this directory.

**Nothing was merged.** No ref, index, or working tree in either source repo was written.

## Headline

| repo | unmerged branches | commits (sum over branches) | **distinct commits** | merges that land 100 % | conflicts |
|---|---|---|---|---|---|
| diffusion-restored | 11 | 88 | **20** | **1** (`notes/recovery-status`) | **0** |
| knowledge-restored | 16 | 20 | 20 | 3 worth taking | 57 paths across 8 branches |

Two corrections to the audit's framing, both material to the plan:

1. **diffusion-restored's "88 commits" is a sum over branches, not 88 pieces of work.**
   Every one of the 11 branch tips is an ancestor of `notes/recovery-status`, so the union is
   **20 distinct commits**. One merge lands all 11 branches and all 88 summed commits.
2. **"Unmerged" does not mean "unlanded" at the content level.** In knowledge-restored, 55 of
   the 63 files in `worker/asgn-e7284a3eb02f` and all of `work/plan-and-audits`,
   `work/resource-plan`, `work/sentence-audit` are already byte-identical in `main` — their work
   was hand-imported by salvage commits, not by merging.

## 0. How to read this plan (the one methodological trap)

**`git diff main..branch` is not the merge result, and taken at face value it invents reverts.**
These branches are 7–198 commits behind. On a behind branch, `git diff main..branch` reports
every file that `main` gained *as a deletion*, which a real merge would never perform.

Worked example: `work/paper-c-mechanism` looks catastrophic under `git diff main..branch` for
`paper/mechanism/tables/numbers.json` (it "deletes" `app.cells.*` and `dl.cuda.*`). But the
branch never touched that file — the three-way check shows branch == merge-base, so a merge
silently keeps `main`'s version. The file is not at risk.

So each file was classified three ways (base `mb` / branch / `main`): `ALREADY_IN_TARGET`,
`ADD_NEW_CLEAN`, `ADD_ADD_DIVERGED`, `CLEAN_APPLY`, `DIVERGED_BOTH_CHANGED`,
`BRANCH_UNCHANGED_TARGET_MOVED`, delete variants. Only `DIVERGED_*` / `ADD_ADD_DIVERGED` can
lose `main`'s content. That classification is cross-checked against `git merge-tree`: for every
branch, `DIVERGED_BOTH_CHANGED + ADD_ADD_DIVERGED` matches the merge-tree conflict set
(§3), which is why the two methods are quoted together everywhere below.

## 1. diffusion-restored — one branch, one merge, zero conflicts

`master` (`7f1a75b`) is **not** the project: 190 tracked files. The research tree is commit
`f1b3fca` ("WIP snapshot … 2026-11-17"), reachable from `recovered/full` and as a child of
`master~1`. `RECOVERY_STATUS.md` (on `notes/recovery-status`) states this and matches what git
shows: 160 of master's 189 project files are byte-identical to the snapshot's copies.

The branch graph is a single stack, verified with an 11×11 `merge-base --is-ancestor` matrix:

```
f1b3fca recovered/full (2519 adds)
  ├── work/base fc6fff6 ──┬── work/sft 60351b9
  │                       ├── work/niucompat 4c868b9 ── work/tf5 02feba6
  │                       ├── work/cpt 727bbfa     work/eval f175c4b
  │                       └── work/fp64 fca1c94
  └── release/recovered-v1 e8faf8a  ==  work/silentfix (same object, same sha)
        └── notes/recovery-status 04d7f70   ← unique maximal tip
```

| branch | tip | ahead | files in merge | merge-tree | conflicts | bucket |
|---|---|---|---|---|---|---|
| **notes/recovery-status** | 04d7f70 | 20 | 2608 | exit 0 | 0 | **A — merge** |
| release/recovered-v1 | e8faf8a | 19 | 2607 | exit 0 | 0 | D (ancestor) |
| work/silentfix | e8faf8a | 19 | 2607 | exit 0 | 0 | D (same object as above) |
| recovered/full | f1b3fca | 1 | 2549 | exit 0 | 0 | D (ancestor) |
| work/base | fc6fff6 | 3 | 2566 | exit 0 | 0 | D (ancestor) |
| work/cpt | 727bbfa | 5 | 2569 | exit 0 | 0 | D (ancestor) |
| work/eval | f175c4b | 2 | 2569 | exit 0 | 0 | D (ancestor) |
| work/fp64 | fca1c94 | 3 | 2552 | exit 0 | 0 | D (ancestor) |
| work/niucompat | 4c868b9 | 6 | 2571 | exit 0 | 0 | D (ancestor) |
| work/sft | 60351b9 | 5 | 2576 | exit 0 | 0 | D (ancestor) |
| work/tf5 | 02feba6 | 5 | 2570 | exit 0 | 0 | D (ancestor) |

Buckets: **A = 1, D = 10** (all ten superseded *by a sibling*, proven by ancestry — not by
"already in the target", which they are not).

**What the single merge does:** +2546 files, modifies 61 of master's 190 tracked files, deletes
`.tofu/file-history/.gitignore` (master-only). Tree goes 190 → 2735 files, ~3.59 GB of blob
content, including `evaluation_results_old0125/`, `ppl/`, `ablation/`, `reasoning_tasks/` and
`rebuttal_mkMw.md`, which exist nowhere else. Of the 61 modified files, **29** are
snapshot-vs-master content differences (exactly the `RECOVERY_STATUS.md` claim) and the other
**32** are the work branches' fixes layered on top.

**Partial landing is impossible.** Merging any single `work/*` branch still imports 2552–2576
files, because every branch is snapshot-based. There is no "just the FP64 fix" merge; it is
all-or-nothing at tree level. If the owner wants master to stay a 190-file subset, the fixes
must be cherry-picked as file-level patches, which is a different (and unscheduled) job.

### Owner decisions for diffusion

1. **Accept the tree import.** This changes the repo's identity from a 189-file subset to the
   full 2 735-file research tree, and is the only way the reported artefacts reach `master`.
   Everything publishable is currently invisible to a reader of `master`.
2. **Reconcile the 29 replaced code files.** They are the code that produced every reported
   number: `eval/main.py`, `eval/config.py`, `eval/engine/simple_evaluator.py`,
   `eval/data/eval_collators.py`, `modeling/modeling_niu{,_daum,_correct_loss,_with_token_change}.py`,
   `llada/modeling_llada{,_sdpa}.py`, `pretrain/main.py`, `bd3lm/modeling_bd3lm.py`,
   `collators/__init__.py`, `utils/load_dataset.py`, plus `hope/` launcher files. `RECOVERY_STATUS.md`
   asserts the snapshot is the live server state and master is the stale subset; that assertion
   is the only evidence for direction, and it is not independently checkable from git alone.
   Diff 2–3 of them by hand before merging.
3. `.tofu/file-history/.gitignore` disappears. Trivial, but it is the only deletion.

## 2. knowledge-restored — 16 branches, 3 worth taking

`main` = `4e8fc71`. 32 of 48 non-main branches are already ancestors of `main` (ahead = 0) and
need no action. The 16 that carry work split cleanly into four groups. Note the checkout is
**not clean**: `review/gate.json` and `review/gate-report.md` are modified and 7 untracked
`.tofu/memories/*` files exist — pre-existing, not mine; any merge must preserve them.

### A — paper-critical, land these (merge-tested clean)

| branch | commits | why it matters | 3-way | merge-tree | conflicts |
|---|---|---|---|---|---|
| `worker/asgn-a2af80bdb436` | 1 | Rewrites Paper A's **threats-to-validity** bullet that understated the stores used (claims 0.6B/1.5B while the paper reports 3B/7B cells); rebuilds `paper/main.pdf` (39 pp) | `CLEAN_APPLY` ×2 | exit 0 | 0 |
| `worker/asgn-bc529b456c38` | 1 | Answers whether the 9000-char article cap inflates the **reported** judge-audit fabrication rate 202/300 = 0.6733 → verdict NOT-MATERIAL (+1.4 pp, worst case +2.5 pp) | `ADD_NEW_CLEAN` ×3 | exit 0 | 0 |
| `worker/asgn-31b7726c1ba8` | 1 | Ledger arithmetic audit of Paper B's reported tables, **28/28 rows PASS**, plus a re-runnable row checker | `ADD_NEW_CLEAN` ×2 | exit 0 | 0 |

All three are 7 commits behind `1bf49847e`, touch disjoint paths, and apply cleanly. None of
them competes with the other five conflicts below.

### A — manuscript branches to **refuse** as merges (3)

Merging any of these does not "land" it; it hands a human 5–6 conflicted manuscript files whose
easy resolution is exactly revert. Salvage hunks instead.

| branch | 3-way | merge-tree | conflicts |
|---|---|---|---|
| `work/paper-a-evidence` | `DIVERGED` 6, already-in-target 3 | exit 1 | 6 files: `paper/main.tex`, `sections/{analysis,conclusion,intro,realdata}.tex`, `figs/check_numbers.py` |
| `work/paper-b-negative` | `DIVERGED` 4, already-in-target 1 | exit 1 | 3 files (`README.md` auto-merges): `allocation/{main.tex,main.pdf,scripts/check_numbers.py}` |
| `work/paper-c-mechanism` | `DIVERGED` 5, `ADD_ADD` 1, already-in-target 2 | exit 1 | 5 files: `mechanism/{main.tex,Makefile,README.md}`, `mechanism/main.pdf` (binary), and add/add `mechanism/scripts/check_artifacts.py`. `scripts/common.py` diverges but **auto-merges** — see F4 |

### B — one partial salvage (1)

`worker/asgn-e7284a3eb02f` (63 files, 8 not already in `main`): **55 files are already
byte-identical in `main`** — the paper evidence, ledger, 2×2 and gate record were hand-imported
by `a5ad3de` ("…project memory excluded"). What is left: 5 `.tofu/memory/` files that commit
deliberately excluded, plus 3 `reports/gpu_probe/` logs. Conflicts: 2 (`queue.sh`,
`20261211T123822Z.log`). Salvage the GPU-probe logs only.

### C — review artefact, optional (1)

`work/committee-review-final` — adds `review/llm_review_submission/committee.json` (round-4
review of the final A/B/C PDFs), CLEAN, merge-tree exit 0. It duplicates the path used by
`work/committee-review-history` (round-3, 4 commits); the two are not ancestor-related, so
merging both means resolving the same file twice. Take `-final` only.

### D — superseded, do not merge (8)

| branch | reason | evidence |
|---|---|---|
| `work/committee-review-history` | superseded by `-final` (same path, round-3 vs round-4) | 14/3 lines differ in `committee.json` |
| `work/supplementary-package` | `main` already has a **newer, larger** package | main 145 files vs branch 85; 42 identical, **38 add/add where main's copy is newer**, only 5 paths unique to the branch |
| `work/plan-and-audits` | `VERIFIED_PLAN.md` already in `main` | 2/2 `ALREADY_IN_TARGET` |
| `work/resource-plan` | `RESOURCE_PLAN.md` already in `main` | 2/2 `ALREADY_IN_TARGET` |
| `work/sentence-audit` | `PAPER_SENTENCE_AUDIT.md` already in `main` | 2/2 `ALREADY_IN_TARGET` |
| `work/docs-drafts` | main's `AI_DISCLOSURE_DRAFT.md` is newer (branch drops the ICML-2027 naming-conflict analysis) | add/add |
| `work/docs-audits` | main's `SUBMISSION_READINESS_2026-11-25.md` is newer | add/add |
| `work/docs-impacts` | main's `IMPACT_STATEMENTS_DRAFT.md` is newer (branch drops §0.4 ICML-2027 authority) | add/add |

### Bucket counts (knowledge-restored, 16 unmerged)

| bucket | count | branches |
|---|---|---|
| A — paper-critical, landed | 3 | a2af80bdb436, bc529b456c38, 31b7726c1ba8 |
| A — manuscript, refused | 3 | paper-a-evidence, paper-b-negative, paper-c-mechanism |
| B — partial salvage | 1 | e7284a3eb02f (3 of 8 files) |
| C — review artefact | 1 | committee-review-final |
| D — superseded | 8 | see table above |

Plus **32 already-merged branches** (ahead = 0) needing no action.

## 3. Conflict list (authoritative, from `git merge-tree`)

57 conflict paths across 8 branches; no conflicts exist in diffusion-restored.

**No branch in knowledge-restored silently reverts `main`.** For all three manuscript branches
the merge-tree result differs from `main` *only* on conflicted files — the dangerous changes are
never buried in a clean auto-merge. The risk is entirely in how a human resolves them. Binary
`main.pdf` conflicts keep `main`'s copy automatically, so they are flagged but not content-changed.

| branch | paths |
|---|---|
| `work/supplementary-package` | **38**, all add/add: 26 under `supplementary/out/analysis/`, 9 under `supplementary/sources/`, plus `README.template.md`, `build.py`, `verify.py`, `out/MANIFEST.sha256`, `out/README.md` |
| `work/paper-a-evidence` | 6: `paper/main.tex`, `paper/sections/{analysis,conclusion,intro,realdata}.tex`, `paper/figs/check_numbers.py` |
| `work/paper-c-mechanism` | 5: `paper/mechanism/{main.tex,main.pdf,Makefile,README.md}`, `scripts/check_artifacts.py` (add/add) |
| `work/paper-b-negative` | 3: `paper/allocation/{main.tex,main.pdf,scripts/check_numbers.py}` (`README.md` auto-merges) |
| `worker/asgn-e7284a3eb02f` | 2: `directions/B_supervision/results/run/queue.sh`, `reports/gpu_probe/20261211T123822Z.log` |
| `work/docs-{audits,drafts,impacts}` | 1 each, add/add on the doc main already has newer |

Cross-check: for every branch the merge-tree conflict set equals the classifier's
`DIVERGED_BOTH_CHANGED + ADD_ADD_DIVERGED` set (modulo files whose changes do not textually
overlap, e.g. `README.md`, which diverge but auto-merge).

## 4. Recommended merge order

### knowledge-restored

Zero-claim-change evidence first, the one manuscript edit last, so the only paper-visible
change is reviewed against a tree that already contains the audited numbers.

1. **`worker/asgn-bc529b456c38`** — 3 new files under `results/prereg_a/`, disjoint, exit 0.
2. **`worker/asgn-31b7726c1ba8`** — 2 new files under `directions/B_supervision/results/ledger/`, disjoint, exit 0.
3. **`worker/asgn-a2af80bdb436`** — the only one that edits `paper/` and rebuilds `paper/main.pdf`; review the PDF, then merge.
4. *(optional)* **`work/committee-review-final`** — disposable review artefact, no paper effect.
5. **`worker/asgn-e7284a3eb02f`** — do **not** merge. `git checkout worker/asgn-e7284a3eb02f -- reports/gpu_probe/20261211T1238{22Z.log,28Z.json,28Z.log}` only. The 5 `.tofu/memory/` files were excluded from `main` by decision (`a5ad3de`), not by accident.

Do not merge: `work/paper-{a-evidence,b-negative,c-mechanism}` (salvage hunks),
`work/supplementary-package`, `work/committee-review-history`,
`work/docs-{audits,drafts,impacts}`, `work/{plan-and-audits,resource-plan,sentence-audit}`.

Each merge changes the base for the next; steps 1–2 were merge-tested against `4e8fc71`, not
against each other's results. They touch disjoint paths, so the composition is safe, but
re-run the merge-tree check before each if `main` moves in between.

### diffusion-restored

1. **Owner accepts the tree import** (§1 decisions 1–3).
2. **Merge `notes/recovery-status` only.** It lands all 11 branches and all 88 summed commits
   (20 distinct) in one merge with zero conflicts, and deletes exactly one file.
3. Take nothing else. Every other branch is its ancestor; merging any of them afterwards is a
   no-op at best and re-introduces the full snapshot at worst.

## 5. Flaggery — reported numbers and claims that change

| # | item | what changes | direction |
|---|---|---|---|
| F1 | `worker/asgn-a2af80bdb436` | Paper A threats-to-validity bullet: "uses 200 Wikipedia articles and 0.6B/1.5B stores" → states which cells exist at which size (in-model QL routing 0.6B only; 1.5B store end-to-end; 3B/7B containment, self-BM25, recite+read). No limitation removed; cites `appendix.tex:657-676`, `tab:app-scale-real`, n=649. Rebuilds `main.pdf`. | claim scoping, not a number |
| F2 | `work/paper-a-evidence` | If resolved toward the branch, reverts main's later corrections across 6 manuscript files — `main` has 7 commits on `main.tex`, 9 on `realdata.tex`, 5–7 on the section files since the branch's base. | **regression** |
| F3 | `work/paper-b-negative` | Reverts `\usepackage{icml2027}` → `icml2026` (venue), drops the "pre-registered 30-epoch primary is a different protocol" disclosure, and reverts allocation tables + `\nm{primary.scored}` wiring. | **regression** |
| F4 | `work/paper-c-mechanism` | Conflicted surface is `main.tex`, `Makefile`, `README.md`, `check_artifacts.py`. **Corrected against the first reading:** `scripts/common.py` and `tables/numbers.json` *look* like reverts under `diff main..branch` (the branch lacks `REPL_ARMS = [bf16, bf16_fp32opt, fp32, kahan, sr]` and the `app.cells.*` keys) but both **auto-merge back to `main`'s version** — verified: the merged `common.py` still contains `REPL_ARMS`, and `diff main..merged` for that file is empty. Only the 4 conflicted files are at risk. | conflicted files only |
| F5 | `work/supplementary-package` | 38 add/add paths where main's package is newer; branch's `supplementary/out/analysis/*/tables/numbers.json` and `tab_headline.tex` are an older copy of reported numbers. Merging in the branch's favour resurrects stale numbers under `supplementary/`. | **regression** |
| F6 | `worker/asgn-e7284a3eb02f` | Re-adds the 5 `.tofu/memory/` files that `a5ad3de` deliberately excluded from `main` ("project memory excluded"). Not a number; a policy decision. | decision |
| F7 | diffusion `notes/recovery-status` | Replaces 29 model/eval source files (`eval/*`, `modeling/*`, `llada/*`, `pretrain/main.py`) — the code that produced every reported number. Direction asserted by `RECOVERY_STATUS.md` only. | **verify first** |

## 6. Verification performed

- `merge-base --is-ancestor` 11×11 matrix (diffusion) — proves the stack and the single maximal tip.
- `git merge-tree --write-tree --name-only <target> <branch>` for 10 diffusion + 16 knowledge
  branches. Each repo denied object writes (`fatal: failure to merge` / `insufficient permission
  for adding an object to repository database`), so the merges were computed in a scratch repo
  whose `.git/objects/info/alternates` points at the source repo — the source object stores were
  read, never written, and no ref, index, or worktree was touched.
- 3-way per-file classification for all 190 touched files in knowledge-restored, cross-checked
  against the merge-tree conflict sets.
- Tree-level counts via `git ls-tree`/`git diff --name-status` (190 → 2735 files; 61 modified,
  1 deleted).
- Content-level inspection of the specific claim/number edits quoted in §5.
- Branch sets cross-checked against the audit's independent census
  (`reports/landing_audit/data/unmerged_branches.tsv`, landed on `main` as `e2fc2bf7a`):
  **exact match — the same 16 knowledge-restored and 11 diffusion-restored branch names, zero
  set difference.** My per-branch commit counts also reproduce the audit's totals (20 for
  knowledge-restored; 88 summed for diffusion-restored, which the audit reports as "88 commits"
  and which collapses to 20 distinct commits — see the headline table).

## 7. What I did not do

- Did not merge, rebase, checkout, or stash anything in either repo; did not create worktrees there.
- Did not run the paper build, the ledger checker, or `judge_audit_truncation.py`; the three
  "A" branches are merge-tested only, not executed.
- Did not verify the direction of the 29 diffusion code-file replacements beyond reading
  `RECOVERY_STATUS.md` (F7).
- Did not audit the 32 already-merged knowledge branches' content, only their ancestry.

## 8. Reproduce

```bash
K=/mnt/rangehow/github-recovery-2026-11/knowledge-restored
R=/mnt/rangehow/github-recovery-2026-11/diffusion-restored

# branch / commit counts
git -C $K rev-list --count main..worker/asgn-a2af80bdb436          # 1
git -C $R rev-list --count master..notes/recovery-status           # 20 distinct (not 88)

# the whole diffusion stack is subsumed by one tip
for b in release/recovered-v1 work/silentfix recovered/full work/base work/cpt \
         work/eval work/fp64 work/niucompat work/sft work/tf5; do
  git -C $R merge-base --is-ancestor $b notes/recovery-status && echo "ok $b"
done

# merge test (writes only to the scratch repo's own object store)
S=$(mktemp -d); git -C $S init -q
mkdir -p $S/.git/objects/info && echo "$K/.git/objects" > $S/.git/objects/info/alternates
git -C $S merge-tree --write-tree --name-only \
    $(git -C $K rev-parse main) $(git -C $K rev-parse worker/asgn-a2af80bdb436)   # exit 0, no paths
git -C $S merge-tree --write-tree --name-only \
    $(git -C $K rev-parse main) $(git -C $K rev-parse work/paper-a-evidence)      # exit 1, 6 paths

# the classifier's key distinction: branch vs base vs target
f=paper/mechanism/tables/numbers.json
git -C $K rev-parse work/paper-c-mechanism:$f $(git -C $K merge-base main work/paper-c-mechanism):$f
# identical => the merge keeps main's newer version; nothing is reverted
```
