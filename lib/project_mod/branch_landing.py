"""Land a finished worktree branch on the shared checkout's current branch.

``git merge`` refuses as soon as a branch touches any file that another writer
is editing, uncommitted, in the shared checkout, so one conversation's
in-flight edit locked every branch that shared a file with it. This command
records the same ``--no-ff`` merge commit (first parent: the pre-integration
tip) in sub-second time without blocking on slow test suites:

1. Git's native in-memory ORT merge (``git merge-tree --write-tree``) computes
   the merged tree without materializing a scratch worktree. Deterministic
   insertion/append-only and known generated-output conflicts resolve in a
   private index; real conflicts refuse immediately.
2. A sub-second structural sanity check validates newly changed Python/JSON
   blobs and conflict markers directly from Git objects.
3. Every path the merge changes is compared with the shared checkout's
   current bytes. An unmodified file takes the merged content. A file with
   uncommitted concurrent edits gets a three-way source merge, so those edits
   stay in place, still uncommitted, on top of the new tip. Known generated
   outputs are rebuilt separately for the committed and working source views.
4. Holding ``protected_step('git_land')`` and Git's own ``index.lock`` ONLY
   for this delta-sized critical section, the plan is revalidated, files are
   replaced atomically, the index entries of exactly those paths move to the
   merge, and the branch moves by compare-and-swap.

A lane's dirty working tree is checkpointed to its branch before the attempt,
so uncommitted work is landable instead of invisible. By owner decision
(2026-11-30), slow merged-result test verification is decoupled from
synchronous landing and owned by the asynchronous Green Spine verifier
(``refs/tofu/verified``) with batch verification, O(log N) bisect, and
auto-revert; pass ``--verify`` only when explicitly requesting synchronous
pre-publication test verification.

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
        [--verify] [--json]
Exit:   0 landed, already merged, or accepted by the merge queue; 1 refused,
        nothing changed; 2 Git or filesystem error (the message states what
        was written).
Contract: docs/modules/project_integration.md, "Landing worktree branches".
Planning and publication (steps 3 and 4) are the shared
lib.project_mod.checkout_landing owner, which reviewed project deliveries also
use; generation uses the shared lib.project_mod.generated_integration owner.
"""
from __future__ import annotations

import argparse
import base64
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import sys
import tempfile
import time

# Direct CLI execution must find the same shared owners as imports do.
if __package__ in (None, ''):
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from lib.git_runtime import GIT_STALL_SECONDS  # noqa: E402 - after the path setup above
from lib.project_mod import _rust_bridge  # noqa: E402 - after the path setup above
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


def _read_blobs(top: Path, oids: list[str]) -> dict[str, bytes]:
    """Read Git blobs in one cat-file --batch invocation (Rust parser)."""
    unique = list(dict.fromkeys(oid for oid in oids if oid))
    if not unique:
        return {}
    raw = _git(top, 'cat-file', '--batch', binary=True,
               stdin=(''.join(oid + '\n' for oid in unique)).encode('ascii')).stdout
    decoded = _rust_bridge.call('bl_parse_blobs_batch', {
        'raw_b64': base64.b64encode(raw).decode('ascii'), 'unique_oids': unique,
    })
    return {k: base64.b64decode(v) for k, v in decoded.items()}


def _blob_defect(path: str, data: bytes) -> str:
    """Sub-second structural validation for one changed text blob (Rust + Python compile)."""
    res = _rust_bridge.call('bl_blob_defect_check', {
        'path': path, 'data_b64': base64.b64encode(data).decode('ascii'),
    })
    if res['defect']:
        return res['defect']
    if res['need_py_compile']:
        try:
            compile(data.decode('utf-8'), path, 'exec')
        except SyntaxError as error:
            return f'Python syntax error at line {error.lineno}: {error.msg}'
    return ''


def _sanity_check_tree(top: Path, head: str, tree: str) -> None:
    """Fast object-only sanity check on newly changed blobs (zero checkout)."""
    diff_out = _git(top, 'diff', '--raw', '-z', '--no-renames', '--no-abbrev',
                    '--no-ext-diff', head, tree).stdout
    candidates = _rust_bridge.call('bl_sanity_candidates', {'diff_stdout': diff_out})
    if not candidates:
        return
    new_blobs = _read_blobs(top, [new_oid for _, _, new_oid in candidates])
    broken = [(path, old_oid, defect)
              for path, old_oid, new_oid in candidates
              if (data := new_blobs.get(new_oid)) is not None
              and (defect := _blob_defect(path, data))]
    if not broken:
        return
    old_blobs = _read_blobs(top, [old_oid for _, old_oid, _ in broken if old_oid])
    newly_broken = [
        f'{path}: {defect}' for path, old_oid, defect in broken
        if not ((old_data := old_blobs.get(old_oid)) is not None and _blob_defect(path, old_data))
    ]
    if newly_broken:
        raise Refused(
            'the merged result failed fast structural checks',
            newly_broken,
            'Fix the syntax, JSON, or conflict-marker error in the branch, commit, and rerun.')


def _resolve_in_memory_conflicts(top: Path, source: str, partial_tree: str,
                                 stage_records: list[str]) -> str:
    """Resolve deterministic merge conflicts in a private index (zero worktree)."""
    cplan = _rust_bridge.call('bl_conflict_plan', {
        'partial_tree': partial_tree, 'stage_records': list(stage_records),
    })
    paths = cplan['paths']
    with tempfile.TemporaryDirectory(prefix='git-land-merge-idx-') as directory:
        idx_env = {'GIT_INDEX_FILE': str(Path(directory) / 'index')}
        _git(top, 'read-tree', partial_tree, env=idx_env)
        if cplan['removals']:
            _git(top, 'update-index', '-z', '--index-info', stdin=cplan['removals'], env=idx_env)
        if cplan['stage_stdin']:
            _git(top, 'update-index', '-z', '--index-info', stdin=cplan['stage_stdin'], env=idx_env)
        if paths:
            from lib.project_mod.insertion_conflicts import resolve_insertion_conflicts
            paths = resolve_insertion_conflicts(
                paths, lambda args: _git(top, *args, env=idx_env, check=False, binary=True))
            if not paths:
                return _git(top, 'write-tree', env=idx_env).stdout.strip()
        if paths:
            from lib.project_mod.generated_integration import (
                GeneratedOutputError, resolve_generated_conflicts)

            def idx_git(_root, args, env=None, **kwargs):
                environment = dict(idx_env)
                environment.update(env or {})
                return _git(top, *args, env=environment, **kwargs)

            try:
                if resolve_generated_conflicts(
                        top, paths, source, idx_git, source_root=top) is not None:
                    return _git(top, 'write-tree', env=idx_env).stdout.strip()
            except GeneratedOutputError as error:
                raise Refused('generated outputs could not be rebuilt', paths, str(error)) from error
        advice = _rust_bridge.call('bl_conflict_advice', {
            'all_generated': bool(paths and _all_generated(top, paths)),
        })
        raise Refused('the branch conflicts with the current branch', paths, advice)


def _merge_tree_in_memory(top: Path, head: str, source: str) -> str | None:
    """Compute a three-way merged tree entirely in memory via Git 2.38+ ORT merge-tree."""
    merged = _git(top, 'merge-tree', '--write-tree', '--no-messages', '-z',
                  head, source, check=False)
    cls = _rust_bridge.call('bl_classify_merge_tree', {
        'returncode': int(merged.returncode), 'stdout': merged.stdout or '',
        'stderr': merged.stderr or '',
    })
    st = cls['status']
    if st == 'ok':
        return cls['tree']
    if st == 'conflict':
        return _resolve_in_memory_conflicts(top, source, cls['partial_tree'], cls['stage_records'])
    if st == 'unrelated':
        raise Refused('the branch shares no history with the current branch')
    if st == 'unsupported':
        return None
    raise LandingError(cls['detail'])


def _verdict_dict(verdict) -> dict:
    return _rust_bridge.call('bl_verdict_dict', {
        'status': verdict.status, 'reason': verdict.reason,
        'regressions': list(verdict.regressions), 'preexisting': list(verdict.preexisting),
        'flaky': list(verdict.flaky), 'selected': list(verdict.selected),
        'seconds': float(verdict.seconds), 'evidence': verdict.evidence or '',
    })


def _verify_tree(top: Path, head: str, source: str, tree: str, result: dict) -> None:
    """Run synchronous merged-result verification only when explicitly requested."""
    from lib.project_mod.landing_verification import invalidate_bytecode, merge_checkout, verify_merge
    with merge_checkout(top, head) as scratch:
        invalidate_bytecode(scratch, source)
        _materialize_merged(scratch, tree)
        verdict = verify_merge(top, head, source, scratch, tree)
        result['verification'] = _verdict_dict(verdict)
        if verdict.status == 'regressed':
            raise VerificationRegressed(verdict)


def _merge_tree(top: Path, head: str, source: str, *, head_ref: str = '',
                verify: bool = False, result: dict | None = None) -> str:
    """The merged tree: the branch's own for a fast-forward, else computed in memory.

    Uses Git 2.38+ ``merge-tree --write-tree`` (zero worktree checkout) and
    resolves insertion/generated conflicts in a private index. Falls back to
    ``merge_checkout`` + ``merge-recursive`` only on older Git. With explicit
    VERIFY, runs ``verify_merge`` on the merged tree; default landings run no
    slow tests (async Green Spine owns merged-result verification, owner
    decision 2026-11-30).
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
    tree = _merge_tree_in_memory(top, head, source)
    if tree is not None:
        if verify and result is not None:
            _verify_tree(top, head, source, tree, result)
        return tree
    from lib.project_mod.landing_verification import invalidate_bytecode, merge_checkout

    bases = _git(top, 'merge-base', '--all', head, source, check=False)
    if bases.returncode == 1 and not bases.stdout.strip():
        raise Refused('the branch shares no history with the current branch')
    if bases.returncode:
        raise LandingError(f'git merge-base failed: {bases.stderr.strip()[:800]}')
    with merge_checkout(top, head) as scratch:
        invalidate_bytecode(scratch, source)
        tree = _merge_in(top, scratch, head, source, bases.stdout.split())
        if verify and result is not None:
            _materialize_merged(scratch, tree)
            from lib.project_mod.landing_verification import verify_merge
            verdict = verify_merge(top, head, source, scratch, tree)
            result['verification'] = _verdict_dict(verdict)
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
        conflict = _rust_bridge.call('bl_merge_conflict_advice', {
            'unmerged_stdout': '', 'merged_stdout': merged.stdout,
            'all_generated': bool(paths and _all_generated(top, paths)), 'paths_override': paths,
        })
        raise Refused('the branch conflicts with the current branch',
                      conflict['paths'], conflict['advice'])
    if merged.returncode:
        raise LandingError('git merge-recursive failed: '
                           + (merged.stderr or merged.stdout).strip()[:800])
    return _git(scratch, 'write-tree').stdout.strip()


def _open_holders(path: Path) -> list[str] | None:
    """PIDs (visible to this user) holding ``path`` open; None without /proc (Rust)."""
    return _rust_bridge.call('bl_open_holders', {'path': str(path)})


PUBLISH_LOCK_WAIT_SECONDS = GIT_STALL_SECONDS


def _busy_lock(lock_path: Path) -> tuple[Refused | None, bool]:
    """``(refusal, live_holder)`` for an existing index.lock (Rust)."""
    try:
        info = lock_path.stat()
    except FileNotFoundError:
        return None, False
    holders = _open_holders(lock_path)
    res = _rust_bridge.call('bl_busy_lock_decision', {
        'lock_path': str(lock_path), 'now_s': time.time(), 'initial_ino': info.st_ino,
        'initial_mtime_ns': info.st_mtime_ns, 'initial_mtime_s': info.st_mtime, 'holders': holders,
    })
    if res['action'] == 'replan':
        return None, False
    return Refused(res['reason'], advice=res['advice']), bool(res['live_holder'])


@contextlib.contextmanager
def _branch_land_lock(top: Path, label: str):
    """Prevent duplicate concurrent landings of the exact same branch.

    Different branches use distinct lock files and never block each other.
    """
    common = _common_dir(top)
    locks_dir = common / 'tofu-land-locks'
    locks_dir.mkdir(parents=True, exist_ok=True)
    digest = hashlib.sha256(label.encode('utf-8')).hexdigest()[:24]
    lock_path = locks_dir / f'{digest}.lock'
    handle = open(lock_path, 'a+')
    try:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise Refused(
                f'branch {label} is already being landed by another process',
                advice='Wait for the in-progress landing to finish.') from None
        yield
    finally:
        handle.close()


def _commit_message(top: Path, label: str, target: str, is_branch: bool,
                    source_ref: str) -> str:
    """Build the merge commit message with structured owner trailers (Rust)."""
    owner, owner_user_id = '', 0
    if is_branch:
        checkout = _worktree_of(top, source_ref)
        if checkout is not None:
            try:
                from lib.project_mod import workspace_binding
                binding = workspace_binding.binding_for_root(top, checkout)
                if binding is not None:
                    owner, owner_user_id = binding.conversation, binding.user_id
            except Exception:
                pass
        if not owner:
            try:
                from lib.project_mod import merge_queue
                queued = merge_queue.branch_state(top, label)
                if queued is not None:
                    owner = queued.owner
                    owner_user_id = owner_user_id or queued.owner_user_id
            except Exception:
                pass
        if not owner:
            owner = str(os.environ.get('TOFU_CONV_ID') or '').strip()
        if owner_user_id <= 0:
            try:
                owner_user_id = int(os.environ.get('TOFU_USER_ID') or 0)
            except ValueError:
                owner_user_id = 0
    return _rust_bridge.call('bl_commit_message', {
        'label': label, 'target': target, 'is_branch': bool(is_branch),
        'owner': owner, 'owner_user_id': int(owner_user_id),
    })


def _publish(top: Path, branch_ref: str, head: str, commit: str, steps, reflog: str,
             *, detail: str = '', on_wait=None) -> None:
    """Publish delta files, index, and branch ref under a minimal protected step.

    ``protected_step('git_land')`` guards ONLY this ~50ms checkout-mutation
    critical section, never private merge computation or optional test runs, so
    server restarts and landings never deadlock each other.
    """
    from lib.runtime.protected_steps import protected_step
    while True:
        try:
            with protected_step('git_land', detail=detail, on_wait=on_wait):
                _publish_plan(top, branch_ref, head, commit, steps, reflog)
            return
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
        reason = _rust_bridge.call('bl_classify_checkpoint_error', {'detail': detail})
        raise Refused(reason, [str(checkout)], detail) from error


def _retriable(refusal: Refused) -> bool:
    return bool(_rust_bridge.call('bl_is_retriable', {
        'is_verification_regressed': isinstance(refusal, VerificationRegressed),
        'reason': refusal.reason,
    }))


def land(branch: str, *, into: str | None = None, keep: bool = False,
         check: bool = False, cwd: str | os.PathLike = '.',
         verify: bool = False, from_queue: bool = False,
         submit_on_refusal: bool = False, on_wait=None) -> dict:
    """Land BRANCH; raises Refused (nothing changed) or LandingError.

    By owner decision (2026-11-30), VERIFY defaults to False so landings
    complete in <1s and asynchronous Green Spine verification certifies
    ``refs/tofu/verified``. Pass ``verify=True`` only to opt into synchronous
    pre-publication test verification. SUBMIT_ON_REFUSAL records a retriable
    refusal as a durable merge-queue intent and returns ``status='queued'``;
    the CLI sets it, while the queue itself (``FROM_QUEUE``) never resubmits.
    """
    top = (Path(_git(into, 'rev-parse', '--show-toplevel').stdout.strip()) if into
           else _main_checkout(Path(cwd)))
    source_ref = _git(top, 'rev-parse', '--symbolic-full-name', branch,
                      check=False).stdout.strip()
    is_branch = source_ref.startswith('refs/heads/')
    label = source_ref.removeprefix('refs/heads/') if is_branch else str(branch)[:12]
    lock = contextlib.nullcontext() if check else _branch_land_lock(top, label)
    try:
        with lock:
            result = _land_now(branch, into=into, keep=keep, check=check, cwd=cwd,
                               verify=verify, on_wait=on_wait)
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
              verify: bool = False, on_wait=None) -> dict:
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
    message = _commit_message(top, label, target, is_branch, source_ref)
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
        _sanity_check_tree(top, head, tree)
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
                     f'merge {label}: landed by scripts/git_land.py',
                     detail=label, on_wait=on_wait)
        except _Replan:
            continue
        result.update(status='landed', commit=commit)
        break
    if check:
        return result
    if result['status'] == 'landed':
        result['notified'] = _notify_concurrent_writers(top, head, result['commit'], label,
                                                        source_ref if is_branch else '')
        try:
            from lib.project_mod import merge_queue
            merge_queue.register_repo(top)
        except Exception:  # registration is advisory; landing is already durable
            pass
    if not keep and is_branch:
        result['cleanup'] = _cleanup(top, source_ref, result.get('commit') or head)
    result['laneSweep'] = _sweep_lanes(top, skip={label} if keep else ())
    return result


def _sweep_lanes(top: Path, *, skip=()) -> list[str]:
    """Retire every other clean merged lane; never fail or stall the landing."""
    try:
        from lib.project_mod import lanes
        result = lanes.cleanup_merged_lanes(top, skip_branches=set(skip), save_dirty=False)
    except Exception as error:  # noqa: BLE001 - the published landing is already durable
        return [f'lane sweep skipped: {error}']
    return _rust_bridge.call('bl_format_sweep_notes', {'result': result})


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
    parser.add_argument('--verify', action='store_true',
                        help='opt in to synchronous merged-result test verification before '
                             'publishing (default: fast-land, verified asynchronously by '
                             'the Green Spine)')
    parser.add_argument('--json', action='store_true',
                        help='print the landing result as one JSON document')
    parser.add_argument('--from-queue', action='store_true',
                        help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    try:
        result = land(
            args.branch, into=args.into, keep=args.keep, check=args.check,
            verify=bool(args.verify and not args.check), from_queue=args.from_queue,
            submit_on_refusal=not args.from_queue,
            on_wait=lambda message: print(message, file=sys.stderr, flush=True))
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
    for line in _rust_bridge.call('bl_format_cli_lines', {'result': result}):
        print(line)
    return 0


if __name__ == '__main__':
    sys.exit(main())
