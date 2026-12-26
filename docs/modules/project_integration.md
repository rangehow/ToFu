# Project integration

> **Cutover note (2026-12-07):** this map now names the Rust owners. The Python
> publisher, merge queue and affected-test selector were deleted on 2026-12-04;
> their rationale remains in Git and in
> [`../RUST_REWRITE_EVIDENCE.md`](../RUST_REWRITE_EVIDENCE.md).

This domain owns isolated task checkouts, candidate integration, task-owned
canonical delivery, the worktree landing publisher and opt-in linear
checkpoints. Candidate integration is not delivery; stable promotion has its
own gate.

## Current owners

| Concern | Owner |
|---|---|
| Shell/Git command analysis, guards, write lease, project topology | `packages/tofu-project/src/` |
| Landing publisher and recovery | `packages/tofu-project/` (`tofu-project-cli land`, `recover-landing`) |
| Project-dispatch DAG, write lease, topology tracker | `packages/tofu-project/src/write_lease_arbiter.rs`, `topology_tracker.rs`, `dag_pump.rs` |
| Native project/coordination routes | `packages/tofu-front-rs/host/src/routes/projects.rs`, `project_dispatch_service.rs` |
| Router/lead decisions | `packages/tofu-channels-router/src/router/` |
| Task workspace binding and delivery | `packages/tofu-server/src/execution_host/`, `packages/tofu-core-rs/src/engine/session.rs` |
| Durable integration state | `packages/tofu-storage-client/` → `tofu-db` or `tofu-sql-authority` |

The authoritative runtime design is `docs/CONTINUOUS_DELIVERY.md` and
`docs/TOFU_GIT.md`; this map owns the integration boundary and landing
procedure.

## Execution policy: direct by default

An ordinary unregistered canonical root executes directly, without an eager
checkout or input capture. `TOFU_WORKSPACE_MODE` overrides repository-local
`tofu.workspaceMode` (`direct` default, `isolated` opt-in); an invalid or
unreadable policy refuses admission. Existing task-owned workspaces retain
their ownership, and unregistered linked roots still refuse.

A dispatched file grant always uses an isolated candidate and explicit
publication; the direct setting cannot bypass that authority. Consult roots
stay read-only. Direct writes are visible immediately and survive failure or
cancellation, with the existing freshness, undo and cooperative guards. Only
actual isolated checkout creation emits `workspacePreparing`.

## Ref topology

```text
isolated writer -> immutable checkpoint -> gated refs/tofu/candidate (merged)
                         |                           |
                  task-owned delivery        explicit stable gate
                         v                           v
                  canonical workspace         refs/tofu/stable
```

- Candidate updates are serialized per project and compare-and-swap guarded;
  independent projects integrate concurrently.
- Stable moves only through explicit promotion after its own gate.
- Candidate integration never moves canonical `HEAD`; task delivery merges into
  the current workspace bytes without advancing `HEAD`.
- `reconcile-head` merges clean committed `HEAD` history into the candidate
  under the same gate/CAS.
- A dirty checkout is never reported as serving an immutable ref.
- A checkout selecting `isolated` receives an owner/physical-task worktree
  before tools run; task admission pins the selected branch and committed
  baseline once.

## Workspace states

| State | Allowed next actions |
|---|---|
| `running` | checkpoint, submit, discard |
| `checkpointed` | checkpoint, submit, discard |
| `ready` | worker claim, or discard before claim wins |
| `integrating` | worker completion; abandoned claim recovery |
| `quarantined` / `failed` | repaired checkpoint/submit, retry, discard |
| `merged` / `discarded` | terminal |

Submitted checkpoints are immutable while ready/integrating; terminal rows
cannot be registered or resurrected. Discard preserves commits and refs for
recovery, never erases user work.

## Checkpoint and integration contract

The [project routes](../../packages/tofu-api-contracts/src/route_registry/projects.rs)
require `conversations` for `GET /api/v4/project/integration/status` and `chat`
for integration POSTs. Both require an authenticated owner without a tenant.
The `project_integration_status` tests exercise these permissions with separate
credentials for the same owner on TofuDB and SQLite.

1. Destination lifecycle and checkout-local leases protect the source while an
   alternate index captures tracked and untracked changes. `HEAD`, the index
   and working bytes stay intact.
2. Submit queues exactly one immutable checkpoint commit.
3. Candidate integration runs under a per-project lease and compare-and-swap;
   a stale base re-reads and replays, never force-pushes.
4. Publication is ordered with revocation: a failed, cancelled or stopped
   attempt revokes publication for that attempt while preserving evidence.
5. Terminal intent is durable before evidence release. A completion receipt is
   delivery debt; the integration worker performs capture, merge, publish,
   commit and reclaim.
6. Repository admission covers only shared ref/row linearization and
   delta-sized publication, never slow private computation.

## Task-owned canonical delivery

A task's delta is taken against its exact input snapshot, not against the
current shared checkout. Delivery therefore cannot revert or apply another
writer's concurrent change. Generated outputs are rebuilt from the merged
sources; do not reset generated files to unblock a merge.

The isolation guard judges where Git actually works: a Git write reached
through `cd`, `pushd`, `env -C`, `sh -c`, a literal loop or a literal variable
binding is refused when it targets a canonical or peer checkout. Reads remain
admitted. This is a textual admission gate, not a filesystem sandbox; a script
or build tool that writes by itself remains outside the static check.

## Landing worktree branches

### Rust landing preview

`tofu-land --repo <checkout> preview-landing --branch <revision>` diagnoses a
landing before publication. It merges the two committed trees first, then
examines only paths the candidate would change in the checked-out branch. It
reports text edits that can carry forward, overlapping edits, staged changes,
and structural or unsupported content separately. An index lock or an
unfinished Git operation is reported independently. Uncommitted text is
compared in private scratch space; the command leaves working files, index and
refs untouched.

The preview is advisory because other writers can change the checkout after it
runs. A publisher revalidates the same inputs while holding the Git index lock
before changing the checkout.

### Preserving uncommitted work: `wip-snapshot`

`tofu-project-cli wip-snapshot [--into <checkout>] [--ref refs/wip/<name>]
[--message <text>]` captures the checkout's tracked edits, deletions, staged
additions and untracked (non-ignored) files as a commit whose parent is
`HEAD`, and points only the named ref at it (default `refs/wip/<HEAD-12>`).
Use it before any operation that could lose uncommitted work; it replaces
`git stash`, which mutates the working tree.

The snapshot is built in a private scratch `GIT_INDEX_FILE` seeded from `HEAD`
(`read-tree`, `add -A`, `write-tree`, `commit-tree`), and every Git call runs
with `GIT_OPTIONAL_LOCKS=0`. The working files, the checkout's index, `HEAD`,
branches and the stash are never written. `--ref` must be under `refs/` and
outside the `refs/heads`, `refs/tags`, `refs/remotes` and `refs/stash`
namespaces (both the bare namespace ref and every subpath under it); an
existing ref is moved with compare-and-swap and its old value is returned as
`previous_ref_value`.

Stdout is one JSON object: `status`, `checkout`, `ref`, `base_head`,
`head_tree`, `commit`, `tree`, `previous_ref_value`, `clean` (tree equals
`HEAD`'s tree), `paths` (`{status, path, untracked}` relative to `HEAD`, from
`diff-tree`) and `status_fingerprint` (SHA-256 of `git status --porcelain=v1 -z
--untracked-files=all`; it detects path-set changes only, so compare `tree` for
content identity). Recover with `git restore --source=<ref> --worktree -- <path>`
or `git read-tree`/`git checkout <ref> -- <path>` in a scratch worktree.
Spec: `packages/tofu-project/tests/wip_snapshot.rs`.

### Replaying preserved work: `wip-replay`

`tofu-project-cli wip-replay <refs/wip/name> [--into <checkout>] [--dry-run]`
re-applies a `wip-snapshot` onto the checkout's current working tree after
`HEAD` moved or the tree was reset. Problem: `git stash pop` /
`git checkout <ref> -- .` overwrite dirty files and rewrite the index.
Decision: build the current working state `W` as a tree in a private scratch
index (as `wip-snapshot` does) and wrap it in an unreferenced commit, then run
`git merge-tree --write-tree --merge-base=<snapshot parent> W <snapshot>`.
That is a real 3-way merge (disjoint hunks of one file merge; both sides
changing the same lines, delete/modify, or a directory/file clash conflict)
that writes objects only. A clean result `R` is applied as the `W -> R` file
delta only; the checkout's index, `HEAD`, branches, stash and every ref are
never written, and `reset`/`checkout`/`stash`/`clean` are never used. Replayed
files therefore show as unstaged modifications/untracked files, not staged.

Fail-closed rules (all exit `1`, JSON report on stdout, working tree, index,
`HEAD` and refs byte-identical to before):

- `conflict`: `conflicts` lists the paths; nothing is applied (no markers).
- `blocked`: `blocked` lists reasons, e.g. a created path already exists on
  disk but is not part of `W` (an ignored file), a parent is a file or
  symlink, or the snapshot holds a submodule entry.
- I/O error while applying: every touched path is restored from an in-memory
  undo log (contents, mode, symlink target; created directories removed) and
  the error says `rolled back`.
- Ref refusal (no stdout): the ref must be `refs/wip/<non-empty name>` (so
  `refs/heads|tags|remotes|stash`, bare namespaces, non-`refs/` names, and
  invalid names are rejected), must exist, must not be symbolic, and must name
  a commit with exactly one parent.

`--dry-run` runs the same merge and preflight and reports `would_apply`. A
second run after success reports `already_applied` (`W` already contains the
snapshot, so `W -> R` is empty) and exits `0`. Success reports include
`paths` (`{status, path}` of `W -> R`). Emptied directories are left in place.
Spec: `packages/tofu-project/tests/wip_replay.rs`.

### Rust publication and recovery

From the chosen target checkout, run `tofu-project-cli land <branch>`.
Build it with `cargo build --locked --release -p tofu-project --bin
tofu-project-cli` when absent; the executable is under the workspace
`target/release/` directory. `--into <checkout>` selects the target explicitly
from another directory.

### Worktree hygiene (`tofu project prune-worktrees`)

Settled managed worktrees under both `data/integration/worktrees/` and
`data/worktrees/` (derived from `TOFU_DATA_DIR` when set and
`<main_checkout>/data/`) are reclaimed automatically (evict-only) when their
branch/checkpoint lands via `tofu-project-cli land` — safely deleting merged
`worker/asgn-*` branches via `git branch -d` — when `review_project_work`
accepts a landed or already-merged assignment, when a failed/cancelled delegated
worker settles with a clean, already-merged worktree, or when an owner discards
a clean, merged managed workspace (`packages/tofu-project/src/worktree_prune.rs`,
`packages/tofu-core-rs/src/engine/tools/coordination_runtime.rs`).

`discover_worktree_parent_repos(data_root, main_checkout)` resolves every
distinct parent Git repository referenced by `gitdir:` pointers under
`data/worktrees/*/.git`, `data/worktrees/swarm/**/.git`, and
`data/integration/worktrees/**/.git` (bounded depth). Both
`tofu maintenance prune` (`packages/tofu-cli/src/maintenance.rs`) and
`tofu-manager`'s existing hourly scratch-maintenance sweep
(`packages/tofu-manager/src/scratch_retention.rs`, detached and fail-soft)
prune across all discovered parent repositories. `prune_worktrees` also sweeps
orphaned interrupted `.removing-<name>-<unix_ms>` directories (skipping future
or malformed timestamps, active locks/leases, live process `cwd`/open-fd
references, and entries owned by another live repository).

On the same hourly cadence, `tofu-manager` performs fail-closed retention for:

- `data/shadow-checkpoints/<32-hex>` — deletes an entry only when its
  `workspace.json` sidecar (written by
  `packages/tofu-core-rs/src/engine/tools/checkpoint_git.rs`) hashes to the
  directory name, is unlocked/unreferenced, and its recorded workspace path
  returns `ENOENT`; legacy entries lacking `workspace.json` are skipped
  untouched, and live entries are compacted fail-soft with
  `git -c gc.autoDetach=false gc --auto --quiet`.
- `data/releases/manager/<64-hex>` — trims old manager release slots while
  retaining `manager-current`, the executing manager's directory, the 3 newest
  slots (current + previous 2), and any directory mapped by a live process
  (also surfaced by `tofu maintenance prune`).

- `tofu project prune-worktrees --dry-run [--into <checkout>] [--json]` —
  read-only inventory classifying every linked worktree.
- `tofu project prune-worktrees --apply [--into <checkout>] [--json]` —
  removes only unlocked, clean (`git status --porcelain=v1 -z --untracked-files=all`
  empty), already-merged (`HEAD` ancestry), inactive (no live process `cwd`, no
  in-progress Git operation, no active integration lease/intent, not a `.spare-*`
  slot) worktrees without `--force`, and prunes metadata for disappeared
  directories (`git worktree prune --expire=now`). Managed `worker/asgn-*`
  worktrees are also protected while their authoritative
  `project.worker.assignment.v1` record is active (non-terminal or unsettled
  attempt); if the storage connection is present but unreadable or the record
  cannot be proved settled, they are kept fail-closed.

`tofu doctor` (`packages/tofu-cli/src/doctor.rs`) surfaces read-only worktree
accumulation (`gitWorktrees`) and stale `static/vite/assets/` (`frontendAssets`)
warnings with the corresponding remediation commands.

### A landing proves it can write the target tree before it changes anything

Problem. Publication changes three places in the target checkout: objects and
refs under `.git`, the private index beside it, and the working tree. A worker's
kernel write ruleset (Landlock in the deployed worker sandbox) grants its own
worktree and the target checkout's `.git` common directory — everything Git needs
for objects, refs and commits — but not the target working tree. `land` therefore
created the merge commit and then died with `mkdir <checkout>/<dir>: Permission
denied (os error 13)` or `open <checkout>/<file>.git-land-<pid>: Permission
denied`, leaving `state=aborted-before-mutation`: a worker was structurally unable
to land, and the failure named an errno instead of the boundary. Directory access
is not the cause — the checkout, its subdirectories and `.git` belong to the same
uid with `0775`, and `open(O_CREAT)` inside an owner-writable directory is a
write-ruleset refusal, never a mode-bit one.

Decision. Publication asks the kernel the one question landing cannot avoid — may
this process create a regular file in each directory the planned merge touches
(`landing_ops_core::cl_target_write_denial`, an unnamed `O_TMPFILE` open so no
probe file is left behind) — before the merge commit, the index lock and the
recovery record exist. A refusal is a typed report, not an errno: `status:
refused`, `refusal: cannot-write-target-checkout`, the refused directory in
`paths` and `blockedPath`, and the `branch`, `branchRef`, `tip`, `target`,
`targetCheckout` and `privilegedCommand` a recovery needs — the exact
`tofu-project-cli land <branch> --into <checkout>` for a caller whose write
ruleset includes the checkout. The receipt states that nothing was mutated, so
there is nothing to recover. `cl_apply_steps` repeats the same probe before it
writes, so a race cannot turn the refusal back into a mid-flight errno. A
submission whose queue checkout this process cannot write, and that no live
driver would merge, reports `blockedReason.kind: cannot-write-target-checkout`
with the same command and tip instead of looking scheduled.

Alternatives considered. Widening the sandbox allow-list for the landing path:
rejected, because the target comes from the caller's command line and the ruleset
deliberately excludes canonical and peer checkouts (see task-owned canonical
delivery above), so a grant derived from command text would let model-driven text
write the developer's checkout. Landing inside the engine process: it would work
(the engine is not sandboxed) but moves publication across the process boundary
that owns it. Reporting the raw errno plus a hint: rejected, because the receipt
is machine-read and a worker cannot distinguish an unwritable tree from a disk
failure.

### Unified fast-by-default landing overhaul (2026-12-26)

- **Problem**: Landing accumulated 9 overlapping layers (`publication::land`,
  `LandingQueue` + `tofu-merge-queue.json`, `DeliveryHarness`, two-tier
  `refs/heads/tofu/integration/*` fallback, and inline `verifyCmd` inside
  `publication::land`'s replan loop) plus ~5,200 lines of retired Python-era
  dead helpers (`delivery_verify_core.rs`, `git_landing_engine.rs`,
  `landing_ops_core.rs`, `landing_core.rs`). In production this caused:
  1. `tofu-project-cli land` and `review_project_work(land=true)` stalling for
     over an hour inside unserialized `tofu.delivery.json` `verifyCmd`
     (`test-behavior` Cargo builds contending on `target/`) and re-running from
     scratch on every `replan` iteration, with staged/unmerged checks only
     discovered after verification.
  2. `landing_source_pin` hashing workspace `Cargo.toml`/`Cargo.lock` and
     refusing `built_here` binaries even when every declared `// landing-fix:`
     marker was present, wedging in-process `tofu-engine` landings after any
     unrelated crate edit.
  3. `LandingQueue::land_branch` and `integration_checkpoint` dumping zombie
     records into a driverless canonical `.git/tofu-merge-queue.json` and
     failing on non-blocking `driver_lock`, while `land_worker_branch` silently
     diverted commits onto `refs/heads/tofu/integration/main` with no automatic
     sync back to `main`.
  4. `PendingLanding` reading `<gitdir>/tofu-landing-pending.json` with an
     8 MiB subprocess-stdout cap despite unbounded writes, permanently wedging
     recovery on large diffs; non-HEAD working-tree stat changes returning raw
     `{"status":"replan"}`; and generated-file merge conflicts returning
     unhandled Python-era `{"status":"need_generated"}`.
- **Decision**:
  1. **Fast-by-default atomic merge, opt-in heavy verify**: `publication::land`
     and `tofu-project-cli land` default to fast atomic 3-way merge + safe
     disjoint carry-forward without running `tofu.delivery.json`'s `verifyCmd`.
     Pass `--verify` (`LandOptions { verify: true, .. }`) or `deliver` when
     pre-land candidate verification is requested; opt-in `--verify` runs a
     fast pre-verify `ls-files -u`/`-s` check first and serializes verification
     via blocking flock on `tofu-landing-verify.lock` so concurrent `--verify`
     runs never O(N²)-stampede `CARGO_TARGET_DIR`.
  2. **Single direct runtime landing path**: `review_project_work(land=true)`
     (`land_worker_branch`), Swarm (`land_subagent_branch`), DAG
     (`dispatch_effects`), and CLI `land` all publish directly through
     serialized `publication::land` onto the target branch (`main`).
     `integration_checkpoint` and `integration_submit` validate and pin the
     local worktree branch (`verify_worktree_checkpoint`) without writing to a
     driverless `tofu-merge-queue.json`. Silent fallback to
     `refs/heads/tofu/integration/*` is removed; genuine same-line overlap with
     human WIP refuses clearly with the exact paths and preserves the dirty
     file untouched. Historical `sync_integration_ref_to_checkout` now allows
     disjoint carry-forward, reports non-overlap refusals accurately, and
     deletes the synced integration ref via CAS.
  3. **Zero-false-positive marker-based source pin**: `source_identity::inputs`
     excludes workspace `Cargo.toml`/`Cargo.lock`; `landing_source_pin` caches
     per-literal own-binary counts in-process (zero retained binary buffer) and
     refuses with `ToolStale` strictly when a declared `// landing-fix:` marker
     is actually absent from the running binary.
  4. **Hardened recovery & dead-code retirement**: Removed the mismatched
     8 MiB read cap on `PendingLanding`, fixed single-replan handling for
     same-HEAD stat races (returning a typed refusal on sustained concurrent
     writes instead of raw `"replan"`), removed the dead `"need_generated"`
     merge-tree status, batched `cl_target_write_denial` once per
     `finish_inner`, consolidated `TempDirGuard` into one crate-wide guard, and
     pruned ~5,200+ lines of retired Python-era dead helpers across
     `delivery_verify_core.rs`, `git_landing_engine.rs`, `landing_ops_core.rs`,
     and `landing_core.rs`.
- **Alternatives considered**: Running a mandatory background integration
  worktree daemon on every repo (adds operational complexity and splits branch
  authority from the developer checkout); keeping heavy `test-behavior` inline
  in default `land` (blocks multi-worker throughput behind Cargo locks even when
  workers already verified inside their isolated worktrees).

### The landing tool is a binary, so a stale one reinstates fixed behavior

The tool that lands is the executed artifact, not the source beside it: on
2026-12-12 a `target/release/tofu-project-cli` built at 14:25 reproduced the
byte-level `recover-landing` refusal that merge `7b0483e45` removed at 15:30.
`land`/`prepare-landing`/`recover-landing` verify before planning, locking or
writing that the running binary carries every `// landing-fix: <commit> <literal>`
marker declared in `packages/tofu-project/src/`, refusing with `tool-stale:
landings would run pre-fix behavior; ...; rebuild with: cargo build --locked
--release -p tofu-project --bin tofu-project-cli` (exit 1, refs and journal
untouched) whenever a declared fix is absent. `build.rs` embeds
`TOFU_PROJECT_SOURCE_FINGERPRINT` (`packages/tofu-project/{Cargo.toml,build.rs,src/}`,
excluding workspace `Cargo.toml`/`Cargo.lock`) as a fast-path check; when the
source fingerprint differs, per-literal binary scan counts are cached once per
process and unrelated edits never trigger false `tool-stale` refusals.
`tofu-project-cli landing-source-pin --into <checkout>` prints the verdict and
counts instead of a hand grep of the release binary.

The publisher plans the committed merge and local carry-forward outside the
index lock. Under `index.lock` it rechecks `HEAD`, the affected index entries
and the observed file identities. It writes affected working files, publishes
the prepared index, then advances the target branch by compare-and-swap. The

### Delivery harness fast dispatch (`tofu.delivery.json`)

Problem. `tofu.delivery.json` previously ran `cargo run --locked --offline -p tofu-xtask -- ...` five separate times serially across `generators`, `verifyCmd` (`contracts --check`, `package-map --check`, `docs-paths --check`), and `shipCmd`, adding repeated Cargo lock/metadata checks and sequential gate latency to every worktree landing.

Decision. `tofu.delivery.json` mirrors `Makefile`'s `XTASK_RUN` fresh-binary closure check (`Cargo.toml`, `Cargo.lock`, `packages/tofu-xtask`, `packages/tofu-api-contracts`, `packages/tofu-bytes-util`) to invoke `$CARGO_TARGET_DIR/debug/tofu-xtask` directly when up to date (rebuilding at most once fail-closed when missing or stale) and executes the three independent read-only `verifyCmd` checks concurrently, waiting on all three before returning a combined exit status.

Alternatives considered. Merging the three checks into a single new subcommand (unnecessary surface area when parallel shell dispatch over the cached binary runs in milliseconds with identical exit semantics).
receipt names the previous `HEAD` and carried paths. Unrelated staged changes
and the source branch are retained.

### Worker checkout discovery and admission

**Problem.** Checking one writer enumerated every linked checkout and
repeated separate Git path queries. A worker could attempt branch creation for a
name already claimed by an unborn HEAD in a different checkout.

**Decision.** The integration reader asks Git for the top level, common
directory and private Git directory together. Newline-containing paths use
separately framed queries. A linked writer must belong to the same repository
and have a different canonical checkout. Its Git-resolved administrative
directory under the common `worktrees/` must link back to that checkout's
`.git` file. Other layouts use Git's NUL-delimited inventory. The checkpoint
lease uses the same verified common directory. For a fresh lane, Git checks
branch uniqueness during `worktree add -b` under the repository lock. A
repository-specific pool checks the branch before moving a spare. Replay and failed creation
still search for an existing owned lane. Branch locks retire after the final
holder or waiter leaves. Coordinator workers pin the base before taking the
registration lock. Swarm uses the commit returned by lane creation.

A single `rev-parse` reads the default base and current branch together.
Ambiguous replies retain the separate symbolic-ref and verification checks.
A detached HEAD still requires an explicit base.

Workers check branch claims before reserving a directory. Git can otherwise
create a ref for a different checkout's unborn HEAD before reporting the
name conflict. For a primary checkout using loose or packed refs,
`workspace_meta::wt_branch_claimed` reads only the primary and registered
HEAD files, stopping at a match. Linked projects, reftable storage and
unrecognized records use Git's NUL-delimited inventory. This read runs
outside the admin lock. A match skips `worktree add` and its branch helper.
Git still arbitrates competing creates under the lock. DAG replay requires
an owned path and a nonzero commit ID.

For `swarm/` and `dag/` names with nonempty components containing only ASCII
letters, digits, underscores and hyphens, Git validates the name at branch
creation without a separate `check-ref-format` process. Other names retain
the preliminary check. Registration and retirement use the same repository
admin lock.

Landing, lane and checkpoint Git calls drain both output pipes while sending
batch input. Writing the full input first can deadlock if Git fills its output
pipe before consuming the remaining requests. The shared blob decoder checks
the requested object IDs, type, size and framing before applying any file.

**Alternatives considered.** Creating a detached checkout first and attaching
a new branch later can attach two worktrees to the same unborn name. It
also leaves a registered checkout on duplicate failure. Caching the inventory
between calls could miss external moves or removals. Trusting a forward
pointer alone would accept a copied `.git` file. Run `bench_integration_writer` in a linked
development checkout with `cargo test --locked --offline --release -p tofu-project --lib bench_integration_writer -- --ignored --nocapture`.

### Registering worker checkouts

**Problem.** Swarm and DAG workers use per-owner directories shared by
multiple repositories. Looking for spares there scanned every sibling under
the repository lock and could move another project's checkout. Reclaiming
dangling links by name could also replace a sibling's path. Git uses the
checkout directory name to choose its registration ID. Repeating a branch
slug across roots costs extra name probes. A path left registered after a
move can cause Git to reject creation after it has already made the branch.

**Decision.** Both callers use `git_lanes_engine::create_worker_lane`.
Creation and retirement require the owner root itself to be a directory,
with no symlink at that location. Each worker request gets a fresh
`worker-<id>` directory name independent of the branch. Callers use the
returned path or Git's registration to recover it. The name conveys no
authority. Under the repository lock the worker reserves the directory
with an atomic create, trying the next suffix only on a name collision.
This protects equal names across independent repository locks. Git still
creates the branch exclusively with
`worktree add --no-checkout -b`. Failed registration can release an empty
reservation only. Checkout population and dependency bridging stay outside
the lock. The DAG branch guard still covers replay and cleanup.

**Alternatives considered.** Filtering the spare inventory by repository
would retain the directory scan and require proving ownership of each
candidate. Only repository-specific lane pools support spare reuse and
keep branch-based directory names. Forcing registration or deleting a ref
on failure could invalidate another checkout or remove a competing branch.
The `worker_registration_` tests in `tofu-core-rs` exercise peer worktrees,
links, same-name concurrent registrations and duplicate rollback.
`worker_registration_avoids_missing_registered_path` in `tofu-project`
checks creation and retirement alongside a moved checkout.

### Retiring verified worker checkouts

**Problem.** DAG and Swarm workers supplied an empty list of authorized lane
parents to general lane removal. The ownership check rejected even a clean,
merged checkout. DAG leaked it. Swarm then trusted a directory prefix and
could remove a different worker while pruning unrelated Git registrations.

**Decision.** `git_lanes_engine::reclaim_worker_lane` takes the worker owner's
root and the expected branch. Swarm supplies its recorded path. DAG supplies
the verified commit and resolves the checkout in the same Git query as the
branch tip, target and saved work. Project discovery runs outside the repository
admin lock. DAG and forced discards also check other processes' working
directories on Linux before taking the lock. Ordinary Swarm retirement has
an explicit path and keeps Git's dirty check without a host-wide process scan.
Within the lock, verify
the refs, direct parent, linked repository, reciprocal Git pointers, branch,
operation markers, integration leases and the caller's working directory before asking
Git to remove just that path. Normal removal keeps dirty trees and unmerged
branches. Explicit Swarm discard can override those two checks while retaining
the ownership and activity checks. A refusal has no filesystem fallback.

**Alternatives considered.** A shared per-user directory can contain branches
of several repositories. Treating it as a pool of reusable spares would cross
repository boundaries. A broad prune can invalidate unrelated registrations.
Run `cargo test --locked --offline --release -p tofu-core-rs --lib bench_worker_cleanup -- --ignored --nocapture`
to time cleanup alone in a private repository.

### Lock narrowing and batching decisions (2026-12-11)

- **Problem**: Slow private work (verification gates, worktree checkouts/deletions,
  and multi-file blob smudging) ran under coarse repository locks (`candidate.lock`,
  `NativeDispatchEffects::repo_git_locks`, and non-blocking `IndexLock`), while
  per-file `git cat-file --filters` forks, redundant post-revalidation index
  checks, serial `fsync` loops, unconditional 1 s queue sleeps, and synchronous
  Green Spine bisects serialized concurrent merges.
- **Decision**:
  1. Candidate preparation and gate verification (`CandidateTransaction::open_read`)
     run unlocked; `CandidateTransaction::open_blocking` is acquired strictly
     for shared ref CAS (`apply_intent` / `update_integration_refs`), with
     explicit `FileExt::unlock` on drop so concurrently forked Git children
     never pin a flock.
  2. DAG worktree creation (`create_worker_lane`) holds the per-repo
     admin lock for `worktree add --no-checkout`. Working-tree population,
     dependency bridging and `verify_node`'s `publication::land` execute unlocked.
     Verified retirement uses the targeted checks above.
  3. Competing native publishers serialize cleanly via blocking `flock` on
     `tofu-landing-publication.lock` (keeping external `.git/index.lock`
     detection fail-fast via `OwnedGitLock`), automatically replan when `HEAD`
     monotonically advances, run independent read-only Git queries in parallel
     across preflight (`bl_land_now_preflight_rust`), validation
     (`bl_land_now_validate_rust`), head-state checks (`bl_loop_head_state_rust`),
     batched blob smudging (`core.autocrlf`/`core.eol`, `check-attr -z`, and
     `git cat-file --batch` overlapped in `cl_smudge_entries_rust`), and
     `IndexLock` revalidation (`cl_revalidate_rust`), skip redundant revalidation
     checks on the fresh `IndexLock` path (while keeping full disk verification
     in `recover`), and parallelize written-file and parent-directory `fsync`
     barriers.
  4. `LandingQueue::open` reads atomically-written queue state lock-free when
     already initialized, `serve_with_dispatch` re-reconciles immediately after
     progress or queue-file updates instead of sleeping `IDLE_RECONCILE`, and
     `IntegrationService` offloads Green Spine verification/bisection to a
     dedicated per-checkout thread.
- **Alternatives considered**: Adding retry counts or backoff timers around
  `WorkspaceBusy` (rejected: violates no-tuning-hyperparameters and still wastes
  wall time during long lock holds); skipping `fsync` or external `index.lock`
  checks (rejected: weakens crash-recovery and external-Git safety invariants).

### Landing source-pin, preflight and I/O batching decisions (2026-12-13)

- **Problem**: `landing_source_pin::verify` walked `packages/tofu-project/src/`
  twice and scanned the entire ~8 MiB running binary byte-by-byte on every
  `land` and `recover-landing` (`171–175 ms` even when the embedded source
  fingerprint matched); `publish_verified` ran preflight and validation in two
  sequential waves while scanning hundreds of linked worktrees that publication
  did not consume; `finish_fresh` serialized and `fsync`ed the ~1 MiB
  `PendingLanding` record twice; `cl_read_current` pre/post checks and disjoint
  file writes ran serially; `landing_verification` copied `.git/index` twice per
  snapshot check; and `LandingQueue::reconcile` re-verified the checkout and
  source pin for every queued branch.
- **Decision**:
  1. `packages/tofu-project/src/landing_source_pin.rs` computes the SHA-256
     source fingerprint and extracts `// landing-fix:` declarations in one pass,
     uses `regex::bytes::Regex` SIMD literal scanning in `occurrences()` (with
     non-UTF-8 byte fallback), and provides `verify_for_operation()` so `land`
     and `recover-landing` skip scanning `/proc/self/exe` when the source
     fingerprint matches verbatim (while `landing-source-pin` still reports full
     binary counts and stale/foreign checkouts always run full literal checks;
     measured `landing-source-pin` `171.3ms -> 31.1ms`, `recover-landing`
     `174.6ms -> 20.8ms`).
  2. `packages/tofu-project/src/git_landing_engine.rs` coalesces preflight and
     validation into one parallel wave (`bl_land_now_preflight_and_validate_rust`)
     without scanning unrelated linked worktrees, and parallelizes
     `cl_read_current` loops inside `cl_plan_steps_rust` and
     `cl_revalidate_rust`; `packages/tofu-project/src/workspace_meta.rs`
     parallelizes `wt_worktree_with_branch` across `available_parallelism()`
     workers for callers that do need worktree branch lookup.
  3. `packages/tofu-project/src/git_landing_publication.rs` validates preimages
     in parallel before writing `PendingLanding` once directly in
     `interrupted-mid-mutation` state (preserving `settle_attempt` pre-mutation
     withdrawal and `aborted-before-mutation` error annotation when nothing
     mutated), and parallelizes disjoint regular-file writes and post-write
     verification.
  4. `packages/tofu-project/src/landing_verification.rs` reuses a single
     `PrivateIndex` copy across `diff --quiet` and `ls-files --others`, and
     `packages/tofu-project/src/git_landing_queue.rs` verifies the checkout and
     source pin once per `reconcile()` pass.
- **Alternatives considered**: Disabling `landing_source_pin` or skipping
  post-write verification (rejected: violates stale-binary and concurrent-editor
  safety guarantees).

### Syscall narrowing, Git subprocess coalescing, and zero-base64 blob checks (2026-12-14)

- **Problem**: FUSE-sensitive directory walks (`read_tools_core.rs`, `managed_repo_core.rs`) issued full-path `fs::symlink_metadata` + `File::open` syscalls even on ignored/non-matching entries; `landing_verification.rs`, `git_lanes_engine.rs`, `integration/{managed_folder,checkpoint,candidate}.rs`, and `git_landing_engine.rs` executed serial chains of read-only `git` subprocesses (`rev-parse`, `check-ignore`, `config --local`, `for-each-ref`, `hash-object -w --stdin` per file); and `bl_sanity_check_tree_rust` / `cl_tree_files_rust` base64-encoded and decoded the entire `git cat-file --batch` stdout before decoding each blob again for structural inspection.
- **Decision**:
  1. `packages/tofu-project/src/read_tools_core.rs`: inspect `entry.file_type()` (`d_type`, zero extra syscalls) and filter ignored directories, non-regular entries, and non-matching globs before calling `rustix::fs::statat` against the open directory fd with incremental relative paths.
  2. `packages/tofu-project/src/managed_repo_core.rs`: replace per-path `ancestors()` `Vec<String>` allocations with zero-alloc `ancestor_slices` and combine readability + stat into one `openat(O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)` + `fstat(fd)` using a single cached parent `OwnedFd` (zero thread-spawn overhead, bounded to 2 fds, exact `ELOOP` symlink fallback).
  3. `packages/tofu-project/src/landing_verification.rs`: collapse the 4 serial `git rev-parse` calls in `lv_check_revision_prep_rust` into 1 multi-arg `rev-parse` (guarded for `-`-prefixed refs with fallback) and overlap `merge-base`, `diff --quiet`, and `ls-files --others` via `std::thread::scope`.
  4. `packages/tofu-project/src/git_lanes_engine.rs` & `integration/{managed_folder,checkpoint,candidate}.rs`: batch `bridge_deps` into 1 `git check-ignore --no-index -z --stdin`, coalesce `rev-parse` calls in `capture_working_tree` and `lanes_save_wip`, skip `ls-files -v -z` on fresh `read-tree` / absent indexes, return `"head"` from `lanes_create_with_admin_lock`, pre-fetch branch tips and WIP refs in one `git for-each-ref` and run read-only `lanes_cleanup_merged` / `lanes_commit_checkpoint` / `require_unchanged_checkout` checks concurrently via `std::thread::scope`, collapse `checkpoint.rs::direct_revision` into 1 `git rev-parse --quiet <ref> --symbolic-full-name <ref>`, write initial `Candidate::initialize` local config directly with fallback, and avoid the duplicate pre-lock `existing_repository` probe on uncontended `prepare_managed_folder(apply=true)`.
  5. `packages/tofu-project/src/git_landing_engine.rs`: batch `cl_generated_tree_rust` writes via one `git hash-object -w --no-filters --stdin-paths` overlapped with `read-tree`, parallelize `cl_prepare_generated_rust` tree/untracked fetches and disk reads, remove the duplicate `bl_common_dir` call in `bl_resolve_top_and_label_rust`, and parse `git cat-file --batch` stdout directly as raw byte slices in `cl_tree_files_rust` and `bl_sanity_check_tree_rust` (base64-encoding only `.py` blobs handed to Python compile checks).
- **Alternatives considered**: Spawning `available_parallelism()` threads inside `plan_content` (measured slower on 500-file trees due to thread-creation overhead on high-core hosts and violates hardware-independent sizing; replaced by single-fd `openat`+`fstat`); using `git for-each-ref` for `direct_revision` (rejected: `for-each-ref` silently omits dangling symrefs).
- **Reproducible `--release` benchmark results** (`packages/tofu-project/tests/bench_suite.rs`, `--test-threads=1`, base `af0800031` vs Wave P5):

| Benchmark | Operation | Baseline (`--release`, ext4) | Wave P5 (`--release`, ext4 / tmpfs) | Speedup |
|---|---|---:|---:|---:|
| `bench_fuse_walk_and_plan_content` (3,000-file tree) | `fallback_find` | 5.79 ms | 2.53 / 1.77 ms | **2.3× / 3.3×** |
| `bench_fuse_walk_and_plan_content` (3,000-file tree) | `plan_content` | 8.91 ms | 2.78 / 2.09 ms | **3.2× / 4.3×** |
| `bench_git_landing_and_lanes_ops` | `lv_check_revision_prep_rust` (5×) | 117.74 ms | 45.61 / 55.14 ms | **2.6× / 2.1×** |
| `bench_git_landing_and_lanes_ops` | `cl_generated_tree_rust` (30 files) | 1,662.89 ms | 17.48 / 13.35 ms | **95.1× / 124.6×** |
| `bench_git_landing_and_lanes_ops` | `bl_sanity_check_tree_rust` (20 blobs) | 323.56 ms | 10.11 / 12.34 ms | **32.0× / 26.2×** |

For a requested merge, use the publisher's commit receipt and confirm the
verified source is an ancestor of the destination branch with
`git merge-base --is-ancestor <source-commit> <target-branch>`. If publication
is refused, use its reason to choose the next step: update the source worktree
for a committed conflict, prepare a resolution bundle for overlapping local
text, or retry after a competing publication releases the index.

Before the first write, the publisher syncs a mode-0600 recovery record in the
checkout's Git directory. `tofu-project-cli recover-landing` resumes an
interrupted publication when `HEAD`, the index and affected files still match
the recorded before/after states. Unexpected content leaves the record intact
and identifies the affected paths. A native publisher holds a kernel lease
while its `index.lock` shares the inode of a private ownership marker.

The record names what the attempt that wrote it did: `aborted-before-mutation`
while the attempt has only read the checkout, and `interrupted-mid-mutation`
from immediately before its first mutating call. The attempt names that
transition on disk first, so a record still saying `aborted-before-mutation`
proves nothing was mutated. Such an attempt withdraws its own record when it
fails, and the error it returns says `aborted-before-mutation` and that no
recovery is needed. A record left behind by a process that died before that
withdrawal is replaced by the next landing, but only while the checkout still
proves it: the branch ref still points at the recorded `head`, the prepared
index was never installed and every planned path holds its recorded preimage.
`recover-landing` retires such a record as `no_pending_landing` instead of
publishing a merge nobody asked for again. A record that says
`interrupted-mid-mutation` keeps refusing a new landing and still demands
`recover-landing`; records written before this field existed are read the same
way, because a record that cannot say might describe a real interruption.

Git's index lock coordinates Git writers. Independent filesystem editors can
still race the file writes, so the publisher checks each file identity before
writing and checks projected bytes again before advancing `HEAD`. For landings
that change locale, retained frontend runtime or stylesheet sources, it runs
the affected generators in check mode on the merged tree before taking the
index lock.

### Resolve overlapping local edits

Use `tofu-project-cli prepare-landing <branch> --into <checkout>
--resolution-dir <new-directory>` when a committed merge is clean and its paths
overlap concurrent local text edits. The command writes a private bundle with
the base, checkout and landed bytes for each overlapping file, plus the
automatically carried local edits under `resolved/`. Review the three versions
in isolation and put the merged working contents under `resolved/`, using the
original relative paths. Verify the resolved checkout before publishing with
`tofu-project-cli land <branch> --into <checkout> --resolution-dir <directory>`.

The manifest binds the target branch and tip, source commit, committed merge
tree and hashes of all three inputs. A changed input requires a fresh bundle.
The publisher uses the original merge tree for the commit and index. It writes
the reviewed contents to the working files as unstaged edits through the same
index lock and recovery transaction. Staged changes and structural conflicts
still require their normal reconciliation. Keep the bundle in private scratch
space because it contains working file contents.

### Native merge queue

Give the queue its own checkout of the integration branch and keep writers in
separate worktrees. In a native agent Turn, `integration_checkpoint` submits
the verified commit in that Turn's writer worktree. It pins the commit and
writes the intent to `tofu-merge-queue.json` in the common Git directory before
returning. A detached writer receives a checkpoint branch at the same commit.
The tool requires a clean writer worktree with its changes committed. A newer
submission from the same owner must contain the pending commit. A later Git
commit needs its own checkpoint.

A pending record's owner is the conversation that owns the work, guarded
together with its `ownerUserId`. For a Worker branch that is the Worker
conversation id (`worker_conversation_id` on the authoritative assignment
record), which is the `conversation_id` `integration_checkpoint` submits.
`review_project_work(action="accept", land=true)` resolves that same Worker
conversation from the assignment record instead of submitting the assignment
id, and the queue itself canonicalizes an `asgn-*` assignment id to the Worker
conversation id. `queue-landing --owner` may therefore name either the Worker
conversation or its assignment id, and a checkpointed Worker branch lands
without rewriting the record's owner fields. A different owner or user id is
still refused with `the pending landing belongs to a different owner`.

In production, configure `TOFU_INTEGRATION_CHECKOUT` on `tofu-server` with the
dedicated linked checkout. Startup binds the queue there and uses the server's
selected storage authority. The integration branch must already be checked out
in that checkout; developer checkouts and their branch bindings stay in place.

A repository that was never bound to a queue has no document at all. The first
`integration_checkpoint` then creates `tofu-merge-queue.json` exactly as
startup does, binding `targetRef` to the target branch and `targetCheckout` to
the configured integration checkout (`TOFU_INTEGRATION_CHECKOUTS` /
`TOFU_INTEGRATION_CHECKOUT`) when one belongs to that repository, otherwise to
the repository's canonical checkout.

The fallback is a declared degradation, not a success. **Every** checkpoint
receipt carries `queueDocument`, whether that checkpoint created the document,
repaired one without target metadata, or found it already bound — an absent
report would be indistinguishable from a healthy one. It holds:

| field | values |
| --- | --- |
| `state` | `created`, `repaired`, `bound` |
| `source` | `configured-integration-checkout`, `dedicated-checkout`, `canonical-checkout` |
| `degraded` | `true` only for `canonical-checkout` |
| `targetCheckout` | the checkout the document binds |
| `detail` | what that binding means for draining |

A bootstrap additionally writes the same line to stderr. A canonical binding is
the developer's own checkout, which `open_service` will not drive, so the intent
is merged only by a driver run on that checkout directly. The document belongs to
the repository of the writer worktree, and a worker worktree may be a worktree of
another clone of the project: a document created there is never read by the
integration service of the checkout it was cloned from, so such an intent waits
forever. A document that is present and bound is never rewritten. Only a
bootstrap that genuinely cannot run (no checkout to bind, or a Git directory
that refuses the write) is refused, and that refusal names the cause instead of
reporting a missing configuration.

The driver reconciles at startup and rechecks for durable changes after one
second of idle time, including changes made while it was stopped. Startup
resumes an interrupted publication. Before publication it checks that its
checkout still owns the destination branch and is clean. Each blocked source
waits on its own evidence while later sources can publish. A merge advances
the branch by compare-and-swap. If a crash interrupts queue settlement, the
source's ancestry in the current head proves the previous publication
succeeded. `landing-queue-status` reads pending intents;
`drain-landing-queue` runs one publication pass using the same exclusive driver
lease. Green Spine verification retains its separate ref and state.

#### A queued intent names its driver or says it has none

A pending intent can only be reconciled while some process holds
`tofu-merge-queue.driver.lock`; repair dispatch and publication both run under
that lease. Holding the lease is necessary but is not itself proof of forward
progress, so the reports keep lease evidence and progress evidence separate. A
queue nobody drives keeps intents forever, and `state: queued` alone reads as
success while that happens, so neither a receipt nor a status read may stop at
`queued`:

| report | field | values |
| --- | --- | --- |
| receipt and status | `driver.state` | `live` (a process holds the driver lease), `absent` (none does) |
| receipt and status | `driver.lockHeld` | the same lease fact as a boolean: `true` only when the exclusive driver lease is held |
| receipt and status | `driver.progress.state` | `unverified` while the lease is held (a held lease is not evidence that an intent advanced), `stopped` when no process holds it |
| receipt and status | `driver.process` | `serve-landing-queue`, the driver that drains the queue |
| receipt and status | `driver.command` | the exact command that would process this checkout |
| receipt and status | `driver.drainCommand` | the same driver as one publication pass |
| receipt and status | `driver.detail` | what the lease and binding do or do not establish for this intent |
| submission receipt | `recordState` | the state the durable record holds (`queued`, or `blocked` on a conflict) |
| submission receipt | `state` | `queued` only while a driver is live; `blocked` otherwise |
| submission receipt | `blocked`, `blockedReason` | with no live driver, `blockedReason.kind` is `cannot-write-target-checkout` when this process cannot write the queue's checkout (then `blockedReason.path`, `.branch`, `.tip` and `.command` name the boundary and the caller that can land it), and `no-driver` otherwise; a live driver reports `source-blocked` |
| submission receipt | `pendingCount`, `strandedCount`, `oldestAgeSeconds` | the queue this intent joined, including every other stranded intent |

A receipt never rewrites the intent: the durable record keeps its `queued`
state so a driver that starts later settles it. `integration_submit` (both the
checkpoint fallback and an explicit `branch`) and `queue-landing` report this,
while a process that drives its own submission (`land`, `deliver`) keeps its own
settlement receipt.

`landing-queue-status` prints the same verdict plus every pending intent as a
record with `branch`, `owner`, `submittedAt`, `ageSeconds`, and `stranded`, and
the queue-wide `pendingCount`, `strandedCount` and `oldestAgeSeconds`. Without a
driver every pending record is stranded, so four orphaned landings read as
`strandedCount: 4` with their ages instead of as an idle document. A record's
age is that fact, never a threshold: nothing is expired or discarded by it.

#### `landing-queue-status` is a read-only inspection

The status command opens the queue through `LandingQueue::open_for_status`, which
performs only the checkout/branch/common-dir probe. It does not bootstrap an
unbound document, does not call the recovering loader, does not quarantine or
restore damaged bytes, and takes neither `tofu-merge-queue.lock` nor
`tofu-merge-queue.driver.lock`. Its driver probe opens an existing driver lock
read-only and uses `try_lock_exclusive`, so a concurrent reader never waits for a
writer and never invents the lock it reports missing. Content and directory
entries of a queried repository are unchanged, whether the queue is bound,
missing, unbound, damaged, or concurrently locked.

A query reports evidence instead of manufacturing an empty, healthy queue:

| status field | values |
| --- | --- |
| `documentState` | `bound`, `unbound` (document has blank/absent target binding), `missing` (no document), or `corrupt` (present but invalid or damaged) |
| `documentDetail` | why that state was reported, including that the query did not repair it |
| `recordsKnown` | `true` only when records were actually read from the document (or a readable last-known-good copy); `false` for absent/missing evidence |
| `recordsSource` | `primary`, `last-known-good`, or `none` |
| `lastKnownGood` | for a corrupt primary, the read-only state of `<document>.lkg` (`readable`, `missing`, `invalid`, `unreadable`) and its path |
| `pendingCount`, `strandedCount`, `oldestAgeSeconds` | numbers when `recordsKnown` is true; `null` when absent evidence leaves the pending set unknown |
| `driver.source`, `driver.degraded` | for `missing`, `unbound` or `corrupt`, the source names that document state and `degraded` is `true`: no binding or healthy queue is claimed without document evidence |

A corrupt primary with a readable last-known-good copy enumerates that copy's
records with `recordsSource: "last-known-good"` while still reporting
`documentState: "corrupt"` and `driver.degraded: true`; the query leaves the
quarantine and repair to the next real load (`LandingQueue::open` /
`mq_read_doc`), whose recovery protocol is unchanged. A corrupt primary with no
usable copy reports `recordsKnown: false` and null counts instead of an empty
queue. A missing or unbound document never reports a configured or canonical
binding as healthy. `stranded` keeps its existing meaning: pending records are
stranded when no process holds the driver lease; whether a held lease has made
progress remains the separate `driver.progress` verdict.

### Crash-consistent metadata stores

Every durable metadata document this domain owns is published by one protocol
(`packages/tofu-project/src/state_file.rs`): a private temporary file in the same
directory, `flush` plus `sync_all`, `rename` over the primary path, then
`sync_all` of the parent directory. A document is never written in place and a
directory entry is never left un-fsynced, so an interrupted save leaves either
the previous document or the new one.

Each save also refreshes a `<name>.lkg` copy of the bytes that were just
published. A load that meets a truncated, zero-length or unparsable document
moves it to `<name>.corrupt-<timestamp>`, appends one structured line to
`<name>.recovery.jsonl` (`event`, `kind`, `store`, `quarantine`, `restored`,
`detail`), and serves a recovery source instead of failing. Nothing is deleted
and no load panics.

| Store | Recovery source |
|---|---|
| `tofu-merge-queue.json` landing intents | last known good, else the empty queue document |
| `.git/tofu-workspaces/<digest>.json` workspace binding | last known good, else an absent binding |
| `tofu-managed.json` managed-folder manifest | last known good, else "unmanaged" |
| path-verification cache | last known good, else an empty cache (derived data) |
| discovery journal (append-only JSONL) | its own valid prefix, damaged bytes copied aside |
| worktree `admin/gitdir`, staged manifests | atomic replacement only (no fallback needed) |

The empty fallbacks are legitimate states, not corruption: an empty landing
queue is reconciled against the branches that still exist, an absent binding is
created on first use, and an unmanaged folder is the state before adoption. The
landing queue is the only store whose loss would drop work, which is why it
never falls back without first trying the last known good document.

### Automatic Green Spine regression sweeps

An accepted landing and a successful `tofu-xtask ship` verification both queue
one automatic Green Spine regression sweep for the exact landed revision. The
ledger is durable and idempotent per full commit revision: a second request for
the same revision (from either trigger, in either process) returns the existing
receipt and never schedules a second check command run.

- `packages/tofu-project/src/git_landing_publication.rs` queues the `land`
  trigger after `publish_verified`/`recover_verified` returns an accepted
  (`status: "landed"`) outcome with a commit.
- `packages/tofu-xtask/src/ship/deploy.rs` is a leaf crate that cannot depend on
  `tofu-project`, so after a verified `ship` it writes the revision-named marker
  `<git-common-dir>/tofu-green-spine/requests/<revision>`. `tofu-server`'s
  integration thread consumes markers into the same ledger.
- `packages/tofu-project/src/green_spine.rs` owns the ledger
  (`<git-common-dir>/tofu-green-spine/sweeps.json`, protected by `sweeps.lock`
  and written through `state_file::write_document`). `IntegrationService`
  drains pending receipts on its dedicated `tofu-green-spine` thread, claims
  each revision (`pending -> running`) under the lock, runs the configured check
  command through `verify_and_bisect_green_spine_with`, records
  `passed`/`failed` with the report, and emits one
  `integration.green_spine.sweep.passed` or
  `integration.green_spine.regression` log record. Without a configured check
  command nothing is queued or run.

### Lanes

The native replacement for a lane is an ordinary Git worktree on fast local
storage, plus the landing publisher. Each sustained change gets its own
worktree and branch; the shared checkout is a read-only reference while other
writers are active. The old Python lane placement/recycling tool was retired
with the Python tree. Use `git worktree add <dir> -b <branch>` and
remove the worktree after its verified commit lands. The source branch is
retained by the publisher.

## Cost bounds and operations

The native merge queue is the operational path. A configured integration
checkout owns the destination branch; the driver reconciles at startup,
rechecks after one second of idle time, and publishes ready sources
independently while a blocked source waits on its own evidence. A publication
pass uses one exclusive driver lease. A crash is resolved by the source's
ancestry in the current head, not by a second retry authority.

`landing-queue-status` inspects pending intents without writing (no bootstrap,
recovery, quarantine or lock creation); `drain-landing-queue` runs one
publication pass; `serve-landing-queue` runs the driver with a local repair
dispatcher. The repair dispatcher receives a JSON request and returns a durable
disposition (`started`, `steered`, `queued`, `replayed`); a missing receipt
leaves the request available for replay with the same id. Repair work uses its
own worktree and submits again through `integration_checkpoint`.

Queue retention follows the durable intent rows; there is no per-attempt
in-memory retry budget. A failed publication leaves the source and its evidence
in place.

### Deterministic Delivery Harness & Coalesced Release Train (2026-12-14)

- **Problem**: Requiring an LLM agent to decide step-by-step when to rebuild a
  stale `tofu-project-cli`, merge `main`, re-run generators, run minimal gates,
  land via `tofu-project-cli land`, remove worktrees, and execute `make ship`
  spends reasoning tokens on purely mechanical work, risks forgotten cleanups
  or duplicate overlapping deploys across concurrent sessions, and cannot be
  reused cleanly across external projects managed by ToFu.
- **Decision**:
  1. Define a single-authority declarative manifest schema in
     `contracts/delivery_manifest_v1.schema.json` (generated via
     `make contracts` into `packages/tofu-contracts/src/generated_delivery_manifest.rs`
     and `frontend/src/api/delivery-manifest.generated.ts`) and commit ToFu's
     own root manifest `tofu.delivery.json`. Any repository (ToFu or an
     external project) declares `landBranch`, `generators`, `verifyCmd`,
     `shipCmd`, `postLandPolicy` (`coalesced_ship` | `verify_only` | `manual`),
     `cleanupWorktree`, `toolRebuildCmd`, `resolverHook`, and `probes`.
  2. Implement `packages/tofu-project/src/delivery_manifest.rs` and
     `packages/tofu-project/src/delivery_harness.rs` reusing `LandingQueue`
     (`tofu-merge-queue.json`), `publication::land_delivered_verified`,
     `landing_source_pin::verify_for_operation`, and `state_file`
     (`tofu-delivery-state.json`). Expose four CLI commands on
     `tofu-project-cli`: `deliver`, `drain-delivery`, `delivery-status`, and
     `validate-delivery-manifest`.
  3. **Deterministic happy path (zero LLM tokens)**:
     - On `ToolStale`, execute `toolRebuildCmd` once and re-exec the fresh
       binary with `TOFU_DELIVERY_SELF_REBUILT=1`; a second stale observation
       refuses with `ResolverKind::ToolRebuildFailed` instead of looping.
     - Enqueue branch intent into `LandingQueue`. If another driver holds
       `tofu-merge-queue.driver.lock`, return `status: "queued", driverActive: true`
       immediately.
     - Under the exclusive driver lease, merge each ready branch against
       `landBranch` inside an isolated temporary candidate worktree, execute
       declared `generators` (committing refreshed outputs if changed), run
       `verifyCmd`, publish atomically via `publication::land_delivered_verified`
       with ancestry verification, and safely remove clean linked writer
       worktrees plus merged branches (`git branch -d`).
     - **Coalesced Release Train (zero debounce timers or magic constants)**:
       trigger `shipCmd` strictly on the exact queue-drained state predicate
       (`readyQueueCount == 0 && head != lastShippedHead` when
       `postLandPolicy == "coalesced_ship"`). Immediately after `shipCmd`
       succeeds, re-check `LandingQueue` for branches that arrived during
       shipping; exit only after a linearizable `driver_lock -> state_lock`
       re-check releases `driver_lock` before `state_lock`.
  4. **On-demand LLM exception handler**: *only* on genuine 3-way merge
     conflict (`merge_conflict`), generator/verification failure
     (`verify_failed`), live deploy rollback (`ship_rollback`, which preserves
     `lastShippedHead`), or failed self-rebuild (`tool_rebuild_failed`) emit a
     structured `ResolverPacketV1` (both sides' commit intents, conflict diff
     or command/rollback receipt, and exact `resumeCommand`), persist it in
     `tofu-delivery-state.json`, and invoke `resolverHook` (stdin JSON) if
     configured.
- **Alternatives considered**: Debounce windows or sleep timers before running
  `shipCmd` (rejected: violates no-tuning-hyperparameters and adds fixed
  latency even when one branch lands); separate merge/deploy queue outside
  `LandingQueue` (rejected: duplicates durable locking, pinning, and crash
  recovery); invoking an LLM turn on every landing (rejected: wastes tokens and
  latency when merges, generators, gates, and live probes succeed).

## Repository hygiene

- Generated frontend/runtime artifacts are rebuilt from merged sources. A stale
  generated file refuses publication; do not reset it to unblock a merge.
- A landing never deletes another writer's uncommitted work. Overlapping local
  text is either carried forward or resolved through the bundle above.
- Build outputs, `data/`, logs, caches and dependency trees are not source and
  must not enter a landing.
- The publisher keeps a durable recovery record until success; a failed
  publication leaves enough evidence to resume or repair.

## Invariants

- Isolation failure is fail-closed; no shared-tree fallback exists.
- Linear mode is opt-in and never controls project-tool admission; independent
  checkout leases serialize cooperating writers, not model execution.
- Checkpoints and submissions are immutable; candidate/stable updates are
  atomic and gated.
- Conflicts and gate failures preserve evidence and never consume another model
  turn automatically.
- A task's delta is computed against its exact input, not against later
  workspace bytes.
- Canonical `HEAD` and terminal outcome are never changed by clone cleanup;
  durable receipts remain.
- `LandingQueue::checkpoint` (`packages/tofu-project/src/git_landing_queue.rs`)
  refuses dirty or mid-operation writer worktrees with the exact in-progress
  Git operations and NUL-parsed `git status --porcelain -z` paths (e.g.
  `dirty worktree entries (N): ...`) so delegated Workers repair uncommitted
  changes on the next step instead of repeating blind checkpoint retries.

## Incremental verification

There is no Python affected-test selector. Use the owning crate or the matching
`make test-*` target; `make test` is the root Cargo workspace. Generated
navigation and docs checks are part of the same ladder:

```sh
make package-map-check
make docs-paths-check
make contracts-check
make test-project
```

A landing publisher does not run the test suite; the executing agent verifies
its commit before submission and records the exact gates that ran.

## Verification

```sh
make test-project
cargo test --locked --offline -p tofu-project
make test-server
make contracts-check
```

Focused publisher and workspace tests live in `packages/tofu-project/tests/`.
