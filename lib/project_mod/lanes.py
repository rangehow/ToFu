"""Lanes: a branch plus a warm local checkout for one unit of work.

Responsibility
    Create, recycle, save, restore and remove the lanes of a Git repository. A lane is
    a branch and a linked worktree on fast local storage. Its durable state is
    in Git: the branch's commits. After every task that wrote in it, a
    settlement commits the working tree onto the branch (``commit_checkpoint``)
    and merges the shared branch forward (``sync_lane_with_trunk``); a
    work-in-progress commit at ``refs/tofu/lanes/<branch>`` remains the fallback
    when the branch cannot move. The checkout is therefore reconstructible
    (``restore_lane``),
    which is what lets lanes live on fast storage whose persistence is
    unproven. Landing retires a clean lane's checkout as a spare of its
    repository; the next lane takes a spare and rewrites only the files that
    differ instead of checking out the whole tree. When none is left,
    ``ensure_next_spare`` prepares the next one in a detached process, under a
    ``.preparing-`` name that is renamed to a spare only once complete; that
    preparation also retires spares an earlier placement left elsewhere.

Entry points
    ``create_lane``, ``restore_lane``, ``remove_lane``, ``retire_lane``,
    ``commit_checkpoint``, ``sync_lane_with_trunk``, ``save_wip``,
    ``cleanup_merged_lanes``, ``save_task_lanes``, ``list_lanes``, ``drop_wip``,
    ``repository``, ``is_lane``, ``bound_task_checkout``, ``prepare_spare``,
    ``ensure_next_spare``.
    CLI: ``lib.project_mod.lane_cli`` (``python -m``, wrapped for the documented
    command spelling by the export-excluded ``scripts/lane.py``); ``new`` and
    ``restore`` call ``ensure_next_spare``; ``scripts/git_land.py`` retires a
    landed lane.

Dependencies: the git executable; ``serverctl_pkg.local_placement``
(``PURPOSE_LANES``); ``managed_repository`` (the content policy a capture
honours, imported when one runs); ``lib.tools.process_environment`` for Git's
environment. Standard library otherwise.
Contract: docs/modules/project_integration.md, "Lanes".
"""
from __future__ import annotations

import contextlib
import dataclasses
import fcntl
import hashlib
import os
import re
import shutil
import subprocess
import sys
import tempfile
import uuid
from pathlib import Path

WIP_REF_PREFIX = 'refs/tofu/lanes/'
# Tofu records the input of the isolated checkout it binds a platform Worker to
# at refs/tofu/inputs/u<owner>/<task>, and places that checkout at
# <root>/<repository key>/u<owner>/<task> (lib/integration_control.py,
# _input_ref and _task_destination).
TASK_INPUT_REF_PREFIX = 'refs/tofu/inputs/'
_SPARE_PREFIX = '.spare-'
_PREPARING_PREFIX = '.preparing-'
# Lanes stay inside the repository when no faster local root is selected.
_FALLBACK_PARENT = ('.tofu', 'worktrees')
_BRIDGED_DEPENDENCIES = ('node_modules', '.venv')


CHECKPOINT_TRAILER = 'Tofu-Lane-Checkpoint:'


class LaneError(RuntimeError):
    """A lane operation was refused or failed; the message says what to do."""


class BoundWorktreeError(LaneError):
    """A bound platform Worker cannot write a lane; it works in its bound worktree."""

    def __init__(self, checkout: Path):
        super().__init__(f'this session is bound to an isolated worktree at {checkout}; '
                         'work there and save with integration_checkpoint')
        self.checkout = checkout


class StaleCheckoutError(LaneError):
    """The working tree reproduces a state its lane has already left."""

    def __init__(self, commit: str, branch: str):
        self.commit = commit
        super().__init__(
            f'the working tree reproduces the tree of {commit[:12]}, a state '
            f'lane {branch} has already left; restore the checkout to HEAD or '
            f'commit the intended revert explicitly')


@dataclasses.dataclass(frozen=True)
class Repository:
    top: Path
    common: Path


@dataclasses.dataclass(frozen=True)
class Checkout:
    path: Path
    head: str
    branch: str


def _git(cwd, *args: str, env: dict | None = None, check: bool = True,
         input: str | None = None, excludes_file: str = '') -> subprocess.CompletedProcess:
    from lib.tools.process_environment import inherited_child_environment
    environment = {key: value for key, value in inherited_child_environment().items()
                   if not key.startswith('GIT_')
                   or key.startswith(('GIT_AUTHOR_', 'GIT_COMMITTER_'))}
    environment.update(LC_ALL='C', GIT_OPTIONAL_LOCKS='0')
    environment.update(env or {})
    excludes = ['-c', 'core.excludesFile=' + excludes_file] if excludes_file else []
    result = subprocess.run(['git', '-c', 'core.hooksPath=/dev/null', *excludes, *args],
                            cwd=str(cwd), env=environment, capture_output=True, text=True,
                            input=input)
    if check and result.returncode:
        raise LaneError(f'git {args[0]} failed: {result.stderr.strip()[:600]}')
    return result


def _checkpoint_message(branch: str, message: str) -> str:
    subject = message or f'Lane checkpoint: {branch}'
    return f'{subject}\n\n{CHECKPOINT_TRAILER} {branch}'


def is_checkpoint_commit(cwd, revision: str) -> bool:
    """Whether REVISION is a lane checkpoint this module created.

    The trailer identifies new checkpoints; the older message prefixes keep
    checkpoints written before the trailer recognizable.
    """
    result = _git(cwd, 'log', '-1', '--format=%B', revision, check=False)
    if result.returncode:
        return False
    body = result.stdout.strip()
    if CHECKPOINT_TRAILER in body:
        return True
    subject = body.splitlines()[0] if body else ''
    return subject.startswith(('Lane submission:', 'Lane checkpoint:'))


def _reflog_trees(cwd, ref: str) -> dict[str, str]:
    """Tree hash -> newest commit that pointed at it in REF's reflog."""
    result = _git(cwd, 'reflog', 'show', '--format=%H %T', ref, check=False)
    if result.returncode:
        return {}
    trees: dict[str, str] = {}
    for line in result.stdout.splitlines():
        commit, _, tree = line.partition(' ')
        if commit and tree:
            trees.setdefault(tree, commit)
    return trees


def replayed_tree(cwd, ref: str, tree: str) -> str | None:
    """The commit whose tree TREE reproduces, when REF's reflog has had it.

    A reflog is the authoritative record of states a ref has legitimately
    occupied. Reproducing one of them is a stale checkout or a revert, not new
    work: publishing it would delete the commits that moved the ref past that
    state. An explicit commit remains the owner's way to revert.
    """
    return _reflog_trees(cwd, ref).get(tree)


def _replayed_checkpoint(cwd, branch: str, tree: str) -> str | None:
    """The prior state TREE reproduces in this lane's branch or checkout."""
    return (replayed_tree(cwd, f'refs/heads/{branch}', tree)
            or replayed_tree(cwd, 'HEAD', tree))


def repository(path) -> Repository:
    """The repository containing PATH, named by its main checkout and Git directory."""
    start = Path(path).expanduser().resolve()
    identity = _git(start, 'rev-parse', '--path-format=absolute', '--show-toplevel',
                    '--git-dir', '--git-common-dir', check=False)
    fields = identity.stdout.splitlines()
    if identity.returncode == 0 and len(fields) == 3:
        top, git_dir, common = map(Path, fields)
        if git_dir == common:
            return Repository(top, common)
    common = _git(start, 'rev-parse', '--path-format=absolute', '--git-common-dir').stdout.strip()
    lines = _git(start, 'worktree', 'list', '--porcelain').stdout.splitlines()
    if not lines or not lines[0].startswith('worktree ') or 'bare' in lines[1:3]:
        raise LaneError(f'{start} belongs to a repository without a main checkout')
    return Repository(Path(lines[0][len('worktree '):]), Path(common).resolve())


def _checkout_identity(path) -> tuple[Path, Path] | None:
    """PATH's checkout root and Git common directory; None outside a checkout."""
    if not Path(path).is_dir():
        return None
    found = _git(path, 'rev-parse', '--path-format=absolute', '--show-toplevel',
                 '--git-common-dir', check=False)
    lines = found.stdout.splitlines()
    if found.returncode or len(lines) != 2:
        return None
    return Path(lines[0]), Path(lines[1]).resolve()


def bound_task_checkout(cwd, environ) -> Path | None:
    """The isolated task checkout of CWD's repository a platform Worker is bound to.

    A Worker's commands start in that checkout, and its command environment
    activates the checkout's virtualenv (``VIRTUAL_ENV``), which survives a
    ``cd`` to the shared checkout. Only the input ref Tofu records for the
    checkout identifies it; a task-shaped path alone does not.
    """
    here = _checkout_identity(cwd)
    if here is None:
        return None
    candidates = [here]
    if environ.get('VIRTUAL_ENV'):
        activated = _checkout_identity(Path(environ['VIRTUAL_ENV']).parent)
        if activated is not None and activated[1] == here[1]:
            candidates.append(activated)
    for top, _common in candidates:
        owner = top.parent.name
        if re.fullmatch(r'u\d+', owner) and _git(
                top, 'rev-parse', '--verify', '--quiet',
                f'{TASK_INPUT_REF_PREFIX}{owner}/{top.name}', check=False).returncode == 0:
            return top
    return None


def _repository_key(repo: Repository) -> str:
    return hashlib.sha256(str(repo.common).encode('utf-8')).hexdigest()[:12]


def local_root(repo: Repository) -> Path | None:
    """REPO's private directory on fast local storage, when placement selects one."""
    from serverctl_pkg.local_placement import PURPOSE_LANES, choose_local_root
    placement = choose_local_root(repo.top, PURPOSE_LANES)
    return Path(placement.root) / _repository_key(repo) if placement.selected else None


def lane_root(repo: Repository) -> Path:
    """Where new lanes of REPO go: a private fast local root, else inside the repository."""
    root = local_root(repo) or repo.top.joinpath(*_FALLBACK_PARENT)
    root.mkdir(parents=True, exist_ok=True)
    return root


def _lane_parents(repo: Repository) -> list[Path]:
    """Every directory this module may have put lanes of REPO in, whatever placement chose."""
    from serverctl_pkg.local_placement import PURPOSE_LANES, candidate_roots
    key = _repository_key(repo)
    parents = [repo.top.joinpath(*_FALLBACK_PARENT),
               *(root / key for root in candidate_roots(PURPOSE_LANES))]
    return list(dict.fromkeys(Path(os.path.realpath(parent)) for parent in parents))


def is_lane(repo: Repository, path) -> bool:
    """Whether PATH is the root of a checkout in one of REPO's lane directories."""
    return Path(os.path.realpath(path)).parent in _lane_parents(repo)


def checkouts(repo: Repository) -> list[Checkout]:
    found, path, head, branch = [], None, '', ''
    for line in _git(repo.top, 'worktree', 'list', '--porcelain').stdout.splitlines() + ['']:
        if line.startswith('worktree '):
            path = Path(line[len('worktree '):])
        elif line.startswith('HEAD '):
            head = line[len('HEAD '):]
        elif line.startswith('branch '):
            branch = line[len('branch refs/heads/'):]
        elif not line and path is not None:
            found.append(Checkout(path, head, branch))
            path, head, branch = None, '', ''
    return found


def _trunk(repo: Repository) -> str:
    ref = _git(repo.top, 'symbolic-ref', '-q', 'HEAD', check=False).stdout.strip()
    if not ref.startswith('refs/heads/'):
        raise LaneError(f'the main checkout {repo.top} has no branch checked out')
    return ref


def move_checkout(old: Path, new: Path) -> bool:
    """Rename a linked worktree. The rename is atomic, so it is also the claim.

    Returns False when the worktree's registration is gone; the renamed
    directory is then discarded, since Git no longer knows it.
    """
    marker = (old / '.git').read_text(encoding='utf-8').strip()
    if not marker.startswith('gitdir:'):
        raise LaneError(f'{old} is not a linked worktree')
    admin = Path(marker[len('gitdir:'):].strip())
    if not admin.is_absolute():
        _git(old, 'worktree', 'move', str(old), str(new))
        return True
    os.rename(old, new)
    if not admin.is_dir():
        shutil.rmtree(new, ignore_errors=True)
        return False
    (admin / 'gitdir').write_text(f'{new}/.git\n', encoding='utf-8')
    return True


def _take_spare(root: Path, target: Path) -> bool:
    for spare in sorted(root.glob(f'{_SPARE_PREFIX}*')):
        try:
            moved = move_checkout(spare, target)
        except (FileNotFoundError, NotADirectoryError):
            continue  # another lane claimed it first
        if moved and _git(target, 'rev-parse', '--git-dir', check=False).returncode == 0:
            return True
        shutil.rmtree(target, ignore_errors=True)
    return False


def _free_path(root: Path, branch: str) -> Path:
    slug = re.sub(r'[^A-Za-z0-9._-]+', '-', branch).strip('-.') or 'lane'
    candidate, number = root / slug, 1
    while os.path.lexists(candidate):
        if candidate.is_symlink() and not candidate.exists():
            # A dangling alias is residue, not a checkout: it must not force
            # the next lane onto a suffixed path that no binding expects.
            try:
                candidate.unlink()
            except OSError:
                pass
            else:
                return candidate
        number += 1
        candidate = root / f'{slug}-{number}'
    return candidate


def _bridge(repo: Repository, checkout: Path) -> None:
    """Link the main checkout's installed dependencies, which are never versioned.

    A link is created only where the repository ignores it as a file: a
    directory-only pattern (``node_modules/``) does not cover a symlink, and an
    unignored link would show as untracked work and could be committed.
    """
    for name in _BRIDGED_DEPENDENCIES:
        source, target = repo.top / name, checkout / name
        if (source.exists() and not os.path.lexists(target)
                and _git(checkout, 'check-ignore', '-q', '--no-index', name,
                         check=False).returncode == 0):
            os.symlink(source, target)


def _branch_tip(repo: Repository, branch: str) -> str:
    return _git(repo.top, 'rev-parse', '--verify', '--quiet', f'refs/heads/{branch}',
                check=False).stdout.strip()


def create_lane(path, branch: str, base: str | None = None,
                repo: Repository | None = None) -> tuple[Path, bool]:
    """Create BRANCH from BASE (default: the main checkout's branch) in a new lane.

    Returns the lane's checkout and whether a spare checkout was recycled.
    """
    repo = repo or repository(path)
    _git(repo.top, 'check-ref-format', '--branch', branch)
    if _branch_tip(repo, branch):
        raise LaneError(f'branch {branch} already exists; continue it with '
                        f'`python3 scripts/lane.py restore {branch}` or choose another name')
    start = _git(repo.top, 'rev-parse', '--verify', f'{base or _trunk(repo)}^{{commit}}').stdout.strip()
    root = lane_root(repo)
    target = _free_path(root, branch)
    recycled = _take_spare(root, target)
    if recycled:
        _git(target, 'checkout', '-q', '-B', branch, start)
    else:
        _git(repo.top, 'worktree', 'add', '-q', '-b', branch, str(target), start)
    _bridge(repo, target)
    return target, recycled


def restore_lane(path, branch: str) -> tuple[Path, str]:
    """Give BRANCH a checkout again, reapplying its saved uncommitted work.

    A branch removed after landing can still be recovered from its WIP ref: the
    ref's parent becomes the branch and the saved tree is reapplied. This keeps
    a retired merged lane's leftover work discoverable with ``lane.py list``.
    """
    repo = repository(path)
    for item in checkouts(repo):
        if item.branch == branch:
            return item.path, 'its checkout already exists'
    wip = _git(repo.top, 'rev-parse', '--verify', '--quiet', WIP_REF_PREFIX + branch,
               check=False).stdout.strip()
    tip = _branch_tip(repo, branch)
    recovered = False
    if not tip:
        if not wip:
            raise LaneError(f'branch {branch} does not exist')
        parent = _git(repo.top, 'rev-parse', '-q', '--verify', f'{wip}^', check=False).stdout.strip()
        if not parent:
            raise LaneError(f'saved work {wip[:12]} for {branch} has no parent commit')
        _git(repo.top, 'branch', '--quiet', branch, parent)
        tip, recovered = parent, True
    root = lane_root(repo)
    target = _free_path(root, branch)
    if _take_spare(root, target):
        _git(target, 'checkout', '-q', branch)
    else:
        _git(repo.top, 'worktree', 'add', '-q', str(target), branch)
    _bridge(repo, target)
    if not wip:
        return target, ('recovered the branch from its saved work; no working tree was saved'
                        if recovered else 'restored; no uncommitted work was saved')
    if _git(repo.top, 'rev-parse', f'{wip}^').stdout.strip() != tip:
        return target, (f'restored; the saved uncommitted work ({wip[:12]}) predates the '
                        f'branch tip, inspect it with `git show {wip[:12]}`')
    replayed = _replayed_checkpoint(
        target, branch, _git(repo.top, 'rev-parse', f'{wip}^{{tree}}').stdout.strip())
    if replayed is not None:
        return target, (f'restored; the saved work ({wip[:12]}) reproduces the tree of '
                        f'{replayed[:12]}, a state this lane already left, so it was not applied')
    _git(target, 'read-tree', '-m', '-u', 'HEAD', wip)
    _git(target, 'reset', '-q')
    return target, ('recovered the branch and its saved uncommitted work'
                    if recovered else 'restored with its saved uncommitted work')


def capture_working_tree(checkout) -> tuple[str, str]:
    """Capture HEAD and current bytes through a private index; move no caller state.

    The same immutable capture serves saved lanes and verification. Staged,
    unstaged and nonignored untracked files are included, except what a
    Tofu-managed repository's content policy never versions, which is left
    unread; the caller's index, branch and working files are never rewritten.
    """
    from lib.project_mod.managed_repository import excludes_file, unversioned_paths
    checkout = Path(checkout)
    head = _git(checkout, 'rev-parse', 'HEAD').stdout.strip()
    index = Path(_git(checkout, 'rev-parse', '--path-format=absolute', '--git-path',
                      'index').stdout.strip())
    with tempfile.TemporaryDirectory(prefix='lane-wip-') as directory:
        private = Path(directory) / 'index'
        if index.exists():
            # The copy keeps the index's mtime, which Git's racy-entry check reads.
            shutil.copy2(index, private)
        environment = {'GIT_INDEX_FILE': str(private)}
        entries = _git(checkout, 'ls-files', '-v', '-z', env=environment).stdout.split('\0')
        flagged = [entry[2:] for entry in entries if entry and
                   (entry[0].islower() or entry[0] == 'S')]
        if flagged:
            for flag in ('--no-assume-unchanged', '--no-skip-worktree'):
                _git(checkout, 'update-index', flag, '-z', '--stdin',
                     env=environment, input='\0'.join(flagged) + '\0')
        unversioned = unversioned_paths(
            checkout, lambda args: _git(checkout, *args, env=environment).stdout)
        with excludes_file(unversioned) as excludes:
            _git(checkout, 'add', '-A', env=environment, excludes_file=excludes)
        tree = _git(checkout, 'write-tree', env=environment).stdout.strip()
    return head, tree


def save_wip(checkout, *, capture=None) -> str | None:
    """Save a lane's current bytes at its WIP ref without moving its branch."""
    checkout = Path(checkout)
    branch = _git(checkout, 'symbolic-ref', '-q', '--short', 'HEAD', check=False).stdout.strip()
    if not branch:
        return None
    head, tree = (capture or capture_working_tree)(checkout)
    ref = WIP_REF_PREFIX + branch
    if tree == _git(checkout, 'rev-parse', 'HEAD^{tree}').stdout.strip():
        _git(checkout, 'update-ref', '-d', ref, check=False)
        return None
    replayed = _replayed_checkpoint(checkout, branch, tree)
    if replayed is not None:
        raise StaleCheckoutError(replayed, branch)
    existing = _git(checkout, 'rev-parse', '--verify', '--quiet', ref,
                    check=False).stdout.strip()
    if existing:
        existing_parent = _git(checkout, 'rev-parse', '--verify', '--quiet', f'{existing}^',
                               check=False).stdout.strip()
        existing_tree = _git(checkout, 'rev-parse', '--verify', '--quiet', f'{existing}^{{tree}}',
                             check=False).stdout.strip()
        if existing_parent == head and existing_tree == tree:
            return existing
    commit = _git(checkout, 'commit-tree', tree, '-p', head,
                  '-m', f'Uncommitted work of lane {branch}').stdout.strip()
    _git(checkout, 'update-ref', ref, commit)
    return commit


def _in_progress(checkout: Path) -> list[str]:
    """Git operations this checkout must finish before a checkpoint or sync."""
    from lib.project_mod.checkout_landing import operations_in_progress
    return operations_in_progress(Path(checkout))


def _unmerged(checkout: Path) -> bool:
    return bool(_git(checkout, 'ls-files', '-u', '-z', check=False).stdout)


def commit_checkpoint(checkout, *, capture=None, message: str = '') -> str | None:
    """Commit CHECKOUT's current bytes to its branch without touching the files.

    A lane's working tree is its work. Saving it only at the WIP ref left that
    work invisible to ``git_land`` and to the merge queue, which land branch
    commits. This moves the branch to a checkpoint commit instead, aligns the
    index, and drops the now-redundant WIP ref. Returns the branch tip, or None
    for a detached checkout.
    """
    checkout = Path(checkout)
    branch = _git(checkout, 'symbolic-ref', '-q', '--short', 'HEAD', check=False).stdout.strip()
    if not branch:
        return None
    busy = _in_progress(checkout)
    if busy:
        raise LaneError(f'the lane has an operation in progress ({', '.join(busy)})')
    if _unmerged(checkout):
        raise LaneError('the lane has unresolved merge conflicts')
    head, tree = (capture or capture_working_tree)(checkout)
    ref = WIP_REF_PREFIX + branch
    if tree == _git(checkout, 'rev-parse', 'HEAD^{tree}').stdout.strip():
        _git(checkout, 'update-ref', '-d', ref, check=False)
        return head
    replayed = _replayed_checkpoint(checkout, branch, tree)
    if replayed is not None:
        raise StaleCheckoutError(replayed, branch)
    commit = _git(checkout, 'commit-tree', tree, '-p', head,
                  '-m', _checkpoint_message(branch, message)).stdout.strip()
    _git(checkout, 'update-ref', f'refs/heads/{branch}', commit, head)
    # HEAD moved to the exact tree already on disk; the index follows without
    # rewriting any working file.
    _git(checkout, 'read-tree', 'HEAD')
    _git(checkout, 'update-ref', '-d', ref, check=False)
    return commit


def sync_lane_with_trunk(checkout) -> dict:
    """Merge the main checkout's current branch into this lane's branch.

    The caller has already checkpointed the lane, so the merge starts from a
    clean tree. A clean merge advances the lane; a conflict aborts the merge and
    leaves the checkpoint exactly as it was, reporting the paths the owner must
    resolve. Never touches the shared checkout.
    """
    checkout = Path(checkout)
    repo = repository(checkout)
    if not is_lane(repo, checkout):
        return {'status': 'not-a-lane'}
    branch = _git(checkout, 'symbolic-ref', '-q', '--short', 'HEAD', check=False).stdout.strip()
    if not branch:
        return {'status': 'detached'}
    busy = _in_progress(checkout)
    if busy:
        return {'status': 'busy', 'detail': 'operation in progress: ' + ', '.join(busy)}
    if _unmerged(checkout):
        return {'status': 'busy', 'detail': 'unresolved merge conflicts'}
    head = _git(checkout, 'rev-parse', 'HEAD').stdout.strip()
    trunk_tip = _git(repo.top, 'rev-parse', _trunk(repo)).stdout.strip()
    if _git(checkout, 'merge-base', '--is-ancestor', trunk_tip, head,
            check=False).returncode == 0:
        return {'status': 'up-to-date', 'tip': head}
    merged = _git(checkout, 'merge', '-q', '--no-edit', trunk_tip, check=False)
    if merged.returncode == 0:
        return {'status': 'merged', 'tip': _git(checkout, 'rev-parse', 'HEAD').stdout.strip()}
    unmerged = _git(checkout, 'ls-files', '-u', '-z', check=False)
    paths = sorted({entry.split('\t', 1)[1] for entry in unmerged.stdout.split('\0') if '\t' in entry})
    detail = (merged.stderr or merged.stdout).strip()[:400]
    _git(checkout, 'merge', '--abort', check=False)
    return {'status': 'conflict', 'tip': head, 'paths': paths, 'detail': detail}


def drop_wip(repo: Repository, branch: str) -> None:
    _git(repo.top, 'update-ref', '-d', WIP_REF_PREFIX + branch, check=False)


def _retire_binding(repo: Repository, checkout: Path, release: bool,
                    excluding: str) -> bool:
    """Whether a conversation binding blocks retirement; release it when asked."""
    try:
        from lib.project_mod.workspace_binding import bound_roots, clear_path_bindings
        if release:
            clear_path_bindings(repo.top, checkout)
            return False
        return Path(os.path.realpath(checkout)) in bound_roots(repo.top, excluding=excluding)
    except Exception:  # binding records are advice; never block a clean retirement
        return False


def retire_lane(repo: Repository, checkout: Path, tip: str, *,
                release_bindings: bool = False, excluding_conversation: str = '') -> str:
    """Turn a landed lane's clean checkout into a spare at TIP.

    Returns ``spare``, ``removed`` (no room is left for a spare above the
    placement reserve) or ``kept`` (uncommitted or untracked work stays with its
    owner, as ``git worktree remove`` would keep it). A checkout a conversation
    is bound to is kept unless RELEASE_BINDINGS is true; releasing clears those
    records before the checkout moves, so no record outlives its root.
    """
    from serverctl_pkg.local_placement import has_free_space
    status = _git(checkout, 'status', '--porcelain', '--untracked-files=normal', check=False)
    if status.returncode or status.stdout.strip():
        return 'kept'
    if _retire_binding(repo, checkout, release_bindings, excluding_conversation):
        return 'kept'
    root = Path(os.path.realpath(lane_root(repo)))
    # Only the directory new lanes come from can reuse a spare; a lane placed
    # elsewhere (an earlier placement, the in-repository fallback) is removed.
    if (Path(os.path.realpath(checkout)).parent == root and has_free_space(root)
            and not any(root.glob(f'{_SPARE_PREFIX}*'))):
        _git(checkout, 'checkout', '-q', '--detach', tip)
        move_checkout(checkout, root / f'{_SPARE_PREFIX}{uuid.uuid4().hex[:12]}')
        return 'spare'
    _git(repo.top, 'worktree', 'remove', str(checkout))
    return 'removed'


def remove_lane(path, branch: str) -> tuple[Path, str]:
    """Delete BRANCH and retire its lane's checkout, when the lane holds no work.

    No work: the branch has no commit the main checkout's branch lacks, no saved
    work exists at its WIP ref, and the checkout has no uncommitted or untracked
    file. Anything else, or a branch that is not checked out in a lane, is
    refused before a change. Returns the checkout and ``retire_lane``'s outcome.
    """
    repo = repository(path)
    trunk = _trunk(repo)
    tip = _branch_tip(repo, branch)
    if not tip:
        raise LaneError(f'branch {branch} does not exist')
    checkout = next((item.path for item in checkouts(repo) if item.branch == branch), None)
    if checkout is None:
        raise LaneError(f'branch {branch} has no lane checkout; give it one with '
                        f'`python3 scripts/lane.py restore {branch}` first')
    if not is_lane(repo, checkout):
        raise LaneError(f'branch {branch} is checked out in {checkout}, which is not a lane')
    ahead = int(_git(repo.top, 'rev-list', '--count', f'{trunk}..{tip}').stdout)
    if ahead:
        raise LaneError(f'lane {branch} has {ahead} commit{"s" if ahead > 1 else ""} '
                        f'{trunk.removeprefix("refs/heads/")} does not contain; land it with '
                        f'`python3 scripts/git_land.py {branch}`')
    saved = _git(repo.top, 'rev-parse', '--verify', '--quiet', WIP_REF_PREFIX + branch,
                 check=False).stdout.strip()
    if saved:
        raise LaneError(f'lane {branch} has saved uncommitted work at {WIP_REF_PREFIX}{branch}; '
                        f'inspect it with `git show {saved[:12]}`')
    outcome = retire_lane(repo, checkout, tip, release_bindings=True)
    if outcome == 'kept':
        raise LaneError(f'lane {branch} has uncommitted or untracked files in {checkout}')
    _git(repo.top, 'branch', '-q', '-d', branch)
    return checkout, outcome


def _content_contained(repo: Repository, trunk: str, branch: str) -> bool:
    """Whether merging BRANCH into TRUNK changes no tracked content at all.

    A lane that synced trunk into itself has a merge commit, so patch identity
    alone cannot prove it empty. The merged tree is the exact answer: equal to
    trunk's tree means there is nothing left to land (including a resolution
    that added no content trunk lacks). A conflicting or failed merge is never
    proof; the lane is kept.
    """
    merged = _git(repo.top, 'merge-tree', '--write-tree', trunk, branch, check=False)
    if merged.returncode != 0:
        return False
    tree = merged.stdout.splitlines()[0].strip() if merged.stdout else ''
    trunk_tree = _git(repo.top, 'rev-parse', f'{trunk}^{{tree}}', check=False).stdout.strip()
    return bool(tree) and tree == trunk_tree


def branch_integrated(repo: Repository, trunk: str, branch: str) -> bool:
    """Whether BRANCH adds no tracked content to TRUNK."""
    return _content_contained(repo, trunk, branch)


def _branch_contained(repo: Repository, trunk: str, branch: str) -> tuple[bool, int]:
    """Whether BRANCH's commits are all in TRUNK, by ancestry or patch identity."""
    tip = _branch_tip(repo, branch)
    if not tip:
        return False, 0
    if _git(repo.top, 'merge-base', '--is-ancestor', tip, trunk,
            check=False).returncode == 0:
        return True, 0
    ahead_total = int(_git(repo.top, 'rev-list', '--count', f'{trunk}..{branch}',
                           check=False).stdout or 0)
    merges = int(_git(repo.top, 'rev-list', '--count', '--merges', f'{trunk}..{branch}',
                      check=False).stdout or 0)
    if merges:
        contained = _content_contained(repo, trunk, branch)
        return contained, 0 if contained else ahead_total
    cherry = _git(repo.top, 'cherry', trunk, branch, check=False)
    if cherry.returncode:
        return False, 1
    ahead = sum(1 for line in cherry.stdout.splitlines() if line.startswith('+'))
    return ahead == 0, ahead


def _wip_contained(repo: Repository, trunk: str, wip: str) -> bool:
    """Whether WIP's patch is empty or already present on TRUNK."""
    if not wip:
        return True
    if _git(repo.top, 'diff', '--quiet', f'{wip}^', wip, check=False).returncode == 0:
        return True
    cherry = _git(repo.top, 'cherry', trunk, wip, check=False)
    if cherry.returncode:
        return False
    return not any(line.startswith('+') for line in cherry.stdout.splitlines())


@contextlib.contextmanager
def _cleanup_lock(repo: Repository):
    """One sweep at a time; a concurrent sweep returns ``busy`` and changes nothing."""
    try:
        handle = open(repo.common / 'tofu-lanes-cleanup.lock', 'a+')
    except OSError:
        yield False
        return
    try:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            yield False
            return
        try:
            yield True
        finally:
            fcntl.flock(handle, fcntl.LOCK_UN)
    finally:
        handle.close()


def cleanup_merged_lanes(path, *, repo: Repository | None = None, dry_run: bool = False,
                         force: bool = False, active_conversation: str = '',
                         skip_branches: set[str] | frozenset[str] = frozenset(),
                         save_dirty: bool = True) -> dict:
    """Retire merged lanes; preserve, surface and report every unmerged byte.

    A merged branch's clean checkout becomes a spare and its branch is deleted.
    Uncommitted bytes are captured at the WIP ref first: a patch already on
    trunk is dropped, otherwise the checkout is still recycled but the branch
    and WIP ref remain for ``restore_lane``. A branch with unlanded commits
    keeps its checkout and is reported. WIP-only refs are swept too.
    """
    repo = repo or repository(path)
    trunk = _trunk(repo)
    result: dict = {'dryRun': dry_run, 'busy': False, 'force': force,
                    'cleaned': [], 'saved': [], 'kept': []}
    with _cleanup_lock(repo) as locked:
        if not locked:
            result['busy'] = True
            return result
        active = set()
        if not force:
            try:
                from lib.project_mod.workspace_binding import bound_roots
                active = bound_roots(repo.top, excluding=active_conversation)
            except Exception:
                active = set()
        seen: set[str] = set()
        cwd = Path(os.path.realpath(Path.cwd()))
        for item in checkouts(repo):
            if not is_lane(repo, item.path) or not item.branch:
                continue
            branch = item.branch
            seen.add(branch)
            checkout = Path(os.path.realpath(item.path))
            if cwd == checkout or cwd.is_relative_to(checkout):
                result['kept'].append({'branch': branch, 'checkout': str(item.path),
                                       'reason': 'current-checkout'})
                continue
            if branch in skip_branches:
                result['kept'].append({'branch': branch, 'checkout': str(item.path),
                                       'reason': 'requested'})
                continue
            if Path(item.path).resolve() in active:
                result['kept'].append({'branch': branch, 'checkout': str(item.path),
                                       'reason': 'active-binding'})
                continue
            merged, ahead = _branch_contained(repo, trunk, branch)
            if not merged:
                result['kept'].append({'branch': branch, 'checkout': str(item.path),
                                       'reason': 'unmerged-commits', 'ahead': ahead})
                continue
            wip_ref = WIP_REF_PREFIX + branch
            wip = _git(repo.top, 'rev-parse', '--verify', '--quiet', wip_ref,
                       check=False).stdout.strip()
            status = _git(item.path, 'status', '--porcelain', '--untracked-files=normal',
                          check=False)
            if status.returncode:
                result['kept'].append({'branch': branch, 'checkout': str(item.path),
                                       'reason': 'status-failed',
                                       'detail': status.stderr.strip()[:300]})
                continue
            dirty = bool(status.stdout.strip())
            if dry_run:
                if dirty:
                    result['saved'].append({'branch': branch, 'checkout': str(item.path),
                                            'wip': (wip or '')[:12], 'kept': True,
                                            'reason': 'unmerged-working-tree',
                                            'outcome': 'would-save'})
                elif bool(wip) and not _wip_contained(repo, trunk, wip):
                    result['saved'].append({'branch': branch, 'checkout': str(item.path),
                                            'wip': wip[:12], 'outcome': 'would-save'})
                else:
                    result['cleaned'].append({'branch': branch, 'checkout': str(item.path),
                                              'outcome': 'would-clean'})
                continue
            saved_wip = ''
            if dirty:
                if not force and not save_dirty:
                    # Hot landing sweep skips re-capturing unrelated dirty lanes
                    # whose checkouts remain kept anyway; `lane.py cleanup` and
                    # `lane.py new` capture their WIP refs explicitly.
                    result['kept'].append({
                        'branch': branch, 'checkout': str(item.path),
                        'reason': 'unmerged-working-tree'})
                    continue
                try:
                    saved_wip = save_wip(item.path) or ''
                except (LaneError, OSError) as error:
                    result['kept'].append({'branch': branch, 'checkout': str(item.path),
                                           'reason': 'save-failed',
                                           'detail': str(error)[:300]})
                    continue
                if not force:
                    # Uncommitted bytes are unmerged work, not stale residue: save
                    # them and leave the checkout for its writer. `--force` is the
                    # explicit decision to recycle it after the save.
                    result['saved'].append({
                        'branch': branch, 'checkout': str(item.path),
                        'wip': saved_wip[:12], 'kept': True,
                        'reason': 'unmerged-working-tree', 'outcome': 'saved'})
                    continue
                wip_unmerged = bool(saved_wip) and not _wip_contained(repo, trunk, saved_wip)
                tip = _branch_tip(repo, branch)
                _git(item.path, 'reset', '--hard', tip)
                _git(item.path, 'clean', '-fd')
            else:
                wip_unmerged = bool(wip) and not _wip_contained(repo, trunk, wip)
            tip = _branch_tip(repo, branch)
            ancestor = _git(repo.top, 'merge-base', '--is-ancestor', tip, trunk,
                            check=False).returncode == 0
            outcome = retire_lane(repo, item.path, tip, release_bindings=force,
                                  excluding_conversation=active_conversation)
            if outcome == 'kept':
                result['kept'].append({'branch': branch, 'checkout': str(item.path),
                                       'reason': 'retire-kept'})
                continue
            try:
                from lib.project_mod.workspace_binding import clear_path_bindings
                clear_path_bindings(repo.top, item.path)
            except Exception:  # binding cleanup is advice; the checkout is already retired
                pass
            if wip_unmerged:
                result['saved'].append({
                    'branch': branch, 'checkout': str(item.path),
                    'wip': (saved_wip or wip)[:12], 'outcome': outcome,
                    'reason': 'unmerged-working-tree' if saved_wip else 'unmerged-wip'})
                continue
            deleted = _git(repo.top, 'branch', '-q', '-D' if not ancestor else '-d',
                           branch, check=False)
            if deleted.returncode:
                result['kept'].append({'branch': branch, 'checkout': str(item.path),
                                       'reason': 'branch-delete-failed',
                                       'detail': deleted.stderr.strip()[:300]})
                continue
            if wip or saved_wip:
                drop_wip(repo, branch)
            result['cleaned'].append({'branch': branch, 'checkout': str(item.path),
                                      'outcome': outcome})
        for ref in _git(repo.top, 'for-each-ref', '--format=%(refname)',
                        WIP_REF_PREFIX, check=False).stdout.splitlines():
            branch = ref[len(WIP_REF_PREFIX):]
            if not branch or branch in seen or branch in skip_branches:
                continue
            wip = _git(repo.top, 'rev-parse', '--verify', '--quiet', ref,
                       check=False).stdout.strip()
            if not wip:
                continue
            tip = _branch_tip(repo, branch)
            if tip:
                merged, ahead = _branch_contained(repo, trunk, branch)
                if not merged:
                    result['kept'].append({'branch': branch, 'checkout': '',
                                           'reason': 'unmerged-commits', 'ahead': ahead,
                                           'wip': wip[:12]})
                    continue
            contained = _wip_contained(repo, trunk, wip)
            if dry_run:
                result['cleaned' if contained else 'saved'].append(
                    {'branch': branch, 'checkout': '', 'wip': wip[:12],
                     'outcome': 'would-drop-wip' if contained else 'would-save'})
                continue
            if contained:
                drop_wip(repo, branch)
                result['cleaned'].append({'branch': branch, 'checkout': '',
                                          'outcome': 'wip-dropped'})
            else:
                result['saved'].append({'branch': branch, 'checkout': '',
                                        'wip': wip[:12], 'reason': 'unmerged-wip'})
    return result


def save_task_lanes(task: dict, *, capture=None) -> list[dict]:
    """Checkpoint every lane this task wrote in, then merge trunk forward.

    The checkpoint commit is the durable state `git_land` and the merge queue
    read; the WIP ref remains the fallback when a branch cannot move. The
    forward merge keeps the lane near trunk so its eventual landing is small.
    A conflict leaves the checkpoint untouched and is reported to the task.
    """
    saved = []
    for path in list(task.get('_radarCheckouts') or ()):
        try:
            repo = repository(path)
            if not is_lane(repo, path):
                continue
            entry = {'checkout': path}
            try:
                checkpoint = commit_checkpoint(
                    path, capture=capture,
                    message=f'Lane checkpoint: {str(task.get("id") or "")[:80]}'.strip())
                entry['checkpoint'] = checkpoint or ''
                entry['sync'] = sync_lane_with_trunk(path)
            except (LaneError, OSError) as error:
                # The WIP ref is the reconstructible fallback; never lose bytes.
                entry['wip'] = save_wip(path, capture=capture) or ''
                entry['error'] = str(error)[:300]
            saved.append(entry)
        except (LaneError, OSError) as error:
            saved.append({'checkout': path, 'error': str(error)[:300]})
    return saved


def list_lanes(path) -> list[dict]:
    """Every lane of the repository: branch, checkout, divergence from trunk, uncommitted files."""
    repo = repository(path)
    trunk = _trunk(repo)
    try:
        from lib.project_mod import merge_queue
        queued = merge_queue.states(repo.top)
    except Exception:
        queued = {}
    lanes = []
    for item in checkouts(repo):
        if not is_lane(repo, item.path) or not item.branch:
            continue
        counts = _git(repo.top, 'rev-list', '--left-right', '--count',
                      f'{trunk}...refs/heads/{item.branch}', check=False).stdout.split()
        dirty = _git(item.path, 'status', '--porcelain', '--untracked-files=normal',
                     check=False).stdout.splitlines()
        saved = _git(repo.top, 'rev-parse', '--verify', '--quiet', WIP_REF_PREFIX + item.branch,
                     check=False).stdout.strip()
        record = queued.get(item.branch)
        lanes.append({'branch': item.branch, 'checkout': str(item.path),
                      'behind': int(counts[0]) if len(counts) == 2 else None,
                      'ahead': int(counts[1]) if len(counts) == 2 else None,
                      'uncommitted': len(dirty), 'savedWork': saved[:12],
                      'landing': record.state if record is not None else ''})
    seen = {lane['branch'] for lane in lanes}
    for ref in _git(repo.top, 'for-each-ref', '--format=%(refname)',
                    WIP_REF_PREFIX, check=False).stdout.splitlines():
        branch = ref[len(WIP_REF_PREFIX):]
        if not branch or branch in seen:
            continue
        wip = _git(repo.top, 'rev-parse', '--verify', '--quiet', ref,
                   check=False).stdout.strip()
        if not wip:
            continue
        tip = _branch_tip(repo, branch)
        counts = (_git(repo.top, 'rev-list', '--left-right', '--count',
                       f'{trunk}...refs/heads/{branch}', check=False).stdout.split()
                  if tip else [])
        lanes.append({'branch': branch, 'checkout': '',
                      'behind': int(counts[0]) if len(counts) == 2 else None,
                      'ahead': int(counts[1]) if len(counts) == 2 else None,
                      'uncommitted': 0, 'savedWork': wip[:12]})
    return lanes


def spare_count(repo: Repository) -> int:
    return sum(1 for parent in _lane_parents(repo) if parent.is_dir()
               for _ in parent.glob(f'{_SPARE_PREFIX}*'))


def _lock_is_held(lock_path: Path) -> bool:
    """Whether a live process holds LOCK_PATH; a missing lock is not held."""
    try:
        handle = open(lock_path, 'r+')
    except FileNotFoundError:
        return False
    with handle:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return True
        return False


def _clear_abandoned_preparations(repo: Repository, root: Path) -> None:
    """Remove what a preparation that died left behind; a live one keeps its lock."""
    for entry in sorted(root.glob(f'{_PREPARING_PREFIX}*')):
        if entry.name.endswith('.lock'):
            if not (root / entry.name[:-len('.lock')]).exists() and not _lock_is_held(entry):
                entry.unlink(missing_ok=True)
            continue
        lock_path = root / f'{entry.name}.lock'
        if _lock_is_held(lock_path):
            continue
        _git(repo.top, 'worktree', 'remove', '--force', str(entry), check=False)
        shutil.rmtree(entry, ignore_errors=True)
        lock_path.unlink(missing_ok=True)


def _retire_unreachable_spares(repo: Repository, root: Path) -> None:
    """Remove spares new lanes can no longer take: retention, never work.

    Only ROOT, the directory new lanes come from, hands out spares, so a spare
    an earlier placement left in another lane directory is a clean landed
    checkout nothing will reuse. ``git worktree remove`` keeps one with changes.
    """
    current = Path(os.path.realpath(root))
    for parent in _lane_parents(repo):
        if not parent.is_dir():
            continue
        spares = sorted(parent.glob(f'{_SPARE_PREFIX}*'))
        if parent == current:
            # One warm checkout is all the next lane can take; extra retired
            # lanes are removed, never accumulated as registered worktrees.
            spares = spares[1:]
        for spare in spares:
            _git(repo.top, 'worktree', 'remove', str(spare), check=False)


def _preparation_in_progress(root: Path) -> bool:
    return any(_lock_is_held(lock) for lock in root.glob(f'{_PREPARING_PREFIX}*.lock'))


def prepare_spare(path) -> str:
    """Create the next lane's checkout as a spare at the main checkout's branch.

    Returns ``ready``, ``present`` (a spare already exists) or ``no-space``
    (the placement reserve would be crossed). The checkout is created under a
    ``.preparing-`` name and renamed to a spare only once complete, so
    ``create_lane`` never takes a partial checkout.
    """
    from serverctl_pkg.local_placement import has_free_space
    repo = repository(path)
    root = lane_root(repo)
    _clear_abandoned_preparations(repo, root)
    _retire_unreachable_spares(repo, root)
    if any(root.glob(f'{_SPARE_PREFIX}*')):
        return 'present'
    if not has_free_space(root):
        return 'no-space'
    name = uuid.uuid4().hex[:12]
    preparing, lock_path = root / f'{_PREPARING_PREFIX}{name}', root / f'{_PREPARING_PREFIX}{name}.lock'
    with open(lock_path, 'w') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            _git(repo.top, 'worktree', 'add', '-q', '--detach', str(preparing), _trunk(repo))
            move_checkout(preparing, root / f'{_SPARE_PREFIX}{name}')
        except BaseException:
            _git(repo.top, 'worktree', 'remove', '--force', str(preparing), check=False)
            shutil.rmtree(preparing, ignore_errors=True)
            raise
        finally:
            lock_path.unlink(missing_ok=True)
    return 'ready'


def ensure_next_spare(path, repo: Repository | None = None) -> bool:
    """Start preparing the next lane's checkout when none is ready or being prepared.

    Runs ``python -m lib.project_mod.lane_cli prepare-spare`` detached, so the
    caller returns at once and the next lane recycles instead of checking out
    the whole tree. The CLI owner is tracked in every checkout; the private
    ``scripts/lane.py`` wrapper is export-excluded and must not be a runtime
    dependency. Output goes to ``.preparation.log`` in the lane root.
    """
    repo = repo or repository(path)
    root = lane_root(repo)
    if any(root.glob(f'{_SPARE_PREFIX}*')) or _preparation_in_progress(root):
        return False
    with open(root / '.preparation.log', 'w', encoding='utf-8') as log:
        subprocess.Popen(
            [sys.executable, '-m', 'lib.project_mod.lane_cli', 'prepare-spare'],
            cwd=str(repo.top), stdin=subprocess.DEVNULL, stdout=log,
            stderr=subprocess.STDOUT, start_new_session=True)
    return True
