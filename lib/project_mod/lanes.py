"""Lanes: a branch plus a warm local checkout for one unit of work (pure-Rust Git engine)."""
from __future__ import annotations

import contextlib
import dataclasses
import fcntl
import hashlib
import os
import subprocess
import sys
import uuid
from pathlib import Path

from lib.project_mod import _rust_bridge

WIP_REF_PREFIX = 'refs/tofu/lanes/'
TASK_INPUT_REF_PREFIX = 'refs/tofu/inputs/'
_SPARE_PREFIX = '.spare-'
_PREPARING_PREFIX = '.preparing-'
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


def _env() -> dict[str, str]:
    from lib.tools.process_environment import inherited_child_environment
    return inherited_child_environment()


def _call_lanes(op: str, payload: dict):
    try:
        return _rust_bridge.call(op, {'env': _env(), **payload})
    except RuntimeError as error:
        msg = str(error)
        if msg.startswith('STALE_CHECKOUT:'):
            parts = msg.split(':', 2)
            if len(parts) == 3:
                raise StaleCheckoutError(parts[1], parts[2]) from error
        raise LaneError(msg) from error


def _git(cwd, *args: str, env: dict | None = None, check: bool = True,
         input: str | None = None, excludes_file: str = '') -> subprocess.CompletedProcess:
    environment = {k: v for k, v in _env().items()
                   if not k.startswith('GIT_') or k.startswith(('GIT_AUTHOR_', 'GIT_COMMITTER_'))}
    environment.update(LC_ALL='C', GIT_OPTIONAL_LOCKS='0', **(env or {}))
    excludes = ['-c', 'core.excludesFile=' + excludes_file] if excludes_file else []
    result = subprocess.run(['git', '-c', 'core.hooksPath=/dev/null', *excludes, *args],
                            cwd=str(cwd), env=environment, capture_output=True, text=True, input=input)
    if check and result.returncode:
        raise LaneError(f'git {args[0]} failed: {result.stderr.strip()[:600]}')
    return result


def is_checkpoint_commit(cwd, revision: str) -> bool:
    return bool(_call_lanes('w14e_lanes_is_checkpoint_commit', {'cwd': str(cwd), 'revision': revision}))


def replayed_tree(cwd, ref: str, tree: str) -> str | None:
    return _call_lanes('w14e_lanes_replayed_tree', {'cwd': str(cwd), 'ref': ref, 'tree': tree})


def repository(path) -> Repository:
    res = _call_lanes('w14e_lanes_repository', {'path': str(Path(path).expanduser())})
    return Repository(Path(res['top']), Path(res['common']))


def bound_task_checkout(cwd, environ) -> Path | None:
    found = _call_lanes('w14e_lanes_bound_task_checkout', {
        'cwd': str(cwd), 'virtual_env': environ.get('VIRTUAL_ENV') or None,
    })
    return Path(found) if found else None


def _repository_key(repo: Repository) -> str:
    return hashlib.sha256(str(repo.common).encode('utf-8')).hexdigest()[:12]


def local_root(repo: Repository) -> Path | None:
    from serverctl_pkg.local_placement import PURPOSE_LANES, choose_local_root
    placement = choose_local_root(repo.top, PURPOSE_LANES)
    return Path(placement.root) / _repository_key(repo) if placement.selected else None


def lane_root(repo: Repository) -> Path:
    root = local_root(repo) or repo.top.joinpath(*_FALLBACK_PARENT)
    root.mkdir(parents=True, exist_ok=True)
    return root


def _lane_parents(repo: Repository) -> list[Path]:
    from serverctl_pkg.local_placement import PURPOSE_LANES, candidate_roots
    key = _repository_key(repo)
    parents = [repo.top.joinpath(*_FALLBACK_PARENT), *(r / key for r in candidate_roots(PURPOSE_LANES))]
    return list(dict.fromkeys(Path(os.path.realpath(p)) for p in parents))


def is_lane(repo: Repository, path) -> bool:
    return Path(os.path.realpath(path)).parent in _lane_parents(repo)


def checkouts(repo: Repository) -> list[Checkout]:
    rows = _call_lanes('w14e_lanes_checkouts', {'top': str(repo.top)})
    return [Checkout(Path(row['path']), row['head'], row['branch']) for row in rows]


def _trunk(repo: Repository) -> str:
    ref = _git(repo.top, 'symbolic-ref', '-q', 'HEAD', check=False).stdout.strip()
    if not ref.startswith('refs/heads/'):
        raise LaneError(f'the main checkout {repo.top} has no branch checked out')
    return ref


def move_checkout(old: Path, new: Path) -> bool:
    res = _call_lanes('ln_move_checkout', {'old': str(old), 'new': str(new)})
    if res['status'] == 'need_git_move':
        _git(old, 'worktree', 'move', str(old), str(new))
        return True
    return res['status'] == 'moved'


def create_lane(path, branch: str, base: str | None = None,
                repo: Repository | None = None) -> tuple[Path, bool]:
    repo = repo or repository(path)
    res = _call_lanes('w14e_lanes_create', {
        'top': str(repo.top), 'branch': branch, 'base': base, 'lane_root': str(lane_root(repo)),
    })
    return Path(res['path']), bool(res['recycled'])


def restore_lane(path, branch: str) -> tuple[Path, str]:
    repo = repository(path)
    res = _call_lanes('w14e_lanes_restore', {
        'top': str(repo.top), 'branch': branch, 'lane_root': str(lane_root(repo)),
    })
    return Path(res['path']), str(res['outcome'])


def capture_working_tree(checkout) -> tuple[str, str]:
    res = _call_lanes('w14e_lanes_capture_working_tree', {'checkout': str(Path(checkout))})
    return str(res['head']), str(res['tree'])


def save_wip(checkout, *, capture=None) -> str | None:
    payload: dict = {'checkout': str(Path(checkout))}
    if capture is not None:
        head, tree = capture(Path(checkout))
        payload.update(captured_head=head, captured_tree=tree)
    return _call_lanes('w14e_lanes_save_wip', payload)


def commit_checkpoint(checkout, *, capture=None, message: str = '') -> str | None:
    payload: dict = {'checkout': str(Path(checkout)), 'message': message}
    if capture is not None:
        head, tree = capture(Path(checkout))
        payload.update(captured_head=head, captured_tree=tree)
    return _call_lanes('w14e_lanes_commit_checkpoint', payload)


def sync_lane_with_trunk(checkout) -> dict:
    checkout = Path(checkout)
    repo = repository(checkout)
    return _call_lanes('w14e_lanes_sync_with_trunk', {
        'checkout': str(checkout), 'top': str(repo.top),
        'lane_parents': [str(p) for p in _lane_parents(repo)],
    })


def drop_wip(repo: Repository, branch: str) -> None:
    _git(repo.top, 'update-ref', '-d', WIP_REF_PREFIX + branch, check=False)


def _retire_binding(repo: Repository, checkout: Path, release: bool, excluding: str) -> bool:
    try:
        from lib.project_mod.workspace_binding import bound_roots, clear_path_bindings
        if release:
            clear_path_bindings(repo.top, checkout)
            return False
        return Path(os.path.realpath(checkout)) in bound_roots(repo.top, excluding=excluding)
    except Exception:
        return False


def retire_lane(repo: Repository, checkout: Path, tip: str, *,
                release_bindings: bool = False, excluding_conversation: str = '') -> str:
    from serverctl_pkg.local_placement import has_free_space
    root = Path(os.path.realpath(lane_root(repo)))
    blocked = _retire_binding(repo, checkout, release_bindings, excluding_conversation)
    return str(_call_lanes('w14e_lanes_retire', {
        'top': str(repo.top), 'checkout': str(checkout), 'tip': tip, 'lane_root': str(root),
        'has_free_space': bool(has_free_space(root)), 'blocked_by_binding': bool(blocked),
    }))


def remove_lane(path, branch: str) -> tuple[Path, str]:
    from serverctl_pkg.local_placement import has_free_space
    repo = repository(path)
    root = Path(os.path.realpath(lane_root(repo)))
    res = _call_lanes('w14e_lanes_remove', {
        'top': str(repo.top), 'branch': branch, 'lane_root': str(root),
        'lane_parents': [str(p) for p in _lane_parents(repo)],
        'has_free_space': bool(has_free_space(root)),
    })
    checkout = Path(res['checkout'])
    _retire_binding(repo, checkout, True, '')
    return checkout, str(res['outcome'])


def branch_integrated(repo: Repository, trunk: str, branch: str) -> bool:
    return bool(_call_lanes('w14e_lanes_branch_integrated', {
        'top': str(repo.top), 'trunk': trunk, 'branch': branch,
    }))


def _branch_tip(repo: Repository, branch: str) -> str:
    return str(_call_lanes('w14e_lanes_branch_tip', {'top': str(repo.top), 'branch': branch}))


def _branch_contained(repo: Repository, trunk: str, branch: str) -> tuple[bool, int]:
    res = _call_lanes('w14e_lanes_branch_contained', {
        'top': str(repo.top), 'trunk': trunk, 'branch': branch,
    })
    return bool(res['contained']), int(res['ahead'])


@contextlib.contextmanager
def _cleanup_lock(repo: Repository):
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
    from serverctl_pkg.local_placement import has_free_space
    repo = repo or repository(path)
    with _cleanup_lock(repo) as locked:
        if not locked:
            return {'dryRun': dry_run, 'busy': True, 'force': force, 'cleaned': [], 'saved': [], 'kept': []}
        active: set[Path] = set()
        if not force:
            try:
                from lib.project_mod.workspace_binding import bound_roots
                active = bound_roots(repo.top, excluding=active_conversation)
            except Exception:
                active = set()
        root = Path(os.path.realpath(lane_root(repo)))
        res = _call_lanes('w14e_lanes_cleanup_merged', {
            'top': str(repo.top), 'lane_root': str(root),
            'lane_parents': [str(p) for p in _lane_parents(repo)],
            'active_roots': [os.path.realpath(p) for p in active],
            'skip_branches': sorted(skip_branches),
            'cwd_real': os.path.realpath(Path.cwd()),
            'dry_run': bool(dry_run), 'force': bool(force), 'save_dirty': bool(save_dirty),
            'has_free_space': bool(has_free_space(root)),
        })
        for retired_path in res.get('clear_bindings') or ():
            try:
                from lib.project_mod.workspace_binding import clear_path_bindings
                clear_path_bindings(repo.top, Path(retired_path))
            except Exception:
                pass
        return res['result']


def save_task_lanes(task: dict, *, capture=None) -> list[dict]:
    saved = []
    for path in list(task.get('_radarCheckouts') or ()):
        try:
            repo = repository(path)
            if not is_lane(repo, path):
                continue
            entry: dict = {'checkout': path}
            try:
                checkpoint = commit_checkpoint(
                    path, capture=capture,
                    message=f'Lane checkpoint: {str(task.get("id") or "")[:80]}'.strip())
                entry['checkpoint'] = checkpoint or ''
                entry['sync'] = sync_lane_with_trunk(path)
            except (LaneError, OSError) as error:
                entry['wip'] = save_wip(path, capture=capture) or ''
                entry['error'] = str(error)[:300]
            saved.append(entry)
        except (LaneError, OSError) as error:
            saved.append({'checkout': path, 'error': str(error)[:300]})
    return saved


def list_lanes(path) -> list[dict]:
    repo = repository(path)
    try:
        from lib.project_mod import merge_queue
        queued = {k: rec.state for k, rec in merge_queue.states(repo.top).items()}
    except Exception:
        queued = {}
    return list(_call_lanes('w14e_lanes_list', {
        'top': str(repo.top),
        'lane_parents': [str(p) for p in _lane_parents(repo)],
        'queued_states': queued,
    }))


def spare_count(repo: Repository) -> int:
    return sum(1 for parent in _lane_parents(repo) if parent.is_dir()
               for _ in parent.glob(f'{_SPARE_PREFIX}*'))


def _lock_is_held(lock_path: Path) -> bool:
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


def _unlocked_abandoned(root: Path) -> list[str]:
    abandoned = []
    for entry in sorted(root.glob(f'{_PREPARING_PREFIX}*')):
        if entry.name.endswith('.lock'):
            if not (root / entry.name[:-len('.lock')]).exists() and not _lock_is_held(entry):
                entry.unlink(missing_ok=True)
            continue
        if not _lock_is_held(root / f'{entry.name}.lock'):
            abandoned.append(str(entry))
    return abandoned


def _preparation_in_progress(root: Path) -> bool:
    return any(_lock_is_held(lock) for lock in root.glob(f'{_PREPARING_PREFIX}*.lock'))


def prepare_spare(path) -> str:
    from serverctl_pkg.local_placement import has_free_space
    repo = repository(path)
    root = lane_root(repo)
    parents = [str(p) for p in _lane_parents(repo)]
    probe = _call_lanes('w14e_lanes_prepare_spare_step', {
        'top': str(repo.top), 'root': str(root), 'lane_parents': parents,
        'abandoned_entries': _unlocked_abandoned(root), 'create_name': None,
    })
    if probe.get('has_spare'):
        return 'present'
    if not has_free_space(root):
        return 'no-space'
    name = uuid.uuid4().hex[:12]
    lock_path = root / f'{_PREPARING_PREFIX}{name}.lock'
    with open(lock_path, 'w') as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        try:
            _call_lanes('w14e_lanes_prepare_spare_step', {
                'top': str(repo.top), 'root': str(root), 'lane_parents': parents,
                'abandoned_entries': [], 'create_name': name,
            })
        finally:
            lock_path.unlink(missing_ok=True)
    return 'ready'


def ensure_next_spare(path, repo: Repository | None = None) -> bool:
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
