# Re-land audit — which "landed" worker branches never reached `main`, and what is recoverable

Task: `asgn-bdf025417c2f`. Re-verification of `reports/landing_audit/false_success_report.md`
(commit `09e001b24` lineage) performed **mechanically, against git only**, plus a recovery ref
`reland/tofu-2026-12`.

`main` was never written: `main` before = `main` after = `94e75c7e979a2ec7126f460a1ececb403a96532c`.
All merges happened in a throwaway worktree
(`data/worktrees/asgn-bdf025417c2f/.reland-run`, registered on `reland/tofu-2026-12`, removed
after use). No command touched the canonical checkout.

---

## 1. What the prior audit claims (quoted)

`false_success_report.md` §2 "Damage — class A: proven false landing (14)" and §3 "class B:
`landed_sha` misattributed to another assignment's merge (4)" are the complete "reported
`accepted`/landed while nothing merged" population: **18 acceptance records**. Their machine
form is `data/claims_verdicts.tsv`, rows with `audit_class ∈ {NO_OP_FALSE_SUCCESS,
MISATTRIBUTED_LANDED_SHA}`; extracted verbatim to `data/false_success_18.tsv`
(assignment · project · base · worker head):

| # | assignment | project | base = worker head |
|---|---|---|---|
| 1 | asgn-0a838462043a | parallel-restored | 365770d9d |
| 2 | asgn-0f77fd8d5444 | parallel-restored | 365770d9d |
| 3 | asgn-10cc3d6bfe09 | parallel-restored | 8dcb18c5c |
| 4 | asgn-1d7c9dca6af4 | parallel-restored | 8dcb18c5c |
| 5 | asgn-3c05d49d7456 | parallel-restored | 365770d9d |
| 6 | asgn-4236a8e28ffe | parallel-restored | 8dcb18c5c |
| 7 | asgn-45ec47faf4f6 | parallel-restored | 365770d9d |
| 8 | asgn-4812eee3b9f3 | parallel-restored | 8dcb18c5c |
| 9 | asgn-519381c50696 | parallel-restored | 365770d9d |
| 10 | asgn-542e01556897 | parallel-restored | 8dcb18c5c |
| 11 | asgn-72223bb669af | parallel-restored | 365770d9d |
| 12 | asgn-8e389a39142c | parallel-restored | 8dcb18c5c (landed_sha 365770d9d) |
| 13 | asgn-a2fbe01a2660 | parallel-restored | 365770d9d |
| 14 | asgn-c175ab87d984 | parallel-restored | 8dcb18c5c (landed_sha 365770d9d) |
| 15 | asgn-d0c4293cbb04 | parallel-restored | 8dcb18c5c (landed_sha 365770d9d) |
| 16 | asgn-d80db3926cdb | parallel-restored | 8dcb18c5c |
| 17 | asgn-ed133c9f164e | parallel-restored | 8dcb18c5c (landed_sha 365770d9d) |
| 18 | asgn-fc43537119b5 | parallel-restored | 8dcb18c5c |

The report's one-line verdict (verbatim): *"14 acceptances are proven false landings —
`landed_sha` is literally the assignment's base commit and the worker branch has zero commits —
another 4 acceptances report a `landed_sha` that belongs to someone else's merge; and 127 branches
carrying 369 commits (including all 88 commits of `diffusion-restored`) are not in any target
branch."*

**Fact that reframes the whole question: all 18 rows (and all 33 rows of `claims_verdicts.tsv`)
belong to `parallel-restored`, `knowledge-restored` and the umbrella repo
`/mnt/rangehow/github-recovery-2026-11` — not one of them belongs to ToFu.** ToFu's own accepted
population exists only in the dispatch ledger (§5 of the prior report: 350 accepts, 4 traceable,
346 pruned) and in git (§6: 91 unmerged branches / 245 commits).

## 2. Mechanical verification of every listed commit

Script: `reports/landing_audit/reland_verify.sh` (re-runnable, read-only). It runs, **in the owning
repository named by the row's `project` column**, the four tests the assignment specifies, plus the
literal test against ToFu's `main`. Output: `data/reland_verify.tsv` (33 rows).

| sha | claimed status (`audit_class`) | `--is-ancestor <sha> <own target>` exit | commits ahead of target | files not in target | `--is-ancestor <sha> ToFu main` exit |
|---|---|---|---|---|---|
| 365770d9d (×8 rows, base of 9,11,1,2,5,7,13,18) | NO_OP_FALSE_SUCCESS | 0 | 0 | 0 | 128 |
| 8dcb18c5c (×10 rows, base of 3,4,6,8,10,12,14,15,16,17) | NO_OP_FALSE_SUCCESS / MISATTRIBUTED | 0 | 0 | 0 | 128 |
| 1a9e5cf96, a5ad3de87, b1a26fb64, 2b7c79b87, 73e7f570a, 7e18ddfb2, dc3e1ae72, 1d9acda58, 31735b4c2, 30bd7d166, facaab44c (11 rows) | WORK_REACHED_TARGET (LANDED) | 0 | 0 | 0 | 128 |
| e48d6fa9e (×4 rows: asgn-536b848baf65, asgn-8e9eae1eb5b5, asgn-a8cd5a07b643, asgn-be74af72a63b) | NO_LANDED_SHA (UNVERIFIABLE) | 0 | 0 | 0 | 128 |

Reading:

* **Every one of the 33 claim heads is an ancestor of its own repository's target branch**
  (`--is-ancestor` exit 0, 0 commits ahead, 0 differing files). The claims that failed did not fail
  because the commit is missing from the target — the commit *is* the base commit that was already
  in the target. The damage was the **absence of a commit**, not a misplaced merge, exactly as the
  prior report said.
* **The literal test the assignment asked for is undefined for this claim set**: `main` of ToFu does
  not contain these objects at all (`git merge-base --is-ancestor` exits **128** — bad object — for
  all 33 rows). `git -C <sibling> merge-base --is-ancestor <sha> ToFu/main` cannot return "landed"
  for foreign-repo commits; the owning repo is the only meaningful oracle.

## 3. Classification

| class | definition | count | population |
|---|---|---|---|
| **EMPTY** | worker produced no commit beyond base (`rev-list --count target..sha == 0`, sha == base) | **22** | the 18 false/misattributed acceptances (class A + B) + the 4 `NO_LANDED_SHA` records |
| **ALREADY-LANDED** | tip is an ancestor of the target and carried ≥1 commit at acceptance time | **11** | the 11 `WORK_REACHED_TARGET` rows |
| **LOST** | work exists as commits, is not in the target, and is non-empty | **0** | none of the 33 claims |

So: **for the population the prior audit called false successes, nothing is recoverable as a
commit** — there is no lost commit to re-land. What the 22 EMPTY rows lost is *uncommitted worktree
residue* (report §2/§3: e.g. `asgn-519381c50696` 11 modified + 1 untracked, `asgn-3c05d49d7456`
21 + 10, `asgn-ed133c9f164e` 21 + 20). That residue is a separate recovery job in the sibling
repositories and **cannot** be expressed on a ToFu ref.

### 3.1 The LOST set that does exist — and it is in ToFu

Applying the same definition to the ToFu-side evidence tables (`data/dispatch_acceptance_trace.tsv`
→ accepted dispatch records with a surviving worktree head; `data/unmerged_branches.tsv`):

| sha / branch | source of the landing claim | commits ahead of `main` | files not in `main` | class |
|---|---|---|---|---|
| `206dff9d1` | dispatch trace, ToFu accept, `head_in_target=no` | 2 | 28 | **LOST** (oldest, 2026-11-26) |
| `216fb9549` | dispatch trace, ToFu accept, `head_in_target=no` | 4 | 10 | **LOST** (2026-12-02) |
| `worker/asgn-ba1d60f6dcea` (`320a76421`) | census only — **no landing claim recorded** (tier 2) | 2 | 8 | LOST, unproven claim (2026-12-11) |
| `worker/asgn-039b4ee31be6` (`2ce5e098b`) | census listed it unmerged at 06:40 | **0** | 0 | **ALREADY-LANDED** — it reached `main` as `9bf4b3b6a` ("Merge worker assignment asgn-039b4ee31be6") between the census and this audit. The census is a snapshot, not a live truth. |

`216fb9549` and `206dff9d1` are the only commits in the whole evidence base that satisfy
"reported accepted, commit exists, not in `main`".

## 4. `reland/tofu-2026-12`

Created from `main` (`94e75c7e9`), merges attempted oldest-first, each recorded as its own commit:

| # | candidate | action | result | ref sha after |
|---|---|---|---|---|
| 1 | `206dff9d1` (2026-11-26) | merge attempted in isolated worktree | **CONFLICT — aborted, not committed** | `94e75c7e9` (unchanged) |
| 2 | `216fb9549` (2026-12-02) | merge + manual resolution | **landed** as `e8d1e0f70` (`reland: 216fb9549 Merge main into worker branch before final verification`) | `e8d1e0f70` |
| 3 | `worker/asgn-ba1d60f6dcea` (2026-12-11, tier 2) | `git merge-tree` preflight only | **CONFLICT — not merged** | `e8d1e0f70` |

Final `reland/tofu-2026-12` = **`e8d1e0f70e0a49ccf1f20ba0727a739c9573141c`**.

```
$ git diff --stat main...reland/tofu-2026-12
 .../tests/test_cross_lingual_relevance.py          | 111 +++++++++++++++++++++
 1 file changed, 111 insertions(+)

$ git merge-base --is-ancestor 216fb9549 reland/tofu-2026-12 ; echo $?
0
$ git merge-base --is-ancestor 206dff9d1 reland/tofu-2026-12 ; echo $?
1
```

Recovered content: commit `e061f323b` *"test(search): cover cross-lingual evidence and split CJK
scripts"* — `packages/tofu-search/tests/test_cross_lingual_relevance.py`, 111 lines that were
invisible to `main`. The three other commits in `216fb9549`'s range turned out to be content
already present in `main` (their Rust edits in `rust/src/{core,fusion,quality,query_plan}.rs`
auto-merged with no delta), which is why the single surviving delta is the new test file.

Resolution policy applied to `216fb9549`'s three conflicts (reproducible from
`data/reland_merge_tree_216fb9549.txt`):

* `packages/tofu-search/CHANGELOG.md` — the worker's side of the hunk was **empty** (it added
  nothing; `main` had added 88 lines). Kept `main`'s text; no content discarded.
* `packages/tofu-search/tests/test_rust_pipeline_parity.py`,
  `packages/tofu-search/tofu_search/search/quality.py` — `modify/delete`: `main` deleted them in the
  Python retirement. **Kept the deletion**; re-landing a worker edit to retired Python would violate
  the Rust-only rule. This is a deliberate, documented rejection of two files, not a silent drop.

## 5. CONFLICT list (not landed, needs a human decision)

| candidate | conflicting paths | why it must not be auto-resolved |
|---|---|---|
| `206dff9d1` | **23 paths**: `.env.example`, `Dockerfile`, `contracts/config_knobs_v1.json`, `docs/ARCHITECTURE.md`, `docs/INSTALL.md`, `docs/STORAGE.md`, `docs/STORAGE_TOFUDB.md`, `install.sh`, `lib/database_panel/probe.py`, `lib/storage/supervisor.py`, `lib/storage_authority_sql/config.py`, `runtime_guards.py`, `tests/conftest.py`, `tests/database_panel/test_database_panel_switch.py`, `tests/deploy/test_container_build_contract.py`, `tests/deploy/test_deployment_configuration.py`, `tests/installer/test_install_db_smoke.py`, `tests/installer/test_install_postgres_optional.py`, `tests/installer/test_install_unattended.py`, `tests/server/test_engine_certification_gate.py`, `tests/server/test_native_engine_update.py`, `tests/storage/test_storage_authority_sql_contract.py`, `tests/storage/test_storage_supervisor_status_nonblocking.py` | Predates the Python→Rust cutover: almost every hunk is `modify/delete` against Python files `main` deliberately deleted. Merging = resurrecting the retired Python backend, tests and installer. The commit carries **no** Rust-side work that is missing from `main`, so the recoverable value is zero and the risk is net-negative. |
| `worker/asgn-ba1d60f6dcea` (`320a76421`) | `packages/tofu-core-rs/src/engine/tools/coordination_runtime.rs` | Real Rust content conflict in the live dispatch path. Tier 2: no acceptance/landing record proves this delivery was ever reviewed, so resolving a semantic conflict in coordinator code on the strength of an abandoned branch is out of scope. Escalate as its own review. 7 other files auto-merge. |

Evidence: `data/reland_merge_tree_206dff9d1.txt`, `data/reland_merge_tree_ba1d60f6dcea.txt`
(`git merge-tree --write-tree --name-only main <sha>`, exit 1 = conflicts, no worktree touched).

## 6. Answers to the acceptance questions

* **Class counts (33 claim records):** ALREADY-LANDED 11, EMPTY 22, **LOST 0**.
* **Genuinely lost and now reachable:** `216fb9549` → in `reland/tofu-2026-12`.
* **Final `reland/tofu-2026-12`:** `e8d1e0f70e0a49ccf1f20ba0727a739c9573141c`.
* **`git diff --stat main...reland/tofu-2026-12`:** 1 file changed, 111 insertions
  (`packages/tofu-search/tests/test_cross_lingual_relevance.py`).
* **CONFLICT:** `206dff9d1` (23 paths, retired-Python resurrection), `worker/asgn-ba1d60f6dcea`
  (1 path, coordinator Rust conflict).
* **`main`:** before = `94e75c7e979a2ec7126f460a1ececb403a96532c`, after =
  `94e75c7e979a2ec7126f460a1ececb403a96532c` — **identical**. No checkout, reset, clean or merge
  ever ran outside `data/worktrees/asgn-bdf025417c2f/`.

## 7. Consequences for the follow-up work

1. The prior audit's 18 "false landings" are **not recoverable as commits** and, being in
   `parallel-restored`/`knowledge-restored`/root, are not this repo's problem. Their payload is
   uncommitted worktree residue; that recovery belongs to those repos.
2. ToFu's own invisible accepted work is exactly two commits (`206dff9d1`, `216fb9549`); one is
   now re-landed, the other is a Python-era artefact whose only effect would be regression.
3. The 91 unmerged ToFu branches / 245 commits from §6 of the prior report have **no acceptance or
   landing record** (`zero of ToFu's 41 live assignment records carry review_status=accepted or a
   landed_sha`). Re-landing them is feature integration, not recovery of a false landing, and each
   needs its own review — `fix/native-attended-token-budget` alone is 39 commits / 844 commits
   behind `main`.
4. Do not treat `data/unmerged_branches.tsv` as current: `worker/asgn-039b4ee31be6` was unmerged in
   the 06:40 census and is in `main` (`9bf4b3b6a`) now.

## 8. Reproduce

```bash
cd /mnt/rangehow/github-recovery-2026-11/ToFu/data/worktrees/asgn-bdf025417c2f
bash reports/landing_audit/reland_verify.sh          # 33-row mechanical table -> data/reland_verify.tsv
git -C ../../.. merge-tree --write-tree --name-only main 216fb9549   # exit 1 + conflict paths
git -C ../../.. log --oneline main..reland/tofu-2026-12
git -C ../../.. merge-base --is-ancestor 216fb9549 reland/tofu-2026-12 ; echo $?   # 0
```
