"""Land a finished worktree branch on the shared checkout's current branch.

``git merge`` refuses as soon as a branch touches any file that another writer
is editing, uncommitted, in the shared checkout, so one conversation's
in-flight edit locked every branch that shared a file with it. This command
records the same ``--no-ff`` merge commit (first parent: the pre-integration
tip) without that lock:

1. Git's own merge machinery computes the merge in a private scratch worktree;
   a real branch conflict refuses. Known generated outputs are rebuilt there.
2. Every path the merge changes is compared with the shared checkout's
   current bytes. An unmodified file takes the merged content. A file with
   uncommitted concurrent edits gets a three-way source merge, so those edits
   stay in place, still uncommitted, on top of the new tip. Known generated
   outputs are rebuilt separately for the committed and working source views.
3. Holding Git's own index.lock, the plan is revalidated, files are replaced
   atomically, the index entries of exactly those paths move to the merge,
   and the branch moves by compare-and-swap.

A lane's dirty working tree is checkpointed to its branch before the attempt,
so uncommitted work is landable instead of invisible. A non-fast-forward merge
runs the merged result's affected tests in the private merge checkout; a
reproduced regression refuses with its evidence (owner decision 2026-11-28,
superseding the 2026-11-08 no-tests rule for merged results). A fast-forward is
the lane's own verified tip and needs no rerun.

The CLI submits a retriable refusal to the durable merge queue
(``lib.project_mod.merge_queue``) and returns ``queued``; the queue retries when
the branch or shared branch moves and asks the lane's conversation to resolve a
conflict or regression. After a landing, conversations whose unlanded work
changes a landed file receive a notice
(lib/project_mod/integration_radar.py), and a landed lane's checkout is
recycled for the next lane (lib/project_mod/lanes.py). The same landing also
sweeps every other lane whose branch is already on trunk; unmerged commits and
unmerged working trees keep their checkout (the latter also save their bytes at
the lane's WIP ref for `lane.py restore`).

--check previews a landing without changing anything: it merges, rebuilds
generated outputs and validates the publication plan exactly as a landing
does, then reports the paths that would change and the uncommitted edits that
would be carried forward.

Overlapping lines, a staged change, an untracked file in the way, a file-type
clash or an operation in progress refuses before anything is written. Then the
branch's worktree is removed (``git worktree remove``, never forced) and the
branch deleted (``git branch -d``) unless --keep is given.

Usage:  python3 scripts/git_land.py BRANCH [--into CHECKOUT] [--keep] [--check]
        [--json]
Exit:   0 landed, already merged, or accepted by the merge queue; 1 refused,
        nothing changed; 2 Git or filesystem error (the message states what
        was written).
Contract: docs/modules/project_integration.md, "Landing worktree branches".
Planning and publication (steps 2 and 3) are the shared
lib.project_mod.checkout_landing owner, which reviewed project deliveries also
use; generation uses the shared lib.project_mod.generated_integration owner.
"""
from __future__ import annotations

import argparse
import json
import os
from pathlib import Path
import sys
import time

# Direct CLI execution must find the same shared owners as imports do.
if __package__ in (None, ''):
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from lib.git_runtime import GIT_STALL_SECONDS  # noqa: E402 - after the path setup above
from lib.project_mod.checkout_landing import (  # noqa: E402 - after the path setup above
    IndexBusy, LandingError, Refused, Replan as _Replan, git as _git, git_paths as _git_paths,
    operations_in_progress as _operations_in_progress, plan as _plan, publish as _publish_plan,
    rev as _rev, revalidate as _revalidate)
from lib.project_mod import worktree_registry  # noqa: E402 - after the path setup above


class VerificationRegressed(Refused):
    """The merged result newly failed tests; the branch is unchanged."""

    def __init__(self, verdict) -> None:
        self.verification = {
            'status': verdict.status, 'reason': verdict.reason,
            'regressions': list(verdict.regressions),
            'preexisting': list(verdict.preexisting),
            'flaky': list(verdict.flaky),
            'selected': list(verdict.selected),
            'seconds': verdict.seconds,
            'evidence': verdict.evidence[-4000:],
        }
        super().__init__('the merged result regressed tests', list(verdict.regressions),
                         verdict.evidence or verdict.reason)


def _stale_residue(top: Path, head: str, candidates: dict) -> dict:
    """Uncommitted bytes Git already holds never block a landing (stale_residue).

    A lane landing has no delivery receipt to read, so only the history proof
    applies; a cancelled delivery's own residue still uses
    ``scripts/drop_stale_residue.py``, which reads the receipts.
    """
    from lib.project_mod import stale_residue
    return stale_residue.prove(top, head, candidates)


def _is_ancestor(top: Path, ancestor: str, descendant: str) -> bool:
    result = _git(top, 'merge-base', '--is-ancestor', ancestor, descendant, check=False)
    if result.returncode not in (0, 1):
        raise LandingError(f'git merge-base failed: {result.stderr.strip()[:800]}')
    return result.returncode == 0


def _refuse_task_input_snapshots(top: Path, branch_ref: str, source: str) -> None:
    """A platform input is borrowed context, never a worker's merge parent."""
    inputs = _git(top, 'for-each-ref', '--format=%(objectname)',
                  'refs/tofu/inputs/').stdout.split()
    if not inputs:
        return
    snapshots = set(inputs).intersection(
        _git(top, 'rev-list', f'{branch_ref}..{source}').stdout.split())
    if not snapshots:
        return
    paths = []
    for snapshot in sorted(snapshots):
        carried = _git(top, 'diff-tree', '--root', '--no-commit-id', '--name-only',
                       '-r', '-z', snapshot).stdout.split('\0')
        paths.extend(f'{snapshot}: {path}' for path in carried if path)
    branch = branch_ref.removeprefix('refs/heads/')
    raise Refused(
        'the landing range contains a task-input snapshot commit: '
        + ', '.join(sorted(snapshots)), paths,
        f'Create a fresh worktree from the shared checkout {top} at its current branch '
        f'{branch} ({branch_ref}), then cherry-pick only your own commits onto a new '
        'branch and land that branch. Do not start from the task workspace\'s HEAD.')


def _common_dir(start: Path) -> Path:
    return Path(start, _git(start, 'rev-parse', '--git-common-dir').stdout.strip()).resolve()


# Both lookups read Git's worktree registry for the one answer they need: a
# `worktree list` resolves every registered checkout (hundreds on the shared
# repository) for each landing.
def _main_checkout(start: Path) -> Path:
    common = _common_dir(start)
    if not worktree_registry.has_main_checkout(common):
        raise Refused('the repository has no main checkout to land into',
                      advice='Pass --into CHECKOUT.')
    return worktree_registry.main_worktree(common)


def _worktree_of(top: Path, ref: str) -> Path | None:
    return worktree_registry.worktree_with_branch(_common_dir(top), ref)


def _all_generated(top: Path, paths: list[str]) -> bool:
    """Every path is declared ``linguist-generated`` by the current .gitattributes."""
    fields = _git(top, 'check-attr', '-z', '--cached', 'linguist-generated', '--',
                  *paths).stdout.split('\0')
    values = fields[2::3]
    return len(values) == len(paths) and all(value in ('true', 'set') for value in values)


def _merge_tree(top: Path, head: str, source: str, *, head_ref: str = '',
                verify: bool = False, result: dict | None = None) -> str:
    """The merged tree: the branch's own for a fast-forward, else merged and
    regenerated in a private checkout.

    With VERIFY, the merged tree's affected tests run in that same private
    checkout before publication. A fast-forward is the lane's own verified
    tree, so it needs no rerun; a merge that includes new shared-branch content
    or a resolution does. A mechanical checkpoint whose tree reproduces an
    earlier tip of the shared branch is refused: that is a stale checkout or
    a revert, not a verified lane tree.
    """
    if _is_ancestor(top, head, source):
        from lib.project_mod import lanes
        tree = _git(top, 'rev-parse', f'{source}^{{tree}}').stdout.strip()
        replayed = lanes.replayed_tree(top, head_ref, tree) if head_ref else None
        if replayed is not None and replayed != head and lanes.is_checkpoint_commit(top, source):
            raise Refused(
                'the lane submission reproduces an earlier state of the shared branch',
                [],
                f'{source[:12]} has the tree of {replayed[:12]}; publishing it would '
                f'revert the commits after that state. Commit the intended revert '
                f'explicitly on the branch, then rerun.')
        if verify and result is not None:
            result['verification'] = {'status': 'skipped',
                                      'reason': 'fast-forward of the lane tip'}
        return tree
    from lib.project_mod.landing_verification import invalidate_bytecode, merge_checkout

    bases = _git(top, 'merge-base', '--all', head, source, check=False)
    if bases.returncode == 1 and not bases.stdout.strip():
        raise Refused('the branch shares no history with the current branch')
    if bases.returncode:
        raise LandingError(f'git merge-base failed: {bases.stderr.strip()[:800]}')
    # Merge and regeneration read a private working tree; never the canonical
    # checkout's source or index. All Git state stays in that checkout.
    with merge_checkout(top, head) as scratch:
        # Recorded test runs reuse this warm checkout: the sources the merge
        # rewrites must not keep a same-size, same-second stale bytecode.
        invalidate_bytecode(scratch, source)
        tree = _merge_in(top, scratch, head, source, bases.stdout.split())
        if verify and result is not None:
            _materialize_merged(scratch, tree)
            from lib.project_mod.landing_verification import verify_merge
            verdict = verify_merge(top, head, source, scratch, tree)
            result['verification'] = {
                'status': verdict.status, 'reason': verdict.reason,
                'regressions': list(verdict.regressions),
                'preexisting': list(verdict.preexisting),
                'flaky': list(verdict.flaky),
                'selected': list(verdict.selected),
                'seconds': verdict.seconds,
                'evidence': verdict.evidence[-4000:],
            }
            if verdict.status == 'regressed':
                raise VerificationRegressed(verdict)
        return tree


def _materialize_merged(scratch: Path, tree: str) -> None:
    """Put the resolved merged TREE in the private checkout without touching users."""
    _git(scratch, 'read-tree', '-u', '--reset', tree)


def _merge_in(top: Path, scratch: Path, head: str, source: str, bases: list[str]) -> str:
    """Compute the merged tree in SCRATCH, already materialized at HEAD."""
    merged = _git(scratch, 'merge-recursive', *bases, '--', head, source, check=False)
    if merged.returncode == 1:
        unmerged = _git(scratch, 'ls-files', '-u', '-z').stdout
        paths = sorted({entry.split('\t', 1)[1]
                        for entry in unmerged.split('\0') if '\t' in entry})
        if paths:
            # HEAD holds the earlier landings: an insertion the branch made at
            # the same place keeps both, HEAD's first (insertion_conflicts).
            from lib.project_mod.insertion_conflicts import resolve_insertion_conflicts
            index = {'GIT_INDEX_FILE': str(_git_paths(scratch, 'index')[0])}
            paths = resolve_insertion_conflicts(paths, lambda args: _git(
                scratch, *args, env=index, check=False, binary=True))
            if not paths:
                tree = _git(scratch, 'write-tree').stdout.strip()
                for state in ('AUTO_MERGE', 'MERGE_HEAD', 'MERGE_MODE', 'MERGE_MSG'):
                    _git_paths(scratch, state)[0].unlink(missing_ok=True)
                return tree
        if paths:
            from lib.project_mod.generated_integration import (
                GeneratedOutputError, resolve_generated_conflicts)
            def scratch_git(_root, args, env=None, **kwargs):
                environment = {'GIT_INDEX_FILE': str(_git_paths(scratch, 'index')[0])}
                environment.update(env or {})
                return _git(scratch, *args, env=environment, **kwargs)
            try:
                if resolve_generated_conflicts(
                        scratch, paths, source, scratch_git, source_root=top) is not None:
                    tree = _git(scratch, 'write-tree').stdout.strip()
                    for state in ('AUTO_MERGE', 'MERGE_HEAD', 'MERGE_MODE', 'MERGE_MSG'):
                        _git_paths(scratch, state)[0].unlink(missing_ok=True)
                    return tree
            except GeneratedOutputError as error:
                raise Refused('generated outputs could not be rebuilt', paths, str(error)) from error
        advice = ('Merge the current branch into the worktree branch, resolve and '
                  'commit there, then rerun.')
        if paths and _all_generated(top, paths):
            advice = ('Only generated files conflict. Merge the current branch into the '
                      'worktree branch, regenerate these files from the merged sources '
                      'with their generators (never hand-merge them), run their checks, '
                      'commit there, then rerun.')
        raise Refused(
            'the branch conflicts with the current branch',
            paths or [line for line in merged.stdout.splitlines()
                      if line.startswith('CONFLICT')],
            advice)
    if merged.returncode:
        raise LandingError('git merge-recursive failed: '
                           + (merged.stderr or merged.stdout).strip()[:800])
    return _git(scratch, 'write-tree').stdout.strip()


def _open_holders(path: Path) -> list[str] | None:
    """PIDs (visible to this user) holding ``path`` open; None without /proc."""
    proc = Path('/proc')
    if not proc.is_dir():
        return None
    target = os.path.realpath(path)
    holders = []
    for process in proc.iterdir():
        if not process.name.isdigit():
            continue
        try:
            if any(os.readlink(fd) == target for fd in (process / 'fd').iterdir()):
                holders.append(process.name)
        except OSError:
            continue  # exited, or not ours to inspect
    return holders


# A live index.lock holder is another publication in this checkout (another
# landing). Its critical section is delta-sized, so wait for it under the
# shared Git liveness window instead of failing the caller; a lock with no live
# holder is stale and still refuses with the manual-removal advice.
PUBLISH_LOCK_WAIT_SECONDS = GIT_STALL_SECONDS


def _busy_lock(lock_path: Path) -> tuple[Refused | None, bool]:
    """``(refusal, live_holder)`` for an existing index.lock.

    ``(None, False)``: the lock was released while it was examined, so
    publication can be planned again at once.
    """
    try:
        info = lock_path.stat()
    except FileNotFoundError:
        return None, False
    age = time.time() - info.st_mtime
    holders = _open_holders(lock_path)
    if holders == []:
        # Git closes its lock descriptor just before renaming the lock over
        # the index; a lock that left during the scan was busy, not stale.
        try:
            again = lock_path.stat()
        except FileNotFoundError:
            return None, False
        if (again.st_ino, again.st_mtime_ns) != (info.st_ino, info.st_mtime_ns):
            return None, False
    if holders is None or holders:
        owner = f'process {", ".join(holders)}' if holders else 'another Git process'
        return Refused(f'{lock_path} is held by {owner}: Git is busy in this checkout',
                       advice='Rerun when it finishes.'), True
    return Refused(
        f'{lock_path} exists ({age:.0f} s old) but no process of this user holds it open; '
        'a Git process probably exited while holding it',
        advice='Confirm no Git command is running in this checkout, remove that file '
               '(Git requires the same manual step), and rerun.'), False


def _publish(top: Path, branch_ref: str, head: str, commit: str, steps, reflog: str) -> None:
    try:
        _publish_plan(top, branch_ref, head, commit, steps, reflog)
    except IndexBusy as busy:
        refusal, live_holder = _busy_lock(busy.lock_path)
        if refusal is None:
            raise _Replan() from None
        if not live_holder:
            raise refusal from None
        deadline = time.monotonic() + PUBLISH_LOCK_WAIT_SECONDS
        while True:
            if not busy.lock_path.exists():
                raise _Replan() from None
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise refusal from None
            time.sleep(min(0.05, remaining))


def _cleanup(top: Path, source_ref: str, tip: str) -> list[str]:
    """Retire a source checkout only once its current commits have landed."""
    from lib.project_mod import lanes
    notes = []
    name = source_ref.removeprefix('refs/heads/')
    worktree = _worktree_of(top, source_ref)
    source_tip = _rev(top, source_ref)
    integrated = False
    if source_tip and not _is_ancestor(top, source_tip, tip):
        integrated = lanes.branch_integrated(lanes.repository(top), tip, name)
        if not integrated:
            return [f'kept branch {name}: it has unlanded commits; land it again',
                    *([f'kept worktree {worktree}'] if worktree is not None else [])]
    if worktree is not None:
        repo = lanes.repository(top)
        if lanes.is_lane(repo, worktree):
            outcome = lanes.retire_lane(repo, worktree, tip, release_bindings=True)
            if outcome == 'kept':
                return [f'kept lane {worktree}: it has uncommitted or untracked files',
                        f'kept branch {name}: its lane remains']
            notes.append(f'recycled lane {worktree} for the next lane' if outcome == 'spare'
                         else f'removed lane {worktree}')
        else:
            removed = _git(top, 'worktree', 'remove', str(worktree), check=False)
            if removed.returncode:
                return [f'kept worktree {worktree}: {removed.stderr.strip()}',
                        f'kept branch {name}: its worktree remains']
            notes.append(f'removed worktree {worktree}')
    # -D is safe only after branch_integrated proved the content is on TIP;
    # --no-ff merges of patch-equivalent branches are not ancestors.
    deleted = _git(top, 'branch', '-D' if integrated else '-d', name, check=False)
    notes.append(f'deleted branch {name}' if deleted.returncode == 0
                 else f'kept branch {name}: {deleted.stderr.strip()}')
    if deleted.returncode == 0:
        lanes.drop_wip(lanes.repository(top), name)
    return notes


def _checkpoint_lane(top: Path, branch: str) -> str | None:
    """Commit a lane's dirty working tree to its branch before landing it.

    A lane's work is its branch. Uncommitted bytes used to be invisible to
    ``git_land``, which then reported an ahead-zero branch as already merged
    while the work sat in the checkout. The checkpoint makes the branch the
    durable, landable source and leaves the working tree clean for cleanup.
    """
    from lib.project_mod import lanes
    checkout = _worktree_of(top, f'refs/heads/{branch}')
    if checkout is None:
        return None
    repo = lanes.repository(top)
    if not lanes.is_lane(repo, checkout):
        return None
    try:
        return lanes.commit_checkpoint(checkout, message=f'Lane submission: {branch}')
    except lanes.StaleCheckoutError as error:
        raise Refused(
            'the lane working tree is stale and would revert its own history',
            [str(checkout)], str(error),
            'Restore the lane checkout to HEAD, or commit the intended revert '
            'explicitly, then rerun.') from error
    except (lanes.LaneError, OSError) as error:
        detail = str(error)[:600]
        reason = ('the lane checkout has an operation in progress'
                  if 'operation in progress' in detail else
                  'the lane has unresolved merge conflicts'
                  if 'unresolved merge conflict' in detail else
                  'the lane checkout could not be checkpointed')
        raise Refused(reason, [str(checkout)], detail) from error


def _retriable(refusal: Refused) -> bool:
    if isinstance(refusal, VerificationRegressed):
        return True
    reason = refusal.reason
    return ('conflicts with the current branch' in reason
            or 'generated outputs could not be rebuilt' in reason
            or 'uncommitted work this landing would overwrite' in reason
            or 'staged changes' in reason
            or 'operation is in progress' in reason
            or 'operation in progress' in reason
            or 'working tree is stale' in reason
            or 'reproduces an earlier state' in reason
            or 'could not be checkpointed' in reason
            or 'index.lock' in reason)


def land(branch: str, *, into: str | None = None, keep: bool = False,
         check: bool = False, cwd: str | os.PathLike = '.',
         verify: bool = False, from_queue: bool = False,
         submit_on_refusal: bool = False) -> dict:
    """Land BRANCH; raises Refused (nothing changed) or LandingError.

    VERIFY runs the merged result's affected tests when the merge is not a
    fast-forward of the lane's own verified tip. SUBMIT_ON_REFUSAL records a
    retriable refusal as a durable merge-queue intent and returns
    ``status='queued'``; the CLI sets it, while the queue itself
    (``FROM_QUEUE``) never resubmits.
    """
    top = (Path(_git(into, 'rev-parse', '--show-toplevel').stdout.strip()) if into
           else _main_checkout(Path(cwd)))
    source_ref = _git(top, 'rev-parse', '--symbolic-full-name', branch,
                      check=False).stdout.strip()
    is_branch = source_ref.startswith('refs/heads/')
    label = source_ref.removeprefix('refs/heads/') if is_branch else str(branch)[:12]
    try:
        result = _land_now(branch, into=into, keep=keep, check=check, cwd=cwd,
                           verify=verify)
    except Refused as refusal:
        if (not submit_on_refusal or check or from_queue or not is_branch
                or not _retriable(refusal)):
            raise
        try:
            from lib.project_mod import merge_queue
            checkout = _worktree_of(top, source_ref)
            record = merge_queue.submit(
                top, label, source_tip=_rev(top, source_ref),
                checkout=str(checkout or ''), reason=refusal.reason)
        except Exception as error:  # noqa: BLE001 - the printed refusal stays actionable
            print(f'Merge queue submission failed: {error}', file=sys.stderr)
            raise
        target = _git(top, 'symbolic-ref', '-q', '--short', 'HEAD',
                      check=False).stdout.strip()
        return {'status': 'queued', 'branch': label, 'into': target,
                'checkout': str(top), 'reason': refusal.reason,
                'paths': list(refusal.paths), 'queue': record.as_dict()}
    if is_branch and not check:
        try:
            from lib.project_mod import merge_queue
            merge_queue.clear(
                top, label,
                through=str(result.get('commit') or result.get('preIntegration')
                            or result.get('source') or ''))
        except Exception:  # a stale intent must never undo a published landing
            pass
    return result


def _land_now(branch: str, *, into: str | None = None, keep: bool = False,
              check: bool = False, cwd: str | os.PathLike = '.',
              verify: bool = False) -> dict:
    """One landing attempt; the CLI wrapper above owns queue submission."""
    top = (Path(_git(into, 'rev-parse', '--show-toplevel').stdout.strip()) if into
           else _main_checkout(Path(cwd)))
    branch_ref = _git(top, 'symbolic-ref', '-q', 'HEAD', check=False).stdout.strip()
    if not branch_ref.startswith('refs/heads/'):
        raise Refused(f'{top} has no checked-out branch to land on')
    source_ref = _git(top, 'rev-parse', '--symbolic-full-name', branch, check=False).stdout.strip()
    is_branch = source_ref.startswith('refs/heads/')
    label = source_ref.removeprefix('refs/heads/') if is_branch else str(branch)[:12]
    if is_branch and not check:
        _checkpoint_lane(top, label)
    source = _rev(top, branch)
    if not source:
        raise Refused(f'{branch!r} does not name a commit')
    if source_ref == branch_ref:
        raise Refused(f'{branch} is the branch checked out in {top}')
    busy = _operations_in_progress(top)
    if busy:
        raise Refused(f'{top} has an operation in progress ({", ".join(busy)})',
                      advice='Rerun after it finishes.')
    file_mode = _git(top, 'config', '--bool', 'core.fileMode', check=False).stdout.strip() != 'false'
    target = branch_ref.removeprefix('refs/heads/')
    message = (f"Merge branch '{label}' into {target}" if is_branch
               else f"Merge commit '{label}' into {target}")
    result: dict = {'branch': label, 'into': target, 'checkout': str(top), 'source': source}
    merged_for = tree = None
    while True:
        head = _rev(top, branch_ref)
        result['preIntegration'] = head
        if _is_ancestor(top, source, head):
            result['status'] = 'already-merged'
            break
        _refuse_task_input_snapshots(top, branch_ref, source)
        if merged_for != head:
            tree = _merge_tree(top, head, source, head_ref=branch_ref,
                               verify=verify and not check, result=result)
        merged_for = head
        if tree == _git(top, 'rev-parse', f'{head}^{{tree}}').stdout.strip():
            # The branch adds no content the shared branch lacks (already
            # applied elsewhere, or a sync merge with nothing left). Publishing
            # an empty merge would be noise; cleanup retires the branch.
            result['status'] = 'already-merged'
            break
        try:
            steps = _plan(top, head, tree, file_mode, residue=_stale_residue)
            result.update(paths=len(steps), carried=[step.path for step in steps if step.carried],
                          disposed=[f'{step.path}: {step.disposed}' for step in steps if step.disposed])
            if check:
                _revalidate(top, branch_ref, head, steps)
                result['status'] = 'landable'
                return result
            commit = _git(top, 'commit-tree', steps.tree, '-p', head, '-p', source, '-m', message).stdout.strip()
            _publish(top, branch_ref, head, commit, steps,
                     f'merge {label}: landed by scripts/git_land.py')
        except _Replan:
            continue
        result.update(status='landed', commit=commit)
        break
    if check:
        return result
    if result['status'] == 'landed':
        result['notified'] = _notify_concurrent_writers(top, head, result['commit'], label,
                                                        source_ref if is_branch else '')
    if not keep and is_branch:
        result['cleanup'] = _cleanup(top, source_ref, result.get('commit') or head)
    result['laneSweep'] = _sweep_lanes(top, skip={label} if keep else ())
    return result


def _sweep_lanes(top: Path, *, skip=()) -> list[str]:
    """Retire every other merged lane; never fail the landing that triggered it."""
    try:
        from lib.project_mod import lanes
        result = lanes.cleanup_merged_lanes(top, skip_branches=set(skip))
    except Exception as error:  # noqa: BLE001 - the published landing is already durable
        return [f'lane sweep skipped: {error}']
    notes = []
    if result.get('busy'):
        notes.append('lane sweep: another sweep is running; nothing changed')
    for item in result.get('cleaned') or ():
        notes.append(f"lane sweep: cleaned {item['branch']} ({item.get('outcome') or 'retired'})")
    for item in result.get('saved') or ():
        kept = ' (checkout kept)' if item.get('kept') else ''
        notes.append(f"lane sweep: saved {item['branch']} at {item.get('wip') or '?'}{kept}; "
                     f"restore with `lane.py restore {item['branch']}`")
    for item in result.get('kept') or ():
        extra = f" ({item['ahead']} ahead)" if item.get('ahead') else ''
        notes.append(f"lane sweep: kept {item['branch']}: {item.get('reason')}{extra}")
    return notes


def _notify_concurrent_writers(top: Path, head: str, commit: str, label: str,
                               source_ref: str) -> list[dict]:
    """Leave integration-radar notices; advice only, so a failure never fails the landing."""
    try:
        from lib.project_mod.integration_radar import notify_landing
        paths = _git(top, 'diff', '--name-only', '--no-renames', '-z', head, commit).stdout
        subject = _git(top, 'log', '-1', '--no-merges', '--format=%s',
                       f'{head}..{commit}').stdout.strip()
        return notify_landing(top, [path for path in paths.split('\0') if path],
                              commit=commit, subject=subject, branch=label,
                              landed_root=_worktree_of(top, source_ref) if source_ref else None)
    except Exception as error:  # noqa: BLE001 - advice must never undo a published landing
        print(f'Integration radar notices skipped: {error}', file=sys.stderr)
        return []


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description='Land a finished worktree branch on the shared checkout without '
                    'locking on other writers\' uncommitted edits.')
    parser.add_argument('branch', help='branch (or commit) to land')
    parser.add_argument('--into', help='checkout whose current branch receives the merge '
                                       '(default: the repository\'s main checkout)')
    parser.add_argument('--keep', action='store_true',
                        help='keep the worktree and branch after landing')
    parser.add_argument('--check', action='store_true',
                        help='preview the landing: merge privately and report the paths '
                             'that would change; changes nothing')
    parser.add_argument('--json', action='store_true',
                        help='print the landing result as one JSON document')
    parser.add_argument('--from-queue', action='store_true',
                        help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    from contextlib import nullcontext
    from lib.runtime.protected_steps import protected_step
    try:
        # A restart must not boot from a half-landed checkout (restart protection).
        with nullcontext() if args.check else protected_step(
                'git_land', detail=args.branch,
                on_wait=lambda message: print(message, file=sys.stderr, flush=True)):
            result = land(args.branch, into=args.into, keep=args.keep, check=args.check,
                          verify=not args.check, from_queue=args.from_queue,
                          submit_on_refusal=not args.from_queue)
    except Refused as refusal:
        print(f'Refused: {refusal.reason}. Nothing was changed.')
        for path in refusal.paths:
            print(f'  {path}')
        if refusal.advice:
            print(refusal.advice)
        return 1
    except LandingError as error:
        print(f'Error: {error}', file=sys.stderr)
        return 2
    if args.json:
        print(json.dumps(result, ensure_ascii=False, sort_keys=True))
        return 0
    status = result['status']
    if status == 'queued':
        print(f"Queued {result['branch']} for landing on {result['into']}: {result['reason']}.")
        print('The merge queue retries automatically when the branch or shared branch moves; '
              'the lane\'s conversation is asked to resolve a conflict or regression.')
        for path in result.get('paths') or ():
            print(f'  {path}')
        return 0
    if status == 'already-merged':
        print(f"{result['branch']} is already merged into {result['into']} "
              f"({result['preIntegration']}).")
    elif status == 'landable':
        print(f"{result['branch']} merges cleanly into {result['into']}: "
              f"{result['paths']} paths would change.")
    else:
        print(f"Landed {result['branch']} on {result['into']}: merge {result['commit']}; "
              f"pre-integration tip {result['preIntegration']}; {result['paths']} paths changed.")
    verification = result.get('verification') or {}
    if verification.get('status') == 'passed':
        print('Merged-result verification passed' +
              (f" ({verification['reason']})" if verification.get('reason') else '') + '.')
    elif verification.get('status') == 'unavailable':
        print('Merged-result verification was unavailable; the landing was published: '
              + str(verification.get('reason') or 'no evidence'))
    if result.get('carried'):
        print('Carried forward uncommitted edits in: ' + ', '.join(result['carried']))
    for item in result.get('notified', []):
        who = f"\"{item['title']}\" ({item['writer']})" if item['title'] else item['writer']
        print(f"Notified {who}, whose unlanded work in {item['checkout']} also changes: "
              + ', '.join(item['paths']))
    for note in result.get('cleanup', []):
        print(note)
    for note in result.get('laneSweep', []):
        print(note)
    return 0


if __name__ == '__main__':
    sys.exit(main())
