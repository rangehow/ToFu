"""Deterministic Git integration control plane.

This module deliberately contains no agent or LLM calls.  Writers keep their
own worktrees, checkpoint with an alternate index, and explicitly submit an
immutable commit.  A small background worker serialises ready checkpoints into
``refs/tofu/candidate``.  Conflicts and failed gates are quarantined for a
human (or a separately authorised repair task) instead of consuming tokens.

Manual integration keeps the canonical checkout observation-only. Task-owned
successful delivery may fast-forward its pinned canonical branch under the
cooperative writer lease, after cleanliness, activity and semantic validation.
Neither path resets, stashes or cleans another writer's checkout.  ``refs/tofu/stable`` is promoted independently, so
hundreds of local edits can be visible without making the known-good ref
ambiguous.

Unlike the retired ``TOFU_WORKTREE_ISOLATION`` experiment, this is not a
transparent per-conversation path redirect. Only explicitly created or
registered writer worktrees enter the queue; their paths and state remain
visible, while the canonical checkout keeps its ordinary semantics.
"""

from __future__ import annotations

import contextlib
import functools
import hashlib
import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any, Iterator, Mapping

from lib.log import audit_log, get_logger

from lib.observability import measure_task_startup
from lib.runtime.runtime_paths import data_root
from lib import integration_state_repository as _state
from lib.storage import StorageError
from lib.git_runtime import GIT_STALL_SECONDS, git_executable
from lib.git_checkpoint_policy import (
    PROJECT_GATE_REQUIRED_SUFFIXES as _PROJECT_GATE_REQUIRED_SUFFIXES,
    forbidden_checkpoint_paths as _forbidden_checkpoint_paths,
    GatePolicyError, git_policy_environment, select_gate_commands,
    semantic_gate_paths, require_unchanged_gates, retire_unrelated_publication_refs,
)

logger = get_logger(__name__)

_APP_ROOT = Path(__file__).resolve().parent.parent
_REF_ROOT = 'refs/tofu'
_CANDIDATE_REF = f'{_REF_ROOT}/candidate'
_STABLE_REF = f'{_REF_ROOT}/stable'
_WORKER_LOCK = threading.Lock()
_WORKER_CONDITION = threading.Condition(_WORKER_LOCK)
_WORKER: threading.Thread | None = None
_WORKER_WAKE_GENERATION = 0
_WORKER_STOP_REQUESTED = False
_WORKER_AUTHORITY_ARMED = False
# Claimed rows run on the shared demand executor (``max_workers`` is idle reuse,
# never a concurrency ceiling). The claim itself keeps one row per project:
# SQL's ready predicate excludes a project with an integrating row, and the
# native engine holds a project claim key. Independent projects therefore run
# their merges and gates concurrently.
_INFLIGHT_ROWS: dict[int, Any] = {}
_ROW_EXECUTOR: Any = None
_STATUS_CACHE: dict[tuple[int, str], tuple[float, dict[str, Any]]] = {}
_STATUS_CACHE_LOCK = threading.Lock()
_STATUS_CACHE_TTL_SECONDS = 10.0

IntegrationError = RuntimeError


class IntegrationRequestError(IntegrationError):
    """The request names no usable project path: the caller corrects it (HTTP 400)."""


class IntegrationLockBusy(BlockingIOError):
    """A nonblocking lock acquisition found another holder."""


def _control_root() -> Path:
    root = Path(data_root()) / 'integration'
    root.mkdir(parents=True, exist_ok=True)
    return root


_PLACED_WORKSPACE_ROOTS: dict[tuple[str, ...], Path] = {}
_PLACED_WORKSPACE_ROOTS_LOCK = threading.Lock()
_PLACEMENT_ENV_KEYS = ('TOFU_LOCAL_DIR', 'XDG_STATE_HOME', 'HOME')


def _data_workspace_root() -> Path:
    return _control_root() / 'worktrees'


def _local_workspace_root(placement_root: str | Path) -> Path:
    from serverctl_pkg.local_placement import workspace_namespace
    return Path(placement_root) / workspace_namespace(data_root())


def _local_workspace_roots() -> list[Path]:
    """Every local root this data root's checkouts may live under, whatever placement chose."""
    from serverctl_pkg.local_placement import local_workspace_roots
    return [root.resolve() for root in local_workspace_roots(data_root())]


def _is_local_checkout(path: str | Path) -> bool:
    """Whether PATH is a checkout placed on a local volume rather than the data root.

    Such a checkout is durable through Git, like a lane: it is locked against
    pruning by hosts that cannot see its volume, its work in progress is saved
    at its WIP ref, and binding restores it when it is missing.
    """
    resolved = Path(path).resolve()
    return any(resolved.is_relative_to(root) and resolved != root
               for root in _local_workspace_roots())


def _placed_workspace_root() -> Path:
    """A private local volume when one qualifies, else the data root.

    Decided once per process and environment by the shared placement policy
    (``serverctl_pkg.local_placement``), which accepts any private local
    volume other than the data volume, container overlays included, with no
    operator switch (owner decision 2026-11-12, speed first). Git rebuilds a
    local checkout (WIP saves, restoration at binding, worktree locks); its
    FileHistory undo history is not kept. Whether one checkout fits is decided
    per checkout (``_checkout_root``).
    """
    default = _data_workspace_root()
    key = (str(default), *(os.environ.get(name, '') for name in _PLACEMENT_ENV_KEYS))
    with _PLACED_WORKSPACE_ROOTS_LOCK:
        cached = _PLACED_WORKSPACE_ROOTS.get(key)
        if cached is not None:
            return cached
        from serverctl_pkg.local_placement import PURPOSE_WORKSPACES, choose_local_root
        placement = choose_local_root(default, PURPOSE_WORKSPACES)
        root = _local_workspace_root(placement.root) if placement.selected else default
        _PLACED_WORKSPACE_ROOTS[key] = root
    logger.info('[Integration] task workspace root %s (placement %s)',
                root, json.dumps(placement.as_status(), sort_keys=True))
    return root


def _workspace_root() -> Path:
    override = os.environ.get('TOFU_INTEGRATION_WORKSPACE_DIR', '').strip()
    root = (Path(override).expanduser().resolve()
            if override else _placed_workspace_root())
    root.mkdir(parents=True, exist_ok=True)
    return root


def _controlled_workspace_roots() -> list[Path]:
    """Every root this control plane may have created checkouts under.

    Placement can change between launches (policy, free space, volume speed);
    checkouts created under an earlier choice must stay removable.
    """
    roots = [_workspace_root(), _data_workspace_root(), *_local_workspace_roots()]
    return list(dict.fromkeys(root.resolve() for root in roots))


def _placed_local_root() -> Path | None:
    """The local root new checkouts are placed in, or None when they use the data root."""
    if os.environ.get('TOFU_INTEGRATION_WORKSPACE_DIR', '').strip():
        return None
    root = _placed_workspace_root()
    return None if root == _data_workspace_root() else root


def task_workspace_roots() -> list[Path]:
    """Every root a managed task checkout may live under, without creating one.

    Recognition differs from creation: a checkout keeps the root it was created
    in when placement changes, and a data-root fallback is as managed as a
    placed local checkout. ``_controlled_workspace_roots`` additionally makes
    the roots, which a command environment must never do.
    """
    roots = [Path(data_root()) / 'integration' / 'worktrees', *_local_workspace_roots()]
    placed = _placed_local_root()
    if placed is not None:
        roots.append(placed)
    configured = os.environ.get('TOFU_INTEGRATION_WORKSPACE_DIR', '').strip()
    if configured:
        roots.append(Path(configured).expanduser())
    return list(dict.fromkeys(roots))


def _checkout_estimate(root: Path, revision: str) -> tuple[int, int]:
    """Bytes and inodes a checkout of REVISION writes: its files and their directories."""
    if not _rev(root, revision + '^{tree}'):
        return 0, 0  # An unborn branch: the snapshot holds only working files.
    listing = _git(root, ['ls-tree', '-r', '-l', '-z', '--full-tree', revision], check=True,
                   stall_seconds=GIT_STALL_SECONDS).stdout
    size, files, directories = 0, 0, set()
    for entry in listing.split('\0'):
        meta, _tab, path = entry.partition('\t')
        if not path:
            continue
        fields = meta.split()
        size += int(fields[3]) if fields[3].isdigit() else 0
        files += 1
        parent = os.path.dirname(path)
        while parent and parent not in directories:
            directories.add(parent)
            parent = os.path.dirname(parent)
    return size, files + len(directories)


def _checkout_root(root: Path, revision: str) -> Path:
    """The workspace root for a new checkout of REVISION.

    A placed local root is used only when its volume holds the checkout above
    the placement reserve. That is a correctness condition, not a preference:
    a checkout that does not fit goes to the data root instead of failing its
    task. The estimate is REVISION's file bytes and file plus directory count.
    """
    local = _placed_local_root()
    if local is None:
        return _workspace_root()
    size, inodes = _checkout_estimate(root, revision)
    from serverctl_pkg import local_placement
    if local_placement.has_free_space(local, size, required_inodes=inodes):
        local.mkdir(parents=True, exist_ok=True)
        return local
    fallback = _data_workspace_root()
    logger.warning('[Integration] local checkout root %s cannot hold %s of %s (%d bytes, '
                   '%d inodes); using the data root %s', local, revision, root, size, inodes,
                   fallback)
    fallback.mkdir(parents=True, exist_ok=True)
    return fallback


def _git(cwd: str | Path, args: list[str], *, env: dict[str, str] | None = None,
         timeout: float = 30.0, check: bool = False, stall_seconds: float | None = None,
         cancel=None, input_text: str | None = None,
         binary: bool = False, progress=None,
         excludes_file: str = '') -> subprocess.CompletedProcess:
    """Run Git under a wall-clock ``timeout``, or under a no-progress window.

    ``stall_seconds`` is for commands whose duration follows the tree and the
    volume: no total deadline applies, only a stall or ``cancel`` ends them.
    ``progress()`` runs on this thread whenever such a command is observed
    executing, so its caller can count the advance as its own liveness.
    ``binary`` captures raw bytes: patch/diff output must never pass through
    text mode, whose universal-newline decoding rewrites ``\\r`` and ``\\r\\n``
    to ``\\n`` and corrupts the patch (and whose strict UTF-8 decode rejects
    non-UTF-8 content). ``core.autocrlf=false`` keeps working-tree and index
    bytes identical regardless of a user's personal Git configuration.
    ``excludes_file`` is a private ignore file (``core.excludesFile``) for this
    one command.
    """
    from lib.project_mod.workspace_lease import workspace_lease_fds
    from lib.project_mod.git_inspection_execution import (
        GitInspectionPreparationError, prepare_git_index_read)
    merged_env = git_policy_environment()
    if env:
        merged_env.update(env)
    try:
        executable = git_executable()
        with prepare_git_index_read(executable, args, str(cwd), environment=merged_env) as (arguments, environment):
            argv = [executable, '-c', 'core.fsmonitor=false', '-c', 'core.autocrlf=false',
                    *(['-c', 'core.excludesFile=' + excludes_file] if excludes_file else []),
                    *arguments]
            if stall_seconds is None:
                cp = subprocess.run(
                    argv, cwd=str(cwd), env=environment, text=not binary, input=input_text,
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=timeout,
                    check=False, pass_fds=workspace_lease_fds(),
                )
            else:
                cp = _run_stall_supervised_git(argv, args[0], cwd, environment,
                                               stall_seconds, cancel, binary=binary,
                                               input_text=input_text, on_activity=progress)
    except (OSError, subprocess.TimeoutExpired, GitInspectionPreparationError) as exc:
        raise IntegrationError(f'git {args[0]} failed: {exc}') from exc
    if check and cp.returncode != 0:
        detail = cp.stderr or cp.stdout or (b'' if binary else '')
        if binary:
            detail = detail.decode('utf-8', 'replace')
        raise IntegrationError(f'git {args[0]} failed: {detail.strip()[:800]}')
    return cp


def _run_stall_supervised_git(argv: list[str], command: str, cwd: str | Path,
                              env: dict[str, str], stall_seconds: float,
                              cancel, *, binary: bool = False,
                              input_text: str | None = None,
                              on_activity=None) -> subprocess.CompletedProcess:
    from lib.project_mod.activity_supervised_process import (
        ProcessCancelled, ProcessRetirementUnproven, ProcessStalled, run_activity_supervised)
    from lib.project_mod.workspace_lease import workspace_lease_fds
    try:
        return run_activity_supervised(argv, cwd=cwd, env=env, stall_seconds=stall_seconds,
                                       pass_fds=workspace_lease_fds(), cancellation=cancel,
                                       binary=binary, on_activity=on_activity,
                                       input=None if input_text is None else input_text.encode())
    except ProcessCancelled as exc:
        raise IntegrationError(f'Task cancelled during git {command}') from exc
    except ProcessStalled as exc:
        raise IntegrationError(
            f'git {command} made no progress for {stall_seconds:g}s (no Git thread ran; '
            f'the checkout volume is unresponsive); it was stopped: {exc}') from exc
    except ProcessRetirementUnproven as exc:
        raise IntegrationError(f'git {command} failed: {exc}') from exc


def _materialize_worktree(root: Path, destination: Path, revision: str, *, cancel=None,
                          replace_missing: bool = False, progress=None):
    """Create only a not-yet-owned checkout; never replay a failed Git write.

    A checkout on a local volume is created locked: another host, which cannot
    see that volume, would otherwise unregister it with any ``worktree prune``.
    ``replace_missing`` rebuilds a registered checkout whose directory is gone;
    Git then replaces that path's stale (and possibly locked) registration.
    Registration takes no repository admission: Git names each new entry
    uniquely and keeps it locked ("initializing") until it is complete, so
    neither another creation nor a concurrent prune can disturb it.
    ``progress()`` runs at every observed advance of either Git command.
    """
    started = time.monotonic()
    try:
        # Old Git lacks worktree-add --progress. Metadata-only creation plus
        # explicit checkout provides progress on both legacy and modern Git.
        # --force is safe ONLY here: this fresh checkout has no writer/row yet.
        register = ['worktree', 'add', '--no-checkout', '--detach']
        if replace_missing:
            register += ['--force', '--force']
        if _is_local_checkout(destination):
            register.append('--lock')
        _run_checkout_git(root, [*register, str(destination), revision], 'workspace_metadata',
                          cancel=cancel, progress=progress)
        _populate_checkout(destination, revision, cancel=cancel, progress=progress)
    finally:
        logger.info('[Integration] worktree materialization elapsed=%.3fs path=%s',
                    time.monotonic() - started, destination)


def _populate_checkout(checkout: Path, revision: str, *, cancel=None, progress=None) -> None:
    """Make CHECKOUT's files, index and detached HEAD exactly REVISION.

    Git writes only the files that differ from the checkout's index, so a
    prepared spare near REVISION costs the difference, not the tree.
    """
    _run_checkout_git(checkout, ['checkout', '--force', '--detach', '--progress', revision],
                      'workspace_checkout', cancel=cancel, progress=progress)


def _run_checkout_git(cwd: Path, args: list[str], stage: str, *, cancel=None,
                      progress=None) -> None:
    from lib.project_mod.worktree_process import run_worktree_add
    from lib.project_mod.worktree_checkout_policy import checkout_worker_config
    from lib.project_mod.workspace_lease import workspace_lease_fds
    prefix = [git_executable(), '-c', 'core.fsmonitor=false',
              '-c', 'core.hooksPath=' + os.devnull]
    with measure_task_startup(stage):
        env = git_policy_environment()
        checkout_config = (checkout_worker_config(cwd, env=env)
                           if stage == 'workspace_checkout' else [])
        cp = run_worktree_add([*prefix, *checkout_config, *args], cwd=cwd, env=env,
                              pass_fds=workspace_lease_fds(), cancellation=cancel,
                              progress=progress)
    if cp.returncode:
        raise IntegrationError((cp.stderr or 'Git worktree creation failed')[-1000:])


def _rollback_unowned_worktree(root: Path, destination: Path) -> None:
    """Cleanup failure is secondary evidence, never a replacement startup error."""

    from lib.project_mod.worktree_process import WorktreeRetirementUnproven
    if isinstance(sys.exc_info()[1], WorktreeRetirementUnproven):
        logger.error('[Integration] unproven child retirement retained %s', destination)
        return
    try:
        _remove_controlled_worktree(root, destination, lifecycle_owned=True)
    except Exception:
        logger.exception('[Integration] failed admission cleanup retained %s', destination)


def _repo_root(path: str | Path) -> Path:
    raw = str(path or '').strip()
    if not raw:
        raise IntegrationRequestError('No project path is active')
    candidate = Path(raw).expanduser().resolve()
    if not candidate.exists():
        raise IntegrationRequestError(f'Project path does not exist: {candidate}')
    cp = _git(candidate, ['rev-parse', '--show-toplevel'], check=True,
              stall_seconds=GIT_STALL_SECONDS)
    return Path(cp.stdout.strip()).resolve()


def _common_dir(path: str | Path) -> Path:
    cp = _git(path, ['rev-parse', '--git-common-dir'], check=True,
              stall_seconds=GIT_STALL_SECONDS)
    value = Path(cp.stdout.strip())
    return (Path(path) / value).resolve() if not value.is_absolute() else value.resolve()


def _rev(path: str | Path, ref: str) -> str:
    cp = _git(path, ['rev-parse', '--verify', ref], stall_seconds=GIT_STALL_SECONDS)
    return cp.stdout.strip() if cp.returncode == 0 else ''


def _short(sha: str) -> str:
    return sha[:12] if sha else ''


def _safe_task(task_id: str) -> str:
    slug = re.sub(r'[^A-Za-z0-9._-]+', '-', task_id).strip('.-')[:48] or 'task'
    digest = hashlib.sha256(task_id.encode('utf-8')).hexdigest()[:10]
    return f'{slug}-{digest}'


def _require_user_id(user_id: int) -> int:
    if (isinstance(user_id, bool)
            or not isinstance(user_id, int)
            or user_id < 1):
        raise IntegrationError('A positive user_id is required')
    return user_id


def _checkpoint_ref(user_id: int, task_id: str) -> str:
    return f'{_REF_ROOT}/checkpoints/u{user_id}/{_safe_task(task_id)}'


def _input_ref(user_id: int, task_id: str) -> str:
    return f'{_REF_ROOT}/inputs/u{user_id}/{_safe_task(task_id)}'


def _wip_ref(user_id: int, task_id: str) -> str:
    return f'{_REF_ROOT}/workspace-wip/u{user_id}/{_safe_task(task_id)}'


def _lost_head_ref(user_id: int, task_id: str) -> str:
    # A safe task name always ends in hex digits, so this never names a task's WIP ref.
    return f'{_wip_ref(user_id, task_id)}.lost-head'


def _quarantine_ref(user_id: int, task_id: str) -> str:
    return f'{_REF_ROOT}/quarantine/u{user_id}/{_safe_task(task_id)}'


def _env_float(name: str, default: float) -> float:
    """Guarded env float: garbage values fall back to the default instead of
    raising ValueError into an unrelated operation (audit 2026-08-20)."""
    try:
        return float(os.environ.get(name, '') or default)
    except (TypeError, ValueError):
        logger.warning('[Integration] bad %s value, using default %s', name, default)
        return default


def _env_int(name: str, default: int) -> int:
    try:
        return int(os.environ.get(name, '') or default)
    except (TypeError, ValueError):
        logger.warning('[Integration] bad %s value, using default %s', name, default)
        return default


def _now() -> float:
    return time.time()


def _iso(ts: float | int | None) -> str:
    if not ts:
        return ''
    return time.strftime('%Y-%m-%dT%H:%M:%SZ', time.gmtime(float(ts)))


def _record_event(project_root: str, task_id: str, kind: str,
                  message: str, detail: Any = '', *, user_id: int) -> None:
    if not isinstance(detail, str):
        detail = json.dumps(detail, ensure_ascii=False, sort_keys=True)
    _state.record_event(
        user_id=_require_user_id(user_id), project_root=project_root,
        task_id=task_id, kind=kind,
        message=message, detail=detail, now=_now())


def _invalidate(project_root: str, *, user_id: int) -> None:
    with _STATUS_CACHE_LOCK:
        _STATUS_CACHE.pop((_require_user_id(user_id), project_root), None)


def _push(project_root: str, *, user_id: int) -> None:
    owner_user_id = _require_user_id(user_id)
    _invalidate(project_root, user_id=owner_user_id)
    try:
        from lib.agent_core.push import push_event
        from lib.conversations.project_identity import project_channel_key
        push_event('project', project_channel_key(project_root), {
            'type': 'integration', 'projectPath': project_root,
        }, user_id=owner_user_id)
    except Exception as exc:
        logger.debug('[Integration] push skipped: %s', exc)


def _try_file_lock(handle) -> bool:
    """Take HANDLE's exclusive lock without waiting; False while another holder has it."""
    try:
        try:
            import fcntl
            fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except ImportError:  # pragma: no cover - Windows path
            import msvcrt
            handle.seek(0)
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
    except OSError as exc:
        import errno
        if exc.errno not in (errno.EACCES, errno.EAGAIN):
            raise
        return False
    return True


def _lock_file_retired(handle, lock_path: Path) -> bool:
    """Whether HANDLE's file is no longer the one at LOCK_PATH (its holder removed it)."""
    held = os.fstat(handle.fileno())
    try:
        current = os.stat(lock_path)
    except FileNotFoundError:
        return True
    return (current.st_dev, current.st_ino) != (held.st_dev, held.st_ino)


def _release_file_lock(handle) -> None:
    try:
        import fcntl
        fcntl.flock(handle.fileno(), fcntl.LOCK_UN)
    except ImportError:  # pragma: no cover - Windows path
        import msvcrt
        handle.seek(0)
        msvcrt.locking(handle.fileno(), msvcrt.LK_UNLCK, 1)


@contextlib.contextmanager
def _file_lock(key: str, *, cancel=None, wait: bool = True, progress=None,
               guarded: Path | None = None) -> Iterator[None]:
    """Persistent lock inode; nonblocking acquisition keeps waits cancellable.

    ``guarded`` is the path the lock owns; its lock file lives only as long as
    that path does. A holder that finds the path gone when it releases removes
    the file first, and an acquirer whose file is no longer the one at the lock
    path queues on the path's current file instead, so one holder at a time
    still owns the path. Identity, not the link count, decides: a filesystem
    may keep an open unlinked file linked under another name (NFS, some FUSE
    servers). Lock files of paths that exist are kept.
    """
    digest = hashlib.sha256(key.encode('utf-8')).hexdigest()[:20]
    lock_path = _control_root() / 'locks' / f'{digest}.lock'
    lock_path.parent.mkdir(parents=True, exist_ok=True)
    # An open file cannot be removed on Windows: its lock files are kept.
    reclaimable = guarded is not None and os.name == 'posix'
    while True:
        handle = open(lock_path, 'a+b')
        acquired = False
        try:
            while not acquired:
                if cancel is not None and cancel.is_set():
                    raise IntegrationError('Task cancelled while waiting for workspace admission')
                acquired = _try_file_lock(handle)
                if acquired:
                    break
                if not wait:
                    raise IntegrationLockBusy('Workspace lifecycle is active')
                if progress is not None:
                    progress()
                time.sleep(0.05)
            if not (reclaimable and _lock_file_retired(handle, lock_path)):
                break
        except BaseException:
            try:
                if acquired:
                    _release_file_lock(handle)
            finally:
                handle.close()
            raise
        # The previous holder retired this file; its path now names a new one.
        try:
            _release_file_lock(handle)
        finally:
            handle.close()
    try:
        if cancel is not None and cancel.is_set():
            raise IntegrationError('Task cancelled before workspace admission')
        yield
    finally:
        try:
            if reclaimable and not os.path.lexists(guarded):
                with contextlib.suppress(FileNotFoundError):
                    os.unlink(lock_path)
        finally:
            try:
                _release_file_lock(handle)
            finally:
                handle.close()


@contextlib.contextmanager
def _repo_lock(project_root: str, *, cancel=None, wait: bool = True, progress=None):
    """Cross-process admission for shared ref/metadata operations."""
    project_root = str(Path(project_root).expanduser().resolve())
    with contextlib.ExitStack() as stack:
        with measure_task_startup('workspace_repo_wait'):
            stack.enter_context(_file_lock(project_root, cancel=cancel, wait=wait, progress=progress))
        yield


@contextlib.contextmanager
def _destination_lock(destination: Path, *, cancel=None, wait: bool = True, progress=None):
    """One destination owner from initial observation through ACK/rollback.

    Always acquire before repository admission. Optional cleanup never waits:
    some callers already hold repository admission and must not invert order.
    The lock file goes with its destination: the release that finds the
    destination gone removes it.
    """
    with contextlib.ExitStack() as stack:
        with measure_task_startup('workspace_destination_wait'):
            stack.enter_context(_destination_admission(destination, cancel=cancel, wait=wait,
                                                       progress=progress))
        yield


def _destination_admission(destination: Path, *, cancel=None, wait: bool = True,
                           progress=None):
    """``_destination_lock`` without its startup measurement, for work after a task's start."""
    return _file_lock('destination:' + str(destination.resolve()), cancel=cancel, wait=wait,
                      progress=progress, guarded=destination)


def _ensure_refs(root: Path) -> tuple[str, str]:
    head = _rev(root, 'HEAD')
    if not head:
        raise IntegrationError('The project repository has no commits yet')
    # A candidate stranded by a history rewrite would seed new workspaces with
    # the abandoned tree; archive it so the current history owns publication.
    retired = retire_unrelated_publication_refs(
        lambda args, input_text=None: _git(root, args, input_text=input_text), head)
    if retired:
        logger.warning(
            '[Integration] retired publication refs from an unrelated history root=%s: %s',
            root, ', '.join(f'{name} -> {archive}' for name, archive in retired.items()))
    candidate = _rev(root, _CANDIDATE_REF)
    stable = _rev(root, _STABLE_REF)
    if not candidate:
        _git(root, ['update-ref', _CANDIDATE_REF, head, ''], check=True)
        candidate = head
    if not stable:
        _git(root, ['update-ref', _STABLE_REF, candidate, ''], check=True)
        stable = candidate
    return candidate, stable


def _clean_origin(origin: Any) -> dict[str, Any]:
    """Validate bounded caller-supplied work/conversation provenance.

    Origin is how a workspace row answers "who started this and why" — the
    automatic work ID, the conversation that owns it, and the creation
    channel. Keys and values are coerced to short strings so the row stays
    small.
    """
    if not origin:
        return {}
    if not isinstance(origin, dict):
        raise IntegrationError('origin must be an object')
    cleaned: dict[str, Any] = {}
    for key, value in origin.items():
        k = str(key or '').strip()[:64]
        if not k:
            continue
        if isinstance(value, (list, tuple)):
            cleaned[k] = [str(v)[:300] for v in value[:64]]
        elif value is None:
            continue
        else:
            cleaned[k] = str(value)[:300]
    return cleaned


def register_workspace(project_path: str, task_id: str, workspace_path: str,
                       title: str = '', *, managed: bool = False,
                       user_id: int,
                       origin: dict[str, Any] | None = None) -> dict[str, Any]:
    owner_user_id = _require_user_id(user_id)
    task_id = str(task_id or '').strip()
    if not task_id:
        raise IntegrationError('workId is required')
    root = _repo_root(project_path)
    workspace = _repo_root(workspace_path)
    if workspace == root:
        raise IntegrationError('The canonical checkout cannot be a writer workspace')
    if _common_dir(root) != _common_dir(workspace):
        raise IntegrationError('Workspace belongs to a different Git repository')
    base = _rev(workspace, 'HEAD')
    if not base:
        raise IntegrationError('Workspace has no HEAD commit')
    now = _now()
    cleaned_origin = _clean_origin(origin)
    with _repo_lock(str(root)):
        _state.register_workspace(
            user_id=owner_user_id, project_root=str(root), task_id=task_id,
            title=str(title or '').strip(), workspace_path=str(workspace),
            managed=managed, base_sha=base, now=now,
            origin=cleaned_origin or None)
    _push(str(root), user_id=owner_user_id)
    return {'ok': True, 'workId': task_id, 'workspacePath': str(workspace),
            'baseSha': base, 'state': 'running', 'managed': bool(managed),
            'origin': cleaned_origin}


def create_workspace(project_path: str, task_id: str,
                     title: str = '', *,
                     user_id: int,
                     origin: dict[str, Any] | None = None) -> dict[str, Any]:
    owner_user_id = _require_user_id(user_id)
    root = _repo_root(project_path)
    task_id = str(task_id or '').strip()
    if not task_id:
        raise IntegrationError('workId is required')
    destination = _task_destination(root, owner_user_id, task_id)
    destination.parent.mkdir(parents=True, exist_ok=True)
    with _destination_lock(destination):
        if destination.exists():
            raise IntegrationError(f'Managed workspace already exists: {destination}')
        with _repo_lock(str(root)):
            candidate, _stable = _ensure_refs(root)
        try:
            _materialize_worktree(root, destination, candidate)
        except BaseException:
            _rollback_unowned_worktree(root, destination)
            raise
        try:
            return register_workspace(str(root), task_id, str(destination), title,
                                      managed=True, user_id=owner_user_id,
                                      origin=origin)
        except Exception:
            # A registration ACK may be lost; uncertain ownership retains bytes.
            try:
                acknowledged = _state.find_workspace(str(root), task_id, user_id=owner_user_id)
            except Exception as diagnostic_error:
                logger.debug('create_workspace failure handled: %s', type(diagnostic_error).__name__)
                acknowledged = True
            if acknowledged is None:
                _rollback_unowned_worktree(root, destination)
            raise


def _start_storage(task, operation, *, label: str, effect_free: bool = False):
    """Run one start-path state operation; a task waits out transient refusals.

    The persistence-wait contract retains the exact operation until ACK, owner
    Stop or server shutdown, with no count or deadline of its own. Integration
    commands carry a payload-derived command ID, so a replay after an uncertain
    ACK returns the recorded outcome. A start no longer fails because the
    authority was briefly over its deadline (2026-11-06 18:03, 746148a3).
    """
    if task is None:
        return operation()
    from lib.tasks_pkg.persistence_wait import wait_for_persistence
    from lib.llm.llm_errors import AbortedError
    try:
        return wait_for_persistence(task, operation, label=label, effect_free=effect_free)
    except AbortedError as cancelled:
        # Workspace admission reports the task's Stop, not the storage wait's,
        # and callers treat AbortedError as a cooperative cancellation.
        raise AbortedError('Task cancelled during workspace admission') from cancelled


def create_task_workspace(project_path: str, task_id: str, *, user_id: int,
                          conversation_id: str = '', title: str = '', task=None,
                          progress=None) -> dict:
    """Give the task its own checkout without changing canonical bytes, index or HEAD.

    The input is the selected branch's commit when the repository commits its
    deliveries (``tofu.linearCheckpoint``): every delivered task is on that
    branch, and other writers' uncommitted edits are not a task's input, so
    no working-tree capture runs (owner decision 2026-11-12, speed first). A
    repository that publishes into its working tree keeps earlier deliveries
    only there, so its input is one capture of that working tree. Task deltas
    are projected against the input, so borrowed dirty context is readable but
    never becomes this task's publication authority. A prepared spare
    (``task_spares``) makes the checkout a rename plus the files that differ.
    Nothing here waits for repository admission. Only a checkout created by
    this operation can be registered automatically. ``progress()`` runs on
    this thread at every observed advance: each poll while queued for the
    destination (a live process holds it) and each observed execution of the
    input capture's, a spare update's or the checkout's Git commands. A
    command blocked on the volume reports nothing.
    """
    owner = _require_user_id(user_id)
    root = _repo_root(project_path)
    task_id = str(task_id or '').strip()
    if not task_id:
        raise IntegrationError('workId is required')
    from lib.project_mod import task_spares
    from lib.project_mod.tool_admission import Cancellation
    cancel = Cancellation(task)
    lookup = functools.partial(_state.find_workspace, str(root), task_id, user_id=owner)
    # Lost ACK / idempotent admission must not resnapshot a now-moving source.
    existing = _start_storage(task, lookup, label='workspace lookup', effect_free=True)
    if existing is not None:
        return {'workspacePath': existing['workspace_path'], 'workId': task_id}
    destination = _task_destination(root, owner, task_id, spare=task_spares.available(root))
    destination.parent.mkdir(parents=True, exist_ok=True)
    try:
        return _create_task_checkout(root, destination, task_id, owner, lookup, cancel,
                                     conversation_id=conversation_id, title=title, task=task,
                                     progress=progress)
    finally:
        # The next task takes the spare this one used, or the one it lacked.
        task_spares.ensure(root)


def _create_task_checkout(root: Path, destination: Path, task_id: str, owner: int, lookup,
                          cancel, *, conversation_id: str, title: str, task,
                          progress=None) -> dict:
    # Resolve the selected ref itself: a later HEAD switch cannot pair the
    # original branch with a different branch's commit. These are provenance,
    # not mutable prerequisites for reading an immutable input tree.
    from lib.project_mod import task_spares
    with _destination_lock(destination, cancel=cancel, progress=progress):
        if cancel.is_set():
            raise IntegrationError('Task cancelled before workspace admission')
        existing = _start_storage(task, lookup, label='workspace lookup', effect_free=True)
        if existing is not None:
            return {'workspacePath': existing['workspace_path'], 'workId': task_id}
        if destination.exists():
            raise IntegrationError(f'Managed workspace already exists: {destination}')
        with measure_task_startup('workspace_input'):
            branch = _git(root, ['symbolic-ref', '-q', 'HEAD'], cancel=cancel,
                          stall_seconds=GIT_STALL_SECONDS, progress=progress).stdout.strip()
            head = _rev(root, branch or 'HEAD')
            from lib.linear_git_checkpoint import is_enabled as commits_deliveries
            snapshot = head if head and commits_deliveries(root) else ''
        if not snapshot:
            with measure_task_startup('workspace_snapshot'):
                snapshot, head = _task_input_checkpoint(
                    root, head, task_id + ' input', cancel, source_ref=branch,
                    progress=progress)
            # Only a captured snapshot needs a ref: nothing else reaches that
            # private commit, and git_land recognizes snapshots by these refs.
            # A branch input stays reachable through its branch. Git's
            # compare-and-swap ref update needs no repository admission.
            input_ref = _input_ref(owner, task_id)
            _git(root, ['update-ref', input_ref, snapshot, _rev(root, input_ref)], check=True,
                 cancel=cancel, stall_seconds=GIT_STALL_SECONDS, progress=progress)
        try:
            with measure_task_startup('workspace_materialize'):
                if not task_spares.take(root, destination, snapshot, cancel=cancel,
                                        progress=progress):
                    _materialize_worktree(root, destination, snapshot, cancel=cancel,
                                          progress=progress)
            if cancel.is_set():
                raise IntegrationError('Task cancelled during workspace admission')
            from lib.project_dispatch.publication import workspace_origin
            # One frozen payload: each replay carries the same command ID.
            register = functools.partial(
                _state.register_workspace,
                project_root=str(root), task_id=task_id,
                workspace_path=str(destination), title=title or task_id,
                managed=True, base_sha=snapshot, user_id=owner, now=_now(),
                origin={'conversationId': conversation_id,
                    'inputBaseSha': snapshot, 'inputHeadSha': head,
                    'channel': 'task-runtime', 'executionMode': 'isolated-task',
                    'sourceHead': head, 'sourceSnapshot': snapshot, 'sourceRef': branch,
                    **workspace_origin(task)})
            with measure_task_startup('workspace_registration'):
                _start_storage(task, register, label='workspace registration')

            return {'workspacePath': str(destination), 'workId': task_id}
        except BaseException:
            # A lost acknowledgment may have committed registration. Never
            # delete a now-owned checkout; a retry resolves that row first.
            try:
                acknowledged = _state.find_workspace(str(root), task_id, user_id=owner)
            except Exception as diagnostic_error:
                logger.debug('create_task_workspace failure handled: %s', type(diagnostic_error).__name__)
                acknowledged = True  # ambiguous authority: preserve, never guess
            if acknowledged is None:
                _rollback_unowned_worktree(root, destination)
            raise


def _repository_key(root: Path) -> str:
    """The directory naming ROOT's checkouts beneath a workspace root."""
    return hashlib.sha256(str(root).encode('utf-8')).hexdigest()[:12]


def _task_destination(root: Path, owner: int, task_id: str, *, spare: bool = False) -> Path:
    """Where a new managed checkout of ROOT goes for OWNER's TASK_ID.

    A checkout taken from a prepared spare (``spare``) occupies no new space,
    so the placed local root needs no estimate of the tree for it.
    """
    base = (_placed_local_root() if spare else None) or _checkout_root(root, 'HEAD')
    return base / _repository_key(root) / f'u{owner}' / _safe_task(task_id)


_INTEGRATION_IDENTITY = {
    'GIT_AUTHOR_NAME': 'Tofu Integration', 'GIT_AUTHOR_EMAIL': 'integration@tofu.local',
    'GIT_COMMITTER_NAME': 'Tofu Integration', 'GIT_COMMITTER_EMAIL': 'integration@tofu.local',
}
_WIP_CHECKPOINT_TRAILER = 'Tofu-Checkpoint: '


def save_workspace_wip(project_path: str, task_id: str, *, user_id: int, capture=None) -> str:
    """Save a local task checkout's current bytes at its WIP ref; '' when none applies.

    A checkout on a local volume, whose persistence is unproven, keeps its work
    in progress in Git as a lane does: one commit on the checkout's HEAD that
    holds every tracked and nonignored untracked file, captured through a
    private index (``lanes.capture_working_tree``). The checkout's HEAD, index
    and files are never written, and the commit is not publication authority.
    It names the checkpoint it saw, so restoration can tell whether a later
    checkpoint is newer. A save that finishes after a newer one is dropped.
    Checkouts on the data volume persist with it and are not saved.
    """
    owner = _require_user_id(user_id)
    root = _repo_root(project_path)
    task_id = str(task_id or '').strip()
    row = _state.find_workspace(str(root), task_id, user_id=owner)
    if row is None or not row.get('managed'):
        return ''
    workspace = Path(row['workspace_path'])
    if not _is_local_checkout(workspace) or not (workspace / '.git').is_file():
        return ''
    ref = _wip_ref(owner, task_id)
    previous = _rev(root, ref)
    checkpoint = _rev(root, _checkpoint_ref(owner, task_id))
    if capture is None:
        from lib.project_mod.lanes import capture_working_tree as capture
    head, tree = capture(workspace)
    commit = _git(workspace, ['commit-tree', tree, '-p', head,
                              '-m', f'Tofu work in progress: {task_id}',
                              '-m', f'{_WIP_CHECKPOINT_TRAILER}{checkpoint or "none"}'],
                  env=_INTEGRATION_IDENTITY, check=True,
                  stall_seconds=GIT_STALL_SECONDS).stdout.strip()
    if _git(root, ['update-ref', ref, commit, previous],
            stall_seconds=GIT_STALL_SECONDS).returncode:
        logger.info('[Integration] a newer work-in-progress save won task=%s ref=%s', task_id, ref)
        return ''
    return commit


def retire_task_refs(root: Path, owner: int, task_id: str, *, branch: str, delivered: str,
                     checkpoint: str) -> list[str]:
    """Delete a delivered task's own refs while BRANCH holds DELIVERED, a commit with its delta.

    The proof and the deletions commit together: one ``update-ref`` transaction
    verifies that BRANCH still points at the tip whose history was just shown
    to contain DELIVERED, that the task saved no work outside its delivered
    checkpoint (no WIP or lost-HEAD ref), and that every deleted ref still
    holds the value read. The checkpoint ref must hold CHECKPOINT, the state
    the delivery published. An input ref goes only when its commit is on the
    branch too: a private snapshot stays recognizable to ``git_land``. A
    branch that moved is proven again at its new tip; any other change keeps
    every ref. Returns the refs deleted.
    """
    safe = _safe_task(task_id)
    input_ref, checkpoint_ref = _input_ref(owner, task_id), _checkpoint_ref(owner, task_id)
    names = (input_ref, checkpoint_ref, f'{_REF_ROOT}/delivery-inputs/u{owner}/{safe}',
             f'{_REF_ROOT}/delivery-checkpoints/u{owner}/{safe}')
    unsaved = (_wip_ref(owner, task_id), _lost_head_ref(owner, task_id))

    def holds(ancestor: str, tip: str) -> bool:
        return _git(root, ['merge-base', '--is-ancestor', ancestor, tip],
                    stall_seconds=GIT_STALL_SECONDS).returncode == 0

    while True:
        tip = _rev(root, branch)
        if not tip or not holds(delivered, tip):
            return []
        listed = _git(root, ['for-each-ref', '--format=%(refname) %(objectname)',
                             *names, *unsaved],
                      check=True, stall_seconds=GIT_STALL_SECONDS).stdout
        present = dict(line.split(' ', 1) for line in listed.splitlines() if ' ' in line)
        if any(name in present for name in unsaved):
            return []
        if present.get(checkpoint_ref, checkpoint) != checkpoint:
            return []
        if input_ref in present and not holds(present[input_ref], tip):
            del present[input_ref]
        deleted = [name for name in names if name in present]
        if not deleted:
            return []
        transaction = (f'verify {branch} {tip}\n'
                       + ''.join(f'verify {name}\n' for name in unsaved)
                       + ''.join(f'delete {name} {present[name]}\n' for name in deleted))
        if _git(root, ['update-ref', '-m', 'tofu: retire a delivered task\'s refs', '--stdin'],
                input_text=transaction, stall_seconds=GIT_STALL_SECONDS).returncode == 0:
            return deleted
        if _rev(root, branch) == tip:
            return []


def _restoration_source(root: Path, row: Mapping[str, Any], owner: int,
                        task_id: str) -> tuple[str, str, str]:
    """(kind, HEAD, saved commit) of the newest state Git holds for a lost checkout.

    A WIP save names the checkpoint it saw, so a checkpoint captured after the
    save is newer and wins. A checkpoint is replayed over the registered base:
    the HEAD a checkpoint is taken on unless a repair re-anchored it, and a
    re-anchor records its new base.
    """
    checkpoint = _rev(root, _checkpoint_ref(owner, task_id))
    wip = _rev(root, _wip_ref(owner, task_id))
    if wip:
        message = _git(root, ['cat-file', 'commit', wip], check=True).stdout
        seen = [line[len(_WIP_CHECKPOINT_TRAILER):].strip() for line in message.splitlines()
                if line.startswith(_WIP_CHECKPOINT_TRAILER)]
        head = _rev(root, wip + '^')
        if seen == [checkpoint or 'none'] and head:
            return 'wip', head, wip
    base = str(row.get('base_sha') or '')
    if checkpoint:
        return 'checkpoint', base or _rev(root, checkpoint + '^') or checkpoint, checkpoint
    saved = _rev(root, _input_ref(owner, task_id)) or base
    if not saved:
        raise IntegrationError('Git holds no saved state for the missing checkout')
    return 'input', saved, saved


def _registration_of(root: Path, destination: Path) -> dict[str, Any] | None:
    """The registration Git still holds for DESTINATION, as ``worktree list`` reports it."""
    for item in _worktree_inventory(root):
        if item['path'] and Path(item['path']).resolve() == destination.resolve():
            return item
    return None


def restore_task_workspace(project_path: str, task_id: str, *, user_id: int,
                           task=None, progress=None) -> dict[str, Any] | None:
    """Rebuild a registered managed checkout whose directory is gone, at its registered path.

    Registration stays authoritative, so the checkout returns where its row
    says, in the newest state Git holds (``_restoration_source``): it is
    created at that state's HEAD, the saved bytes are applied with
    ``read-tree -m -u`` as ``lanes.restore_lane`` does, and the index is reset
    to HEAD, so saved edits are uncommitted again and untracked files
    untracked. Files Git never held (ignored outputs, dependency bridges,
    FileHistory undo snapshots) do not return; binding re-links shared data
    and runtime bridges are prepared again on demand. A detached HEAD that the
    lost checkout had committed past its save is kept at a ``.lost-head`` ref.
    Returns the restoration receipt, or None when there is nothing to restore.
    ``progress()`` reports observed advances as ``create_task_workspace`` does.
    """
    owner = _require_user_id(user_id)
    root = _repo_root(project_path)
    task_id = str(task_id or '').strip()
    from lib.project_mod.tool_admission import Cancellation
    cancel = Cancellation(task)
    lookup = functools.partial(_state.find_workspace, str(root), task_id, user_id=owner)
    row = _start_storage(task, lookup, label='workspace lookup', effect_free=True)
    if row is None or not row.get('managed'):
        return None
    destination = Path(row['workspace_path'])
    with _destination_lock(destination, cancel=cancel, progress=progress):
        if os.path.lexists(destination):
            return None
        kind, head, saved = _restoration_source(root, row, owner, task_id)
        stale = _registration_of(root, destination)
        from lib.project_mod import task_spares
        # A spare occupies no new space. Only Git may replace a stale
        # registration of this path, so a spare never moves onto one.
        spare = stale is None and task_spares.available(root)
        if not spare:
            size, inodes = _checkout_estimate(root, saved)
            from serverctl_pkg import local_placement
            if not local_placement.has_free_space(destination.parent, size,
                                                  required_inodes=inodes):
                raise IntegrationError(
                    f'The volume of {destination} cannot hold the restored checkout '
                    f'({size} bytes, {inodes} inodes) above its free-space reserve')
        destination.parent.mkdir(parents=True, exist_ok=True)
        try:
            with measure_task_startup('workspace_materialize'):
                if not (spare and task_spares.take(root, destination, head, cancel=cancel,
                                                   progress=progress)):
                    _materialize_worktree(root, destination, head, cancel=cancel,
                                          replace_missing=True, progress=progress)
                if saved != head:
                    for args in (['read-tree', '-m', '-u', head, saved], ['reset', '-q']):
                        _git(destination, args, check=True, cancel=cancel,
                             stall_seconds=GIT_STALL_SECONDS, progress=progress)
        except BaseException:
            _rollback_unowned_worktree(root, destination)
            raise
        lost = ''
        if (stale and stale['detached'] and stale['head'] not in ('', head)
                and _git(root, ['merge-base', '--is-ancestor', stale['head'],
                                saved]).returncode == 1):
            lost = stale['head']
            if _git(root, ['update-ref', _lost_head_ref(owner, task_id), lost],
                    stall_seconds=GIT_STALL_SECONDS).returncode:
                logger.warning('[Integration] lost checkout HEAD %s left unpinned task=%s',
                               lost, task_id)
    receipt = {'workspacePath': str(destination), 'source': kind, 'sourceSha': saved,
               'head': head, 'lostHead': lost}
    logger.warning('[Integration] restored missing task checkout task=%s path=%s source=%s '
                   'sha=%s head=%s lost_head=%s', task_id, destination, kind, saved, head,
                   lost or '-')
    try:
        _record_event(str(root), task_id, 'workspace_restored',
                      f'Restored missing checkout {destination} from {kind} {_short(saved)}',
                      receipt, user_id=owner)
    except Exception as error:
        logger.warning('[Integration] workspace_restored event not recorded task=%s: %s',
                       task_id, error)
    _push(str(root), user_id=owner)
    return receipt


def _merge_tree_lacks_write_tree(cp: subprocess.CompletedProcess[str]) -> bool:
    """True when Git cannot run ``merge-tree --write-tree`` (2.38; ``--merge-base`` 2.40).

    Legacy ``merge-tree`` takes exactly ``<base-tree> <branch1> <branch2>``:
    any other argument count exits 129 with its usage, and three arguments
    make it read ``--write-tree`` as the base revision and die with
    ``unknown rev --write-tree`` (exit 128). Git 2.38/2.39 reject
    ``--merge-base`` as an unknown option. None of these is a merge conflict.
    """
    detail = (cp.stderr or '').lower()
    return (cp.returncode == 129 or 'unknown option' in detail
            or 'unknown rev --write-tree' in detail)


def _task_delta_tree(root: Path, baseline: str, head: str, checkpoint: str,
                     task_id: str) -> tuple[str, str]:
    """Explicit-base three-way tree; legacy Git uses private synthetic parents."""
    cp = _git(root, ['merge-tree', '--write-tree', '--merge-base=' + baseline,
                     head, checkpoint], timeout=90.0)
    if _merge_tree_lacks_write_tree(cp):
        # Older Git cannot choose an explicit merge base. Make two transient
        # commits with that exact parent, then reuse the controlled scratch
        # merge. These helper commits never become publication parents.
        env = {'GIT_AUTHOR_NAME': 'Tofu Integration',
               'GIT_AUTHOR_EMAIL': 'integration@tofu.local',
               'GIT_COMMITTER_NAME': 'Tofu Integration',
               'GIT_COMMITTER_EMAIL': 'integration@tofu.local'}
        parents = [_git(root, ['commit-tree', _rev(root, f'{rev}^{{tree}}'),
            '-p', baseline, '-m', f'Tofu delta projection: {task_id} {label}'],
            check=True, env=env).stdout.strip()
            for label, rev in [('ours', head), ('theirs', checkpoint)]]
        merged, error = _scratch_merge(root, *parents, task_id)
        return (_rev(root, f'{merged}^{{tree}}'), '') if merged else ('', error)
    lines = (cp.stdout or '').splitlines()
    if cp.returncode or not lines or not re.fullmatch(r'[0-9a-fA-F]{40,64}', lines[0]):
        return '', ('\n'.join(lines[1:]) or cp.stderr or 'Git reported a conflict')[:1000]
    return lines[0], ''


def task_publication_checkpoint(row: Mapping[str, Any]) -> str:
    """Return immutable task-only delta, never publish borrowed input changes.

    Git performs a three-way merge with the explicit input snapshot as base:
    committed HEAD is ours and the task checkpoint is theirs. A task depending
    on a borrowed dirty change conflicts instead of smuggling it into history.
    """
    root = Path(row['project_root'])
    checkpoint = str(row['checkpoint_sha'] or '')
    origin = row.get('origin') or {}
    baseline = str(origin.get('inputBaseSha') or '')
    head = str(origin.get('inputHeadSha') or '')
    if not baseline:
        return checkpoint
    if not checkpoint or not head or not _rev(root, baseline) or not _rev(root, head):
        raise IntegrationError('Task input snapshot is unavailable; publication refused')
    publication = origin.get('publication') or {}
    if (isinstance(publication, dict)
            and publication.get('checkpointSha') == checkpoint
            and _rev(root, str(publication.get('sha') or ''))):
        return str(publication['sha'])
    tree, detail = _task_delta_tree(root, baseline, head, checkpoint, str(row['task_id']))
    if not tree:
        raise IntegrationError('Task delta conflicts with committed baseline; '
                               'input and checkpoint preserved: ' + detail[:1000])
    if tree == _rev(root, f'{head}^{{tree}}'):
        result = head
    else:
        result = _git(root, ['commit-tree', tree, '-p', head, '-m',
                            f'Tofu task delta: {row["task_id"]}'], check=True,
                      env={'GIT_AUTHOR_NAME': 'Tofu Integration',
                           'GIT_AUTHOR_EMAIL': 'integration@tofu.local',
                           'GIT_COMMITTER_NAME': 'Tofu Integration',
                           'GIT_COMMITTER_EMAIL': 'integration@tofu.local'}).stdout.strip()
    _git(root, ['update-ref', f'{_REF_ROOT}/publications/u{row["user_id"]}/'
               + _safe_task(str(row['task_id'])), result], check=True)
    _state.set_workspace_meta(project_root=str(root), task_id=str(row['task_id']),
        user_id=int(row['user_id']), patch={'publication': {
            'checkpointSha': checkpoint, 'sha': result}}, now=_now())
    return result


def has_active_workspace_for_work(
    project_path: str,
    work_id: str,
    *,
    user_id: int,
    checkout_root: str = '',
) -> bool:
    """Return whether this owner/work ID has an editable isolated workspace.

    ``checkout_root`` is the top level of ``project_path``'s checkout when the
    caller already identified it in this admission; otherwise Git resolves it.
    """
    if not project_path or not work_id:
        return False
    root = Path(checkout_root) if checkout_root else _repo_root(project_path)
    row = _state.find_workspace(
        str(root), str(work_id).strip(), user_id=_require_user_id(user_id))
    return bool(row and row.get('state') in {'running', 'checkpointed'})


def _borrow_index_stat_cache(workspace: Path, index_path: str, *, cancel=None,
                             progress=None) -> None:
    """Start a new private index from a read-only copy of the writer's index.

    Git replaces an index by rename, so one descriptor reads one complete
    version. The copy keeps that version's mtime, which Git's racy-entry check
    compares with entry mtimes exactly as it would for the original. An index
    with assume-unchanged or skip-worktree entries is not borrowed: those bits
    survive the reseed and would hide working bytes from ``add -A``.
    """
    tagged = _git(workspace, ['ls-files', '-v', '-z'], check=True, cancel=cancel,
                  stall_seconds=GIT_STALL_SECONDS, progress=progress).stdout
    if any(entry[:1].islower() or entry[:1] == 'S' for entry in tagged.split('\0')):
        return
    location = _git(workspace, ['rev-parse', '--git-path', 'index'], check=True,
                    stall_seconds=GIT_STALL_SECONDS, progress=progress).stdout.strip()
    try:
        source = open(Path(workspace, location), 'rb')
    except FileNotFoundError:
        return  # A checkout without an index has no stat cache to borrow.
    with source, open(index_path, 'xb') as target:
        version = os.fstat(source.fileno())
        shutil.copyfileobj(source, target)
    os.utime(index_path, ns=(version.st_atime_ns, version.st_mtime_ns))


def _restore_parent_vite_graph(git, env: dict[str, str], parent: str) -> None:
    """Keep a captured tree's Vite serving graph at its checkpoint parent.

    ``static/vite`` is rebuilt output: a task worktree's build records its own
    ``node_modules`` depth and moves content hashes on every source change.
    Staging that graph would put checkout-local bytes in the task delta, where
    they can only conflict with the receiving checkout's build. The landing
    rebuilds the graph from the merged sources (``frontend_refresh``), so the
    delta carries the parent's graph and never a workspace build.
    """
    from lib.project_mod.generated_integration import VITE_GRAPH_ROOT
    current = [path for path in git(
        ['ls-files', '-z', '--', VITE_GRAPH_ROOT], env=env).stdout.split('\0') if path]
    entries = {}
    if parent:
        for record in git(['ls-tree', '-r', '-z', parent, '--',
                           VITE_GRAPH_ROOT]).stdout.split('\0'):
            if not record:
                continue
            meta, path = record.split('\t', 1)
            mode, kind, oid = meta.split()
            if kind != 'blob' or mode not in ('100644', '100755', '120000'):
                raise IntegrationError(
                    f'Checkpoint Vite graph has an unsupported entry: {path}')
            entries[path] = (mode, oid)
    if not current and not entries:
        return
    if not parent:
        git(['update-index', '--force-remove', '-z', '--stdin'], env=env,
            input_text=''.join(path + '\0' for path in current))
        return
    zero = '0' * len(parent)
    records = [f'{entries[path][0]} {entries[path][1]}\t{path}\0' if path in entries
               else f'0 {zero}\t{path}\0'
               for path in sorted(set(current) | set(entries))]
    git(['update-index', '-z', '--index-info'], env=env, input_text=''.join(records))


def _alternate_index_tree(workspace: Path, parent: str, index_path: str, *,
                          cancel=None, progress=None,
                          withheld: list[str] | None = None,
                          publication_bound: bool = False) -> str:
    """Stage working bytes into a private index; never write the writer's index.

    Every command scales with the tree and the volume, so each runs under the
    snapshot stall window instead of a wall-clock deadline, and ``progress()``
    runs whenever one is observed executing. The writer's index
    is only read: ``ls-files`` never writes it, and paths are validated against
    the private index because porcelain ``diff`` rewrites the index it reads
    whenever it meets stat-only changes. In a Tofu-managed repository the
    content policy decides first: untracked paths it never versions are left
    unread and appended to ``withheld``, because Git then holds no copy of them.
    """
    from lib.project_mod.managed_repository import (
        checkpoint_credential_patterns, excludes_file, unversioned_paths)
    env = {'GIT_INDEX_FILE': index_path}

    def git(args: list[str], **kwargs) -> subprocess.CompletedProcess[str]:
        return _git(workspace, args, check=True, cancel=cancel,
                    stall_seconds=GIT_STALL_SECONDS, progress=progress, **kwargs)

    # Reset membership on each observation: a previously untracked file must
    # not stay privately tracked after ignore rules change in the source.
    # Single-tree merge still replaces membership, but carries stat data for
    # matching entries. Plain read-tree drops it and makes every observation
    # rehash the entire tracked tree (especially expensive on network volumes);
    # for the same reason a first observation starts from the writer's stat
    # cache instead of an empty index.
    # -i confines merging to this disposable index: source bytes may change
    # between observations and are never checkout/update targets here.
    with measure_task_startup('workspace_index_seed'):
        if git(['ls-files', '-u']).stdout:
            raise IntegrationError('Unresolved writer index conflicts; checkpoint refused')
        if parent and not os.path.exists(index_path):
            _borrow_index_stat_cache(workspace, index_path, cancel=cancel, progress=progress)
        git(['read-tree', '-m', '-i', parent] if parent else ['read-tree', '--empty'], env=env)
    # ``add -A`` is the observation's only staging walk. A managed repository's
    # content policy lists untracked paths first, so bulky data is withheld
    # unread ("Staging withholds what the content policy never versions" in
    # docs/modules/project_integration.md). Validation then reads the private
    # index, which already holds every added, modified and newly untracked
    # path; repeating diff/ls-files --others would lstat the whole tree twice
    # more. A refused capture leaves only unreferenced loose objects, which
    # ordinary Git GC reclaims.
    with measure_task_startup('workspace_index_add'):
        unversioned = unversioned_paths(
            workspace, lambda args: git(args, env=env, binary=True).stdout)
        patterns = checkpoint_credential_patterns(
            lambda args: _git(workspace, args, cancel=cancel,
                              stall_seconds=GIT_STALL_SECONDS).stdout)
        with excludes_file(unversioned, patterns) as excludes:
            git(['add', '-A', '--', '.'], env=env, excludes_file=excludes)
        _restore_parent_vite_graph(git, env, parent)
    if unversioned:
        logger.info('[Integration] staging %s withheld %d untracked path(s) its content '
                    'policy never versions: %s', workspace, len(unversioned),
                    ', '.join(unversioned[:8]))
        if withheld is not None:
            withheld.extend(unversioned)
    with measure_task_startup('workspace_index_validate'):
        staged = (git(['diff', '--cached', '--name-only', '--diff-filter=ACMRT', '-z', parent],
                      env=env).stdout
                  if parent else git(['ls-files', '-z'], env=env).stdout)
        forbidden = _forbidden_checkpoint_paths(
            [p for p in staged.split('\0') if p], publication_bound=publication_bound)
        if forbidden:
            raise IntegrationError('Checkpoint contains forbidden dependency/generated/runtime paths: ' + ', '.join(forbidden))
    with measure_task_startup('workspace_index_tree'):
        return git(['write-tree'], env=env).stdout.strip()


def _checkpoint_tree(workspace: Path, parent: str, tree: str, task_id: str, *,
                     reuse_commit: str = '') -> str:
    """Create one immutable checkpoint only after its tree is accepted."""
    if parent and tree == _rev(workspace, parent + '^{tree}'):
        return parent
    if (reuse_commit and _rev(workspace, reuse_commit + '^{tree}') == tree
            and _rev(workspace, reuse_commit + '^') == parent):
        return reuse_commit
    return _git(workspace, [
        'commit-tree', tree, *(['-p', parent] if parent else []), '-m',
        f'Tofu checkpoint: {task_id}',
    ], env={'GIT_AUTHOR_NAME': 'Tofu Integration',
            'GIT_AUTHOR_EMAIL': 'integration@tofu.local',
            'GIT_COMMITTER_NAME': 'Tofu Integration',
            'GIT_COMMITTER_EMAIL': 'integration@tofu.local'}, check=True,
        stall_seconds=GIT_STALL_SECONDS).stdout.strip()


def _alternate_index_checkpoint(workspace: Path, parent: str, task_id: str, *,
                                reuse_commit: str = '', cancel=None,
                                publication_bound: bool = False) -> str:
    with tempfile.TemporaryDirectory(prefix='tofu-index-') as directory:
        tree = _alternate_index_tree(workspace, parent, str(Path(directory) / 'index'),
                                     cancel=cancel, publication_bound=publication_bound)
        return _checkpoint_tree(workspace, parent, tree, task_id, reuse_commit=reuse_commit)


def _task_input_checkpoint(root: Path, parent: str, task_id: str, cancel, *,
                           source_ref: str = '', progress=None) -> tuple[str, str]:
    """Freeze one observation of the source's content as the task's input.

    One working-tree walk (owner decision 2026-11-11, speed first): a writer
    editing several files during that walk can leave the input holding part of
    its edit. The task's own delta is still taken against this exact input, so
    delivery never applies or reverts the other writer's change. Ref movement
    does not invalidate accepted working bytes. Accepted input pins the
    selected branch's committed baseline, so concurrent commits are not
    misattributed as borrowed dirty edits. Private index and lock files retire
    on every exit path.
    """
    with tempfile.TemporaryDirectory(prefix='tofu-input-') as directory:
        index_path = str(Path(directory) / 'index')

        def checkpoint(tree):
            baseline = _rev(root, source_ref) if source_ref else parent
            if source_ref and parent and not baseline:
                raise IntegrationError('Selected source branch disappeared during workspace snapshot')
            if cancel.is_set():
                raise IntegrationError('Task cancelled during workspace snapshot')
            with measure_task_startup('workspace_snapshot_commit'):
                return _checkpoint_tree(root, baseline, tree, task_id), baseline

        def capture():
            if cancel.is_set():
                raise IntegrationError('Task cancelled before workspace admission')
            seed = _rev(root, 'HEAD')
            tree = _alternate_index_tree(root, seed, index_path, cancel=cancel,
                                         progress=progress)
            if cancel.is_set():
                raise IntegrationError('Task cancelled during workspace snapshot')
            return tree

        # A clean source captures exactly HEAD's tree, so cleanliness needs no
        # separate status walk.
        return checkpoint(capture())


def record_working_tree(project_path: str, *, message: str) -> str:
    """Commit a canonical checkout's current contents on its branch; '' when HEAD holds them.

    One capture of tracked and nonignored untracked files, exactly what a task
    input captured, becomes a commit on the checked-out branch, published the
    way a delivery commit is (``linear_git_checkpoint.publish_commit``): the
    branch moves by compare-and-swap, index entries still at the old version
    follow it, entries someone staged differently are kept, and no working
    file is written. A repository whose Workers start from its branch (owner
    decision 2026-11-12) needs this once to adopt what its working tree
    accumulated, and a Tofu-managed folder at each delegation, because nobody
    commits there. Raises IntegrationError when the checkout has no branch, or
    its index, branch or a Git operation is busy; nothing moved then. Callers
    hold repository admission.
    """
    from lib.linear_git_checkpoint import LinearCheckpointError, publish_commit
    from lib.project_mod.tool_admission import Cancellation
    root = _repo_root(project_path)
    branch = _git(root, ['symbolic-ref', '-q', 'HEAD'],
                  stall_seconds=GIT_STALL_SECONDS).stdout.strip()
    head = _rev(root, branch) if branch.startswith('refs/heads/') else ''
    if not head:
        raise IntegrationError(f'{root} has no committed branch to record its contents on')
    snapshot, baseline = _task_input_checkpoint(root, head, message, Cancellation(),
                                                source_ref=branch)
    if snapshot == baseline:
        return ''
    try:
        published = publish_commit(root, branch_ref=branch, base_sha=baseline,
                                   target_sha=snapshot, reflog=f'tofu: {message}')
    except LinearCheckpointError as error:
        raise IntegrationError(str(error)) from error
    if published is None:
        raise IntegrationError(f'{root} is busy (its index, branch or a Git operation), '
                               'so its contents were not recorded')
    logger.info('[Integration] recorded the working tree of %s as %s on %s', root,
                _short(snapshot), branch)
    return snapshot


def checkpoint_workspace(
    project_path: str, task_id: str, *, user_id: int, cancel=None,
) -> dict[str, Any]:
    """Capture the checkout's working bytes as the work item's next checkpoint.

    The capture is volume-proportional Git without a deadline, so the calling
    tool's ``cancel`` (a Stop) retires it and every admission wait; nothing is
    published then.
    """
    owner_user_id = _require_user_id(user_id)
    root = _repo_root(project_path)
    root_s = str(root)
    task_id = str(task_id or '').strip()
    from lib.project_mod.workspace_lease import workspace_write_lease
    selected = _state.get_workspace(root_s, task_id, user_id=owner_user_id)
    destination = Path(selected['workspace_path'])
    # Destination admission keeps discard/reclamation from removing the source
    # while its private index is captured. Only shared ref/row commits need the
    # repository-wide lock; never hold it across a whole working-tree walk.
    with _destination_lock(destination, cancel=cancel), workspace_write_lease(destination):
        row = _state.get_workspace(root_s, task_id, user_id=owner_user_id)
        if row['workspace_path'] != selected['workspace_path']:
            raise IntegrationError('Workspace binding changed during checkpoint')
        if row['state'] in {'ready', 'integrating'}:
            raise IntegrationError(
                'The submitted checkpoint is immutable while it is in the integration queue')
        if row['state'] in {'discarded', 'merged'}:
            raise IntegrationError(
                f"The workspace is {row['state']}; register a new isolated "
                'work item instead of resurrecting a terminal integration record')
        workspace = Path(row['workspace_path'])
        if not workspace.exists():
            raise IntegrationError(f'Workspace is missing: {workspace}')
        workspace_head = _rev(workspace, 'HEAD')
        recorded_base = str(row['base_sha'] or '')
        recorded_checkpoint = str(row['checkpoint_sha'] or '')
        # A repair task may explicitly rebase/reset the writer checkout onto
        # the latest candidate before editing.  The old implementation always
        # preferred checkpoint_sha, so the new checkpoint stayed on the stale
        # parent chain and deterministically reproduced the same conflict.
        # Treat a moved writer HEAD as an explicit re-anchor while retaining
        # chained checkpoints when HEAD has not moved.
        reanchored = bool(
            workspace_head
            and workspace_head not in {recorded_base, recorded_checkpoint})
        repair = reanchored and row['state'] in {'quarantined', 'failed'}
        if repair:
            # The private capture below must not hold shared publication admission.
            with _repo_lock(root_s, cancel=cancel):
                candidate, _stable = _ensure_refs(root)
                ancestor = _git(
                    root,
                    ['merge-base', '--is-ancestor', candidate, workspace_head],
                ).returncode == 0
            if not ancestor:
                raise IntegrationError(
                    'Repair workspace HEAD does not include the latest candidate; '
                    'rebase or reset the isolated worktree onto candidate before '
                    'checkpointing the repair')
        parent = (
            workspace_head if reanchored
            else recorded_checkpoint or recorded_base or workspace_head)
        # A project-dispatch workspace is a publication candidate: refuse the
        # credential names the publication fence rejects, so capture cannot mint
        # a checkpoint that would be held forever. An ordinary task capture keeps
        # them available to semantic_gate_paths.
        from lib.project_dispatch.admission import KEY as dispatch_admission
        publication_bound = dispatch_admission in (row.get('origin') or {})
        checkpoint = _alternate_index_checkpoint(
            workspace, parent, task_id, cancel=cancel, publication_bound=publication_bound)
        with _repo_lock(root_s, cancel=cancel):
            latest = _state.get_workspace(root_s, task_id, user_id=owner_user_id)
            # The terminal delivery intent lives in origin, not base/checkpoint
            # SHA fields: never commit a stale capture over a changed outcome.
            if latest != row:
                raise IntegrationError('Workspace changed during checkpoint capture; retry')
            if repair and _git(
                    root, ['merge-base', '--is-ancestor', _rev(root, _CANDIDATE_REF),
                           workspace_head]).returncode != 0:
                raise IntegrationError(
                    'Candidate advanced during repair checkpoint; rebase onto the latest candidate '
                    'and retry')
            _git(
                root,
                ['update-ref', _checkpoint_ref(owner_user_id, task_id), checkpoint],
                check=True, stall_seconds=GIT_STALL_SECONDS,
            )
            _state.save_checkpoint(
                user_id=owner_user_id, project_root=root_s, task_id=task_id,
                checkpoint_sha=checkpoint,
                base_sha=parent if reanchored else '', now=_now())
            if reanchored:
                _set_meta(
                    root_s, task_id,
                    {'conflict_files': [], 'repair_base_sha': parent},
                    user_id=owner_user_id,
                )
    _push(root_s, user_id=owner_user_id)
    return {'ok': True, 'workId': task_id, 'checkpointSha': checkpoint,
            'checkpointRef': _checkpoint_ref(owner_user_id, task_id),
            'state': 'checkpointed', 'reanchored': reanchored}


def submit_workspace(
    project_path: str, task_id: str, *, user_id: int, cancel=None,
) -> dict[str, Any]:
    owner_user_id = _require_user_id(user_id)
    result = checkpoint_workspace(
        project_path, task_id, user_id=owner_user_id, cancel=cancel)
    root = _repo_root(project_path)
    now = _now()
    _state.submit_checkpoint(
        user_id=owner_user_id, project_root=str(root), task_id=task_id, now=now)
    _start_or_wake_worker()
    _push(str(root), user_id=owner_user_id)
    result['state'] = 'ready'
    return result


def retry_workspace(
    project_path: str, task_id: str, *, user_id: int,
) -> dict[str, Any]:
    owner_user_id = _require_user_id(user_id)
    root = _repo_root(project_path)
    row = _state.get_workspace(str(root), task_id, user_id=owner_user_id)
    if (row.get('origin') or {}).get('executionMode') == 'isolated-task':
        from lib.project_mod.delivery import retry_task_delivery
        return retry_task_delivery(str(root), task_id, user_id=owner_user_id)
    now = _now()
    _state.retry_checkpoint(
        user_id=owner_user_id, project_root=str(root), task_id=task_id, now=now)
    _start_or_wake_worker()
    _push(str(root), user_id=owner_user_id)
    return {'ok': True, 'workId': task_id, 'state': 'ready'}

def discard_workspace(
    project_path: str, task_id: str, *, user_id: int,
) -> dict[str, Any]:
    """Human discard — the terminal park for a row the queue must skip.

    The Git refs (checkpoint / quarantine) are deliberately kept: discard is a
    queue decision, not data destruction. A checkout on the data volume keeps
    its directory. A checkout on a local volume, which Tofu must be able to
    reclaim, is removed once Git holds everything in it
    (``_retire_discarded_checkout``).
    """
    owner_user_id = _require_user_id(user_id)
    root = _repo_root(project_path)
    now = _now()
    registered = _state.find_workspace(str(root), task_id, user_id=owner_user_id)
    # Admit the checkout the row names, not a path rebuilt from today's
    # placement. Unregistered, a creation of this task may be in flight there.
    destination = (Path(registered['workspace_path']) if registered is not None
                   else _task_destination(root, owner_user_id, task_id))
    # Revocation and publication use the same cross-process admission. A
    # discard cannot land between the final checkpoint fence and git apply.
    with _destination_lock(destination):
        with _repo_lock(str(root)):
            _state.discard_workspace(
                user_id=owner_user_id, project_root=str(root), task_id=task_id, now=now)
        _retire_discarded_checkout(root, task_id, owner_user_id, admitted=destination)
    _push(str(root), user_id=owner_user_id)
    return {'ok': True, 'workId': task_id, 'state': 'discarded'}


def retire_discarded_checkout(project_path: str, task_id: str, *, user_id: int) -> str:
    """Remove a discarded local checkout whose last attempt has settled."""
    owner = _require_user_id(user_id)
    return _retire_discarded_checkout(_repo_root(project_path), task_id, owner)


def _retire_discarded_checkout(root: Path, task_id: str, owner: int, *,
                               admitted: Path | None = None) -> str:
    """Retire a discarded checkout from its local volume once Git holds all it contains.

    Its work in progress is saved first; the checkout goes only when that
    commit accounts for everything in it besides ignored files
    (``task_delta_delivery.checkout_reconstructible``): a third staged version
    keeps it. An attempt still working in it
    keeps it too; that attempt's settlement retires it. A retired checkout
    becomes a spare for the next task (``task_spares.recycle``) or is removed,
    lock and registration included. ``admitted`` is the registered path whose
    destination admission the caller already holds. Returns ``removed``,
    ``kept``, or '' when nothing applies.
    """
    row = _state.find_workspace(str(root), task_id, user_id=owner)
    if row is None or row['state'] != 'discarded' or not row.get('managed'):
        return ''
    # A detached background command may still need its checkout and task
    # scratch. A later delivery pass or explicit retire call reclaims them
    # once the command has actually exited; parent settlement is not proof.
    from lib.tasks_pkg.background_commands import task_has_running_commands
    if task_has_running_commands(task_id=task_id, user_id=owner):
        return 'kept'
    workspace = Path(row['workspace_path'])
    if not _is_local_checkout(workspace) or not (workspace / '.git').is_file():
        return ''
    if admitted is not None and workspace != admitted:
        return 'kept'
    from lib.tasks_pkg.workspace_delivery import RESTART_INTERRUPTED
    receipt = (row.get('origin') or {}).get('delivery') or {}
    if receipt.get('state') == 'working' and receipt.get('taskOutcome') != RESTART_INTERRUPTED:
        return 'kept'
    try:
        wip = save_workspace_wip(str(root), task_id, user_id=owner)
        from lib.project_mod.task_delta_delivery import checkout_reconstructible
        if not wip or not checkout_reconstructible(root, workspace, wip):
            logger.info('[Integration] discarded checkout keeps content Git does not hold: %s',
                        workspace)
            return 'kept'
        from lib.project_mod import task_spares
        if not task_spares.recycle(root, workspace, lifecycle_owned=admitted is not None):
            _remove_controlled_worktree(root, workspace, lifecycle_owned=admitted is not None)
        task_spares.retire_scratch(workspace, task_id=task_id, user_id=owner)
    except Exception as error:
        logger.warning('[Integration] discarded checkout retained %s: %s', workspace, error)
        return 'kept'
    if workspace.exists():
        return 'kept'
    try:
        _record_event(str(root), task_id, 'checkout_removed',
                      f'Removed discarded checkout {workspace}; its work is at {_short(wip)}',
                      {'path': str(workspace), 'wipSha': wip}, user_id=owner)
    except Exception as error:
        logger.warning('[Integration] checkout_removed event not recorded task=%s: %s',
                       task_id, error)
    return 'removed'


def _set_meta(
    project_root: str, task_id: str, patch: dict[str, Any], *, user_id: int,
) -> None:
    """Best-effort origin-metadata merge — never raises into a caller."""
    try:
        _state.set_workspace_meta(
            user_id=_require_user_id(user_id), project_root=project_root,
            task_id=task_id,
            patch=patch, now=_now())
    except Exception as exc:
        # A transient storage error here silently drops conflict_files /
        # submitSummary / checkpoint notes — the reviewer and the dispatcher
        # then act on an empty origin document.  Loud, not debug.
        logger.warning('[Integration] set_meta failed for %s: %s', task_id, exc)


_CONFLICT_IN_FILE_RE = re.compile(r'merge conflict in (.+)', re.IGNORECASE)


def _conflict_files_from(text: str) -> list[str]:
    """Extract conflicting file paths from merge output (git merge stderr or
    merge-tree detail). Best-effort; an empty list just means 'unparsed'."""
    files: list[str] = []
    for line in (text or '').splitlines():
        match = _CONFLICT_IN_FILE_RE.search(line)
        if match:
            path = match.group(1).strip().strip('"').rstrip('.')
            if path and path not in files:
                files.append(path)
    return files[:64]


def _gate_argv(configured_command: str, old: str, target: str, workspace: Path | None = None) -> list[str]:
    """Parse one direct command and expand safe SHA placeholders.

    No shell is involved. ``{base}`` and ``{target}`` let a repository-owned
    test selector inspect the exact candidate delta without command
    substitution or environment-dependent quoting.
    """
    return [
        token.replace('{base}', old).replace('{target}', target).replace('{workspace}', str(workspace or ''))
        for token in shlex.split(configured_command)
    ]


def _gate_commands(root: Path, old: str, target: str,
                   configured_command: str = '', *, verification_directory: str = '.',
                   verification_source: str | None = None,
                   evidence_out: dict | None = None) -> tuple[bool, str]:
    observations = {}
    if evidence_out is not None:
        evidence_out.clear()
    passed, detail = _evaluate_gate_commands(root, old, target, configured_command,
        verification_directory=verification_directory, verification_source=verification_source,
        observations=observations)
    if evidence_out is not None:
        from lib.project_mod.delivery_acceptance import gate_record
        tree = _git(root, ['rev-parse', '--verify', target + '^{tree}'], check=True,
                    stall_seconds=GIT_STALL_SECONDS).stdout.strip()
        evidence_out.update(gate_record(base=old, target=target, tree=tree,
            command=configured_command, passed=passed, observed_at=int(_now() * 1000),
            observations=observations))
    return passed, detail


def _evaluate_gate_commands(root: Path, old: str, target: str,
                   configured_command: str = '', *, verification_directory: str = '.',
                   verification_source: str | None = None, observations: dict) -> tuple[bool, str]:
    try:
        selected_policy = select_gate_commands(root)
    except GatePolicyError as error:
        return False, str(error)
    diff_check = _git(root, ['diff', '--check', old, target])
    if diff_check.returncode != 0:
        return False, (diff_check.stdout or diff_check.stderr).strip()[:3000]

    status_cp = _git(
        root,
        ['diff', '--name-status', '--find-renames',
         '--diff-filter=ACMRD', '-z', old, target],
        check=True)
    tokens = [token for token in status_cp.stdout.split('\0') if token]
    changed_entries: list[tuple[str, list[str]]] = []
    index = 0
    while index < len(tokens):
        status = tokens[index]
        index += 1
        path_count = 2 if status[:1] in {'R', 'C'} else 1
        paths = tokens[index:index + path_count]
        if len(paths) != path_count:
            return False, 'Git returned a malformed name-status gate payload'
        index += path_count
        changed_entries.append((status[:1], paths))
    all_changed = [
        path for _status, paths in changed_entries for path in paths
    ]
    # Existing forbidden artifacts must be removable. Reject every added or
    # modified destination, but allow a pure deletion (and a rename out of a
    # forbidden tree) so historical debt cannot become permanent.
    forbidden_candidates = [
        paths[-1] for status, paths in changed_entries if status != 'D'
    ]
    forbidden = _forbidden_checkpoint_paths(forbidden_candidates)
    if forbidden:
        return False, (
            'Checkpoint contains forbidden dependency/generated/runtime paths: '
            + ', '.join(forbidden))
    project_gate_files = semantic_gate_paths(all_changed)
    if project_gate_files and not configured_command:
        return False, (
            'Project integration tests are required for semantic code/config '
            'changes; configure local tofu.integrationTestCommand or scoped TOFU_INTEGRATION_TEST_CMD. Changed: '
            + ', '.join(project_gate_files[:64]))

    names_cp = _git(root, ['diff', '--name-only', '--diff-filter=ACMR', '-z', old, target],
                    check=True)
    changed = [name for name in names_cp.stdout.split('\0') if name]
    python_files = [name for name in changed if name.endswith('.py')]
    js_files = [name for name in changed if name.endswith(('.js', '.mjs', '.cjs'))]
    json_files = [name for name in changed if name.endswith('.json')]
    if not python_files and not js_files and not json_files and not configured_command:
        return True, ''

    gate_parent = _checkout_root(root, target) / '.gates'
    gate_parent.mkdir(parents=True, exist_ok=True)
    temp_path = Path(tempfile.mkdtemp(prefix='gate-', dir=str(gate_parent)))
    # `worktree add` requires the destination not to exist.
    temp_path.rmdir()
    try:
        # Gates inspect the immutable target, never repository hook output.
        cp = _git(root, ['-c', 'core.hooksPath=/dev/null', 'worktree', 'add', '--detach', str(temp_path), target],
                  timeout=90.0)
        if cp.returncode != 0:
            return False, (cp.stderr or cp.stdout).strip()[:3000]
        if python_files:
            cp = subprocess.run(
            [sys.executable, '-m', 'py_compile', '--', *python_files],
                cwd=str(temp_path), text=True, stdout=subprocess.PIPE,
                stderr=subprocess.PIPE, timeout=120.0, check=False,
            )
            if cp.returncode != 0:
                return False, (cp.stderr or cp.stdout).strip()[:3000]
        from lib.tools.process_environment import node_executable
        node_bin = node_executable() if js_files else None
        if js_files and node_bin:
            for name in js_files:
                input_type = (
                    'commonjs' if name.lower().endswith('.cjs') else 'module'
                )
                cp = subprocess.run(
                    [node_bin, f'--input-type={input_type}', '--check'],
                    cwd=str(temp_path), text=True,
                    input=(temp_path / name).read_text(encoding='utf-8'),
                    stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                    timeout=30.0, check=False,
                )
                if cp.returncode != 0:
                    detail = (cp.stderr or cp.stdout).strip()[:2800]
                    return False, f'{name}: {detail}'
        for name in json_files:
            cp = subprocess.run(
                [sys.executable, '-m', 'json.tool', name],
                cwd=str(temp_path), text=True, stdout=subprocess.DEVNULL,
                stderr=subprocess.PIPE, timeout=30.0, check=False,
            )
            if cp.returncode != 0:
                return False, (cp.stderr or '').strip()[:3000]
        observations['builtin'] = 'passed'
        if configured_command:
            from lib.project_mod.workspace_runtime import prepare_workspace_runtime
            prepare_workspace_runtime(verification_source or str(root), str(temp_path))
            command = _gate_argv(configured_command, old, target, temp_path)
            if not command:
                return False, 'Configured gate command is empty'
            gate_directory = (temp_path / verification_directory).resolve()
            if not gate_directory.is_relative_to(temp_path.resolve()):
                return False, 'Verification directory escapes the immutable workspace'
            from lib.project_mod.run_command import _get_cmd_env
            gate_env = _get_cmd_env(str(gate_directory), project_root=str(temp_path))
            gate_env = {key: value for key, value in gate_env.items()
                        if not key.upper().startswith('GIT_')}
            gate_env.update({
                'TOFU_INTEGRATION_GATE_BASE_SHA': old,
                'TOFU_INTEGRATION_GATE_TARGET_SHA': target,
            })
            observations['project_command'] = 'unknown'
            cp = subprocess.run(
                command, cwd=str(gate_directory), text=True,
                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                timeout=_env_float('TOFU_INTEGRATION_TEST_TIMEOUT', 600.0),
                env=gate_env, check=False,
            )
            observations['project_command'] = 'passed' if cp.returncode == 0 else 'failed'
            if cp.returncode != 0:
                output = '\n'.join(part for part in [cp.stdout, cp.stderr] if part)
                return False, output.strip()[-3000:]
        # A successful command cannot attest the original candidate if it
        # changed tracked input bytes in its private validation checkout.
        if _git(temp_path, ['diff', '--quiet', target, '--']).returncode != 0:
            return False, 'Verification changed candidate source files'
        try:
            if select_gate_commands(root) != selected_policy:
                return False, 'Git gate policy changed during verification'
        except GatePolicyError as error:
            return False, str(error)
        return True, ''
    except subprocess.TimeoutExpired as exc:
        logger.debug('[Integration] scratch gate timed out: %s', exc)
        return False, 'integration_gate_timeout: ' + str(exc)
    except (OSError, UnicodeError, ValueError, subprocess.CalledProcessError) as exc:
        logger.debug('[Integration] scratch gate execution failed: %s', exc)
        return False, str(exc)
    finally:
        _remove_controlled_worktree(root, temp_path)


def _remove_controlled_worktree(root: Path, path: Path, *, lifecycle_owned=False) -> None:
    # Rollback already owns this destination. Other cleanup is opportunistic,
    # never racing an in-flight checkout or waiting with repo admission held.
    admission = (contextlib.nullcontext() if lifecycle_owned
                 else _destination_lock(path, wait=False))
    try:
        with admission:
            _remove_controlled_worktree_owned(root, path)
    except BlockingIOError:
        logger.info('[Integration] materializing checkout retained during retirement: %s', path)


def _remove_controlled_worktree_owned(root: Path, path: Path) -> None:
    """Remove only a scratch/managed path owned by this control plane.

    Git 2.11 has no ``worktree remove``.  The fallback used here was previously
    validated on this project's DolphinFS mount: delete the controlled checkout
    and then prune its missing administrative entry.  Arbitrary registered
    external worktrees never flow through this helper. A local checkout is
    locked against pruning, so removal forces past its lock, and the fallback
    unlocks it before the prune drops its entry. A successful ``worktree
    remove`` has already dropped its own entry; pruning then would only reread
    every other registration on the project volume.
    """
    try:
        resolved = path.resolve()
        controlled = any(resolved.is_relative_to(controlled_root) and resolved != controlled_root
                         for controlled_root in _controlled_workspace_roots())
    except (OSError, ValueError):
        controlled = False
    if not controlled:
        logger.error('[Integration] refused to remove uncontrolled path %s', path)
        return
    from lib.project_mod.workspace_lease import WorkspaceBusyError, workspace_claims_lease
    try:
        with workspace_claims_lease([('metadata', root), ('tree', path)], timeout=0.0):
            cp = _git(root, ['worktree', 'remove', '--force', '--force', str(path)],
                      timeout=60.0)
            if cp.returncode != 0 and path.exists():
                for attempt in range(5):
                    try:
                        shutil.rmtree(path)
                        break
                    except FileNotFoundError as exc:
                        logger.debug('[Integration] scratch worktree already removed: %s', exc)
                        break
                    except OSError:
                        if attempt == 4:
                            logger.warning('[Integration] could not remove scratch worktree %s', path)
                            break
                        time.sleep(0.1 * (attempt + 1))
            if cp.returncode != 0:
                _git(root, ['worktree', 'unlock', str(path)], timeout=60.0)
                _git(root, ['worktree', 'prune'], timeout=60.0)
    except WorkspaceBusyError:
        # Cleanup is optional. Retain the reconstructible checkout rather than
        # deleting a descendant while another cooperative operation owns it.
        logger.info('[Integration] active checkout retained during retirement: %s', path)


def _scratch_merge(root: Path, candidate: str, checkpoint: str,
                   task_id: str) -> tuple[str, str]:
    """Git-2.11-compatible real 3-way merge in a throwaway worktree."""
    merge_parent = _checkout_root(root, candidate) / '.merges'
    merge_parent.mkdir(parents=True, exist_ok=True)
    temp_path = Path(tempfile.mkdtemp(prefix='merge-', dir=str(merge_parent)))
    temp_path.rmdir()
    env = {
        'GIT_AUTHOR_NAME': 'Tofu Integration',
        'GIT_AUTHOR_EMAIL': 'integration@tofu.local',
        'GIT_COMMITTER_NAME': 'Tofu Integration',
        'GIT_COMMITTER_EMAIL': 'integration@tofu.local',
    }
    try:
        cp = _git(root, ['worktree', 'add', '--detach', str(temp_path), candidate],
                  timeout=90.0)
        if cp.returncode != 0:
            return '', (cp.stderr or cp.stdout).strip()[:3000]
        cp = _git(temp_path, [
            'merge', '--no-ff', '--no-edit', '--no-verify',
            '-m', f'Tofu integration: {task_id}', checkpoint,
        ], env=env, timeout=120.0)
        if cp.returncode != 0:
            detail = (cp.stderr or cp.stdout or 'Git reported a content conflict').strip()
            _git(temp_path, ['merge', '--abort'])
            return '', detail[:3000]
        return _rev(temp_path, 'HEAD'), ''
    finally:
        _remove_controlled_worktree(root, temp_path)


def _merge_checkpoint(root: Path, candidate: str, checkpoint: str,
                      task_id: str) -> tuple[str, str]:
    if candidate == checkpoint or _git(
            root, ['merge-base', '--is-ancestor', checkpoint, candidate]).returncode == 0:
        return candidate, ''
    if _git(root, ['merge-base', '--is-ancestor', candidate, checkpoint]).returncode == 0:
        return checkpoint, ''
    cp = _git(root, ['merge-tree', '--write-tree', candidate, checkpoint], timeout=90.0)
    lines = (cp.stdout or '').splitlines()
    if _merge_tree_lacks_write_tree(cp):
        return _scratch_merge(root, candidate, checkpoint, task_id)
    if cp.returncode != 0:
        detail = '\n'.join(lines[1:] if len(lines) > 1 else lines)
        detail = detail or cp.stderr or 'Git reported a content conflict'
        return '', detail.strip()[:3000]
    tree = lines[0].strip() if lines else ''
    if not re.fullmatch(r'[0-9a-fA-F]{40,64}', tree):
        return '', (cp.stderr or cp.stdout or 'merge-tree returned no tree').strip()[:3000]
    env = {
        'GIT_AUTHOR_NAME': 'Tofu Integration',
        'GIT_AUTHOR_EMAIL': 'integration@tofu.local',
        'GIT_COMMITTER_NAME': 'Tofu Integration',
        'GIT_COMMITTER_EMAIL': 'integration@tofu.local',
    }
    merged = _git(root, [
        'commit-tree', tree, '-p', candidate, '-p', checkpoint,
        '-m', f'Tofu integration: {task_id}',
    ], env=env, check=True).stdout.strip()
    return merged, ''


def _quarantine(root: Path, row: Mapping[str, Any], reason: str) -> bool:
    owner_user_id = int(row['user_id'])
    checkpoint = row['checkpoint_sha']
    if not _state.quarantine(
            row_id=int(row['id']), reason=reason, now=_now()):
        return False
    if checkpoint:
        _git(
            root,
            ['update-ref', _quarantine_ref(
                owner_user_id, str(row['task_id'])), checkpoint],
            check=True,
        )
    try:
        from lib.conversations.project_brain import record_integration_failure
        record_integration_failure(
            str(root), work_id=str(row['task_id']), reason=reason,
            user_id=owner_user_id)
    except Exception as exc:
        logger.debug('[Integration] Project narrative emit failed: %s', exc)
    # Keep bounded conflict paths for human review of the quarantined package.
    conflict_files = _conflict_files_from(reason)
    if conflict_files:
        _set_meta(
            str(root), str(row['task_id']),
            {'conflict_files': conflict_files}, user_id=owner_user_id)
    return True


def _integrate_row(row: Mapping[str, Any]) -> None:
    root = Path(row['project_root'])
    task_id = row['task_id']
    owner_user_id = int(row['user_id'])
    merged_origin: Mapping[str, Any] | None = None
    changed = False
    delivery_authority = None
    with _repo_lock(str(root)):
        fresh = _state.get_integrating(int(row['id']))
        if fresh is None:
            return

        owner_row = _state.get_workspace(str(root), str(task_id), user_id=owner_user_id)
        delivery_authority = (owner_row.get('origin') or {}).get('delivery') or {}
        if delivery_authority and delivery_authority.get('taskOutcome') != 'completed':
            _quarantine(root, fresh, 'Task has no successful publication authority')
            return
        try:
            checkpoint = task_publication_checkpoint(owner_row)
        except IntegrationError as error:
            _quarantine(root, fresh, str(error))
            _push(str(root), user_id=owner_user_id)
            return
        if not checkpoint or not _rev(root, checkpoint):
            _quarantine(root, fresh, 'Checkpoint commit is missing')
            _push(str(root), user_id=owner_user_id)
            return
        candidate, _stable = _ensure_refs(root)
        try:
            selected_policy = select_gate_commands(root)
            command = selected_policy.integration
        except GatePolicyError as error:
            _quarantine(root, fresh, str(error))
            _push(str(root), user_id=owner_user_id)
            return
        # The system-scoped claim/get_integrating rows deliberately stay
        # narrow and do not join owner metadata. Fetch the owner-scoped row
        # before recording the merged package provenance.
        origin = fresh.get('origin') or owner_row.get('origin') or {}

    # Repository admission linearizes rows and refs, never a merge: two
    # immutable commits are the only inputs here, and the pre-publication
    # revalidation below requeues if either moved meanwhile. A worktree-scale
    # merge (the no-merge-tree fallback materializes one) must not stall task
    # starts or deliveries of the same project.
    target, conflict = _merge_checkpoint(root, candidate, checkpoint, task_id)
    if conflict:
        with _repo_lock(str(root)):
            fresh = _state.get_integrating(int(row['id']))
            if fresh is None:
                return
            owner_row = _state.get_workspace(str(root), str(task_id), user_id=owner_user_id)
            current_origin = owner_row.get('origin') or {}
            if ((current_origin.get('delivery') or {}) != delivery_authority
                    or owner_row['checkpoint_sha'] != fresh['checkpoint_sha']):
                changed = _state.requeue(
                    row_id=int(fresh['id']),
                    error='Delivery authority changed during merge; retrying', now=_now())
            else:
                changed = _quarantine(root, fresh, conflict)
        if changed:
            _push(str(root), user_id=owner_user_id)
        return

    # An immutable target needs no repository admission while it is tested.
    acceptance = {}
    passed, detail = _gate_commands(root, candidate, target, command, evidence_out=acceptance)
    with _repo_lock(str(root)):
        fresh = _state.get_integrating(int(row['id']))
        if fresh is None:
            return
        owner_row = _state.get_workspace(str(root), str(task_id), user_id=owner_user_id)
        current_origin = owner_row.get('origin') or {}
        superseded = (((current_origin.get('delivery') or {}) != delivery_authority
                      or owner_row['checkpoint_sha'] != fresh['checkpoint_sha']))
        if superseded:
            # An explicit delivery retry starts a new checkpoint phase without
            # changing the integrating row. Its pending receipt is the authority.
            changed = _state.requeue(
                row_id=int(fresh['id']),
                error='Delivery authority changed during verification; retrying', now=_now())
        else:
            from lib.project_mod.delivery_acceptance import persist_gate_record
            persist_gate_record(owner_row, acceptance, checkpoint=owner_row['checkpoint_sha'])
            if not passed:
                changed = _quarantine(root, fresh, f'Gate failed:\n{detail}')
            else:
                try:
                    require_unchanged_gates(root, selected_policy)
                except GatePolicyError as error:
                    changed = _quarantine(root, fresh, str(error))
                else:
                    cp = _git(root, ['update-ref', _CANDIDATE_REF, target, candidate])
                    if cp.returncode != 0:
                        # Reverify a new merged result instead of publishing this stale target.
                        changed = _state.requeue(
                            row_id=int(fresh['id']),
                            error='Candidate moved concurrently; retrying', now=_now())
                    else:
                        if _state.mark_merged(
                                row_id=int(fresh['id']), candidate_sha=target, now=_now()):
                            changed = True
                            merged_origin = origin
    if changed:
        _push(str(root), user_id=owner_user_id)
    if merged_origin is not None:
        _record_project_integration_after_merge(
            str(root), str(task_id), owner_user_id)


def _record_project_integration_after_merge(
    project_root: str,
    task_id: str,
    user_id: int,
) -> None:
    """Record the important integration outcome without mutating work state."""
    try:
        from lib.conversations.project_brain import record_integration_success
        record_integration_success(
            project_root, work_id=task_id, user_id=int(user_id))
    except Exception as exc:
        logger.debug(
            '[Integration] success narrative failed work=%s: %s', task_id, exc)


def _claim_next() -> dict | None:
    # One repository transaction recovers abandoned claims, selects an
    # eligible project, and performs the ready→integrating CAS.
    return _state.claim_next(now=_now())


def _peek_ready() -> dict | None:
    """Read-only claimability probe — rides the storage read pool, never the
    single writer lane."""
    return _state.peek_ready(now=_now())


# Idle polls are entirely read-only. The peek reports both claimable ready
# rows and integrating rows past the 660-second recovery horizon, so the full
# claim transaction (recovery sweep + CAS + fsync) runs only when useful.
# The previous periodic write heartbeat could starve user/event writers during
# IO stalls even when no integration work existed.




def _run_integration_row(row: Mapping[str, Any]) -> None:
    """Execute one claimed row; its failure settles it without its siblings."""
    global _WORKER_WAKE_GENERATION
    try:
        _integrate_row(row)
    except Exception as exc:
        logger.exception('[Integration] task %s failed', row['task_id'])
        _state.mark_failed(
            row_id=int(row['id']),
            error=str(exc), now=_now())
        try:
            from lib.conversations.project_brain import record_integration_failure
            record_integration_failure(
                str(row['project_root']), work_id=str(row['task_id']),
                reason=str(exc), user_id=int(row['user_id']))
        except Exception as narrative_exc:
            logger.debug(
                '[Integration] Project narrative emit failed: %s',
                narrative_exc)
        _push(row['project_root'], user_id=int(row['user_id']))
    finally:
        with _WORKER_CONDITION:
            _INFLIGHT_ROWS.pop(int(row['id']), None)
            # A completed row may make its project's next row claimable, and a
            # sibling project's row may have become visible meanwhile.
            _WORKER_WAKE_GENERATION += 1
            _WORKER_CONDITION.notify_all()


def process_ready_once() -> bool:
    row = _claim_next()
    if row is None:
        return False
    _run_integration_row(row)
    return True


def _integration_row_executor():
    global _ROW_EXECUTOR
    with _WORKER_CONDITION:
        if _ROW_EXECUTOR is None:
            from lib.observability import InstrumentedThreadPoolExecutor
            _ROW_EXECUTOR = InstrumentedThreadPoolExecutor(
                max_workers=1, metric_pool='integration-row',
                thread_name_prefix='tofu-integration-row')
        return _ROW_EXECUTOR


def _dispatch_ready_rows() -> bool:
    """Claim every currently eligible row and start it on the shared executor."""
    global _WORKER_WAKE_GENERATION
    executor = _integration_row_executor()
    started = False
    while True:
        row = _claim_next()
        if row is None:
            return started
        row_id = int(row['id'])
        with _WORKER_CONDITION:
            _INFLIGHT_ROWS[row_id] = None
        try:
            future = executor.submit(_run_integration_row, row)
        except BaseException:
            with _WORKER_CONDITION:
                _INFLIGHT_ROWS.pop(row_id, None)
                _WORKER_WAKE_GENERATION += 1
                _WORKER_CONDITION.notify_all()
            raise
        with _WORKER_CONDITION:
            # The row may have finished before its Future was recorded.
            if row_id in _INFLIGHT_ROWS:
                _INFLIGHT_ROWS[row_id] = future
        started = True


def _wait_for_inflight_rows(timeout: float) -> bool:
    deadline = time.monotonic() + max(0.0, float(timeout))
    with _WORKER_CONDITION:
        while _INFLIGHT_ROWS:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return False
            _WORKER_CONDITION.wait(remaining)
        return True


def _autorun_enabled() -> bool:
    return os.environ.get('TOFU_INTEGRATION_AUTORUN', '1').strip().lower() not in {
        '0', 'false', 'no', 'off',
    }


def _idle_poll_bounds() -> tuple[float, float]:
    base = max(0.5, min(30.0, _env_float(
        'TOFU_INTEGRATION_IDLE_POLL_BASE_SECONDS', 3.0)))
    maximum = max(base, min(600.0, _env_float(
        'TOFU_INTEGRATION_IDLE_POLL_MAX_SECONDS', 60.0)))
    return base, maximum


def _next_idle_poll_delay(current: float) -> float:
    base, maximum = _idle_poll_bounds()
    try:
        delay = float(current)
    except (TypeError, ValueError, OverflowError):
        delay = base
    return min(maximum, max(base, delay * 2.0))


def _worker_generation() -> int:
    with _WORKER_CONDITION:
        return _WORKER_WAKE_GENERATION


def _wait_for_worker(
    delay: float,
    observed_generation: int,
    *,
    wake_on_generation: bool,
) -> tuple[bool, bool]:
    """Wait to one deadline without losing a concurrent durable-work signal."""
    deadline = time.monotonic() + max(0.0, float(delay))
    with _WORKER_CONDITION:
        while True:
            if _WORKER_STOP_REQUESTED:
                return False, False
            if (wake_on_generation
                    and _WORKER_WAKE_GENERATION != observed_generation):
                return True, True
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                return True, False
            _WORKER_CONDITION.wait(remaining)


def _worker_loop() -> None:
    global _WORKER
    current_thread = threading.current_thread()
    backoff = 5.0
    idle_delay = _idle_poll_bounds()[0]
    # Boot with a full claim so a crash-interrupted claim from the previous
    # process is considered immediately rather than one cadence later.
    boot_claim_pending = True
    from lib.project_mod import delivery, green_spine, merge_queue
    from lib.storage.commit_events import subscribe_committed_operations
    # Boot recovery resumes every pending receipt. Later passes follow commits
    # observed by this worker's subscription, errors and rows awaiting action.
    delivery.request_workspace_delivery_scan(recovery=True)
    unsubscribe = subscribe_committed_operations(
        delivery.DELIVERY_STATE_OPERATIONS, _delivery_state_committed)
    try:
        while _autorun_enabled():
            observed_generation = _worker_generation()
            try:
                claim_due = boot_claim_pending or _peek_ready() is not None
                boot_claim_pending = False
                progressed = _dispatch_ready_rows() if claim_due else False
                # Row work runs on per-project lanes; this loop only dispatches.
                progressed = delivery.resume_due_workspace_deliveries(lanes=True) or progressed
                # Lane landings are durable intents too: start a repository's
                # queue driver when its branch or shared branch moved.
                progressed = merge_queue.resume_due() or progressed
                # Asynchronous Green Spine: verify landed commits in batches,
                # CAS-advance refs/tofu/verified, and auto-bisect/revert culprits.
                progressed = green_spine.resume_due() or progressed
            except StorageError as exc:
                delivery.request_workspace_delivery_scan(recovery=True)
                logger.warning(
                    '[Integration] storage error in worker loop '
                    '(retryable=%s code=%s): %s',
                    exc.retryable, exc.code, exc)
                keep_running, _woken = _wait_for_worker(
                    backoff, observed_generation, wake_on_generation=False)
                if not keep_running:
                    break
                backoff = min(30.0, backoff * 2.0)
                continue
            except Exception as exc:
                delivery.request_workspace_delivery_scan(recovery=True)
                logger.warning('[Integration] uncaught error in worker loop: %s',
                               exc, exc_info=True)
                keep_running, _woken = _wait_for_worker(
                    backoff, observed_generation, wake_on_generation=False)
                if not keep_running:
                    break
                backoff = min(30.0, backoff * 2.0)
                continue
            backoff = 5.0
            if progressed:
                idle_delay = _idle_poll_bounds()[0]
                continue
            keep_running, work_woke = _wait_for_worker(
                idle_delay, observed_generation, wake_on_generation=True)
            if not keep_running:
                break
            idle_delay = (
                _idle_poll_bounds()[0]
                if work_woke else _next_idle_poll_delay(idle_delay))
    finally:
        unsubscribe()
        with _WORKER_CONDITION:
            if _WORKER is current_thread:
                _WORKER = None
            _WORKER_CONDITION.notify_all()


def notify_workspace_write_released() -> bool:
    """Wake only the existing lifecycle-owned worker; hints grant no authority.

    Release observers never import/start a worker, execute Git or touch storage.
    The worker's own scratch/publication leases cannot keep waking itself, and
    neither can its delivery lanes': a lane that changed a receipt already woke
    the worker through that delivery-state commit, while one that changed
    nothing would only start a pass that requeues its own unchanged rows.
    Cross-process/external writes remain covered by bounded recovery polling.
    """
    delivery = sys.modules.get('lib.project_mod.delivery')
    if delivery is not None and delivery.is_delivery_lane_thread():
        return False
    return _wake_existing_worker()


def _delivery_state_committed(_operation: str) -> None:
    """A delivery-state command committed in this process: rescan, then wake.

    The hint grants nothing; the pass rereads durable receipts. The worker's
    own commits only mark the pass due; its next tick reaches it.
    TODO(enterprise): another process's delivery intent waits for this worker's
    next recovery or due pass; a cross-process commit notice would end that wait.
    """
    from lib.project_mod.delivery import request_workspace_delivery_scan
    request_workspace_delivery_scan()
    _wake_existing_worker()


def _wake_existing_worker() -> bool:
    global _WORKER_WAKE_GENERATION
    with _WORKER_CONDITION:
        worker = _WORKER
        if (not _WORKER_AUTHORITY_ARMED or _WORKER_STOP_REQUESTED
                or worker is None or not worker.is_alive()
                or worker is threading.current_thread()):
            return False
        _WORKER_WAKE_GENERATION += 1
        _WORKER_CONDITION.notify_all()
        return True


def _start_or_wake_worker() -> bool:
    global _WORKER, _WORKER_STOP_REQUESTED, _WORKER_WAKE_GENERATION
    if not _autorun_enabled():
        return False
    with _WORKER_CONDITION:
        # Durable submit/retry may run in an API replica. Only the process whose
        # lifecycle owns CAPABILITY_TASK_WORKERS is allowed to execute Git gates.
        if not _WORKER_AUTHORITY_ARMED:
            return False
        worker = _WORKER
        if worker is not None and worker.is_alive():
            if _WORKER_STOP_REQUESTED:
                return False
            _WORKER_WAKE_GENERATION += 1
            _WORKER_CONDITION.notify_all()
            return True
        _WORKER_STOP_REQUESTED = False
        _WORKER_WAKE_GENERATION += 1
        worker = threading.Thread(
            target=_worker_loop, name='tofu-integration', daemon=True)
        _WORKER = worker
        try:
            worker.start()
        except Exception:
            if _WORKER is worker:
                _WORKER = None
            raise
        _WORKER_CONDITION.notify_all()
        return True


def ensure_worker_started() -> bool:
    global _WORKER_AUTHORITY_ARMED
    # Bootstrap/upgrade the separate control authority once at server start.
    # Read-only status calls can then remain genuinely side-effect free while
    # still seeing rows written by the pre-repository schema.
    _state.initialize_store()
    with _WORKER_CONDITION:
        _WORKER_AUTHORITY_ARMED = True
    return _start_or_wake_worker()


def stop_worker(timeout: float = 2.0) -> bool:
    """Stop the exact integration owner without permitting a duplicate.

    The same budget then joins the owner's delivery lanes; True only when the
    loop and every lane have stopped.
    """
    global _WORKER, _WORKER_STOP_REQUESTED, _WORKER_WAKE_GENERATION
    global _WORKER_AUTHORITY_ARMED
    with _WORKER_CONDITION:
        _WORKER_AUTHORITY_ARMED = False
        worker = _WORKER
        if worker is not None:
            _WORKER_STOP_REQUESTED = True
            _WORKER_WAKE_GENERATION += 1
            _WORKER_CONDITION.notify_all()
    try:
        wait_seconds = max(0.0, float(timeout))
    except (TypeError, ValueError, OverflowError):
        wait_seconds = 2.0
    deadline = time.monotonic() + wait_seconds
    if worker is not None and worker is not threading.current_thread():
        worker.join(wait_seconds)
    stopped = worker is None or not worker.is_alive()
    if stopped and worker is not None:
        with _WORKER_CONDITION:
            if _WORKER is worker:
                _WORKER = None
    rows_stopped = _wait_for_inflight_rows(max(0.0, deadline - time.monotonic()))
    from lib.project_mod import delivery, green_spine, merge_queue
    lanes_stopped = delivery.stop_project_lanes(max(0.0, deadline - time.monotonic()))
    queue_stopped = merge_queue.stop(max(0.0, deadline - time.monotonic()))
    spine_stopped = green_spine.stop(max(0.0, deadline - time.monotonic()))
    return stopped and rows_stopped and lanes_stopped and queue_stopped and spine_stopped


def reconcile_candidate_with_head(
    project_path: str, *, user_id: int,
) -> dict[str, Any]:
    """Merge committed canonical HEAD history into candidate under gates.

    This is the explicit topology-repair verb for a canonical branch that
    advanced independently. It never stages or moves the canonical checkout,
    and it refuses a dirty checkout so visible-but-uncommitted files cannot be
    mistaken for reconciled history.
    """
    owner_user_id = _require_user_id(user_id)
    root = _repo_root(project_path)
    root_s = str(root)
    with _repo_lock(root_s):
        candidate, stable = _ensure_refs(root)
        if _git(
                root,
                ['merge-base', '--is-ancestor', stable, candidate],
        ).returncode != 0:
            raise IntegrationError(
                'Candidate and stable have diverged; repair that topology '
                'before reconciling canonical HEAD')
        dirty = _porcelain(root)
        if dirty['total']:
            raise IntegrationError(
                'Canonical checkout is dirty. Reconcile includes committed '
                'HEAD history only; commit or stash visible changes first')
        head = _rev(root, 'HEAD')
        if not head:
            raise IntegrationError('Canonical HEAD is missing')
        if head == candidate or _git(
                root,
                ['merge-base', '--is-ancestor', head, candidate],
        ).returncode == 0:
            return {
                'ok': True, 'changed': False, 'headSha': head,
                'candidateSha': candidate, 'stableSha': stable,
                'headAlreadyContained': True,
            }

        target, conflict = _merge_checkpoint(
            root, candidate, head, 'canonical-head-reconcile')
        if conflict:
            _record_event(
                root_s, '', 'head_reconcile_failed',
                'Canonical HEAD could not be reconciled into candidate',
                conflict, user_id=owner_user_id)
            _push(root_s, user_id=owner_user_id)
            raise IntegrationError(
                f'Canonical HEAD reconciliation conflicted: {conflict}')
        try:
            selected_policy = select_gate_commands(root)
        except GatePolicyError as error:
            raise IntegrationError(str(error)) from error

    passed, detail = _gate_commands(root, candidate, target, selected_policy.integration)
    if not passed:
        _record_event(
            root_s, '', 'head_reconcile_failed',
            'Canonical HEAD reconciliation gate failed', detail,
            user_id=owner_user_id)
        _push(root_s, user_id=owner_user_id)
        raise IntegrationError(
            f'Canonical HEAD reconciliation gate failed: {detail}')
    with _repo_lock(root_s):
        if _rev(root, 'HEAD') != head:
            raise IntegrationError(
                'Canonical HEAD moved during reconciliation; refresh and retry')
        try:
            require_unchanged_gates(root, selected_policy)
        except GatePolicyError as error:
            raise IntegrationError(str(error)) from error
        cp = _git(root, ['update-ref', _CANDIDATE_REF, target, candidate])
        if cp.returncode != 0:
            raise IntegrationError(
                'Candidate moved concurrently; refresh and retry reconciliation')
        merge_commit = target not in {candidate, head}
        _record_event(
            root_s, '', 'head_reconciled',
            f'Canonical HEAD {_short(head)} reconciled into candidate '
            f'{_short(target)}',
            {'previousCandidate': candidate, 'mergeCommit': merge_commit},
            user_id=owner_user_id)
    _push(root_s, user_id=owner_user_id)
    return {
        'ok': True, 'changed': True, 'headSha': head,
        'previousCandidateSha': candidate, 'candidateSha': target,
        'stableSha': stable, 'mergeCommit': merge_commit,
    }


def promote_stable(
    project_path: str, *, user_id: int,
    acknowledge_head_divergence: bool = False,
) -> dict[str, Any]:
    owner_user_id = _require_user_id(user_id)
    if not isinstance(acknowledge_head_divergence, bool):
        raise IntegrationError('acknowledge_head_divergence must be a boolean')
    root = _repo_root(project_path)
    with _repo_lock(str(root)):
        candidate, stable = _ensure_refs(root)
        if _git(root, ['merge-base', '--is-ancestor', stable, candidate]).returncode != 0:
            raise IntegrationError(
                'Candidate and stable have diverged; stable promotion must be fast-forward')
        head = _rev(root, 'HEAD')
        head_ahead = _git(
            root, ['rev-list', '--count', f'{candidate}..{head}'])
        candidate_ahead_head = _git(
            root, ['rev-list', '--count', f'{head}..{candidate}'])
        try:
            head_ahead_count = int(head_ahead.stdout.strip())
            candidate_ahead_head_count = int(candidate_ahead_head.stdout.strip())
        except (AttributeError, ValueError):
            head_ahead_count = candidate_ahead_head_count = 0
        head_diverged = bool(head_ahead_count and candidate_ahead_head_count)
        if head_diverged and not acknowledge_head_divergence:
            raise IntegrationError(
                'Canonical HEAD and candidate have diverged; promotion does not '
                'update the canonical branch. Refresh, review both histories, '
                'and explicitly acknowledge the divergence to promote stable')
        try:
            selected_policy = select_gate_commands(root)
        except GatePolicyError as error:
            raise IntegrationError(str(error)) from error

    passed, detail = _gate_commands(root, stable, candidate, selected_policy.stable)
    if not passed:
        _record_event(str(root), '', 'promotion_failed',
                      'Stable promotion gate failed', detail,
                      user_id=owner_user_id)
        _push(str(root), user_id=owner_user_id)
        raise IntegrationError(f'Stable promotion gate failed: {detail}')
    with _repo_lock(str(root)):
        if not acknowledge_head_divergence:
            current_head = _rev(root, 'HEAD')
            new_divergence = any(_git(
                root, ['merge-base', '--is-ancestor', first, second]).returncode != 0
                for first, second in ((head, current_head), (current_head, candidate)))
            if new_divergence:
                raise IntegrationError(
                    'Canonical HEAD and candidate have diverged; promotion does not '
                    'update the canonical branch. Refresh, review both histories, '
                    'and explicitly acknowledge the divergence to promote stable')
        try:
            require_unchanged_gates(root, selected_policy)
        except GatePolicyError as error:
            raise IntegrationError(str(error)) from error
        cp = _git(root, ['update-ref', _STABLE_REF, candidate, stable])
        if cp.returncode != 0:
            raise IntegrationError('Stable ref moved concurrently; refresh and retry')
        _record_event(str(root), '', 'promoted',
                      f'Stable promoted to {_short(candidate)}',
                      ({'headDiverged': head_diverged,
                        'headAheadCandidate': head_ahead_count,
                        'candidateAheadHead': candidate_ahead_head_count}
                       if head_diverged else ''),
                      user_id=owner_user_id)
    _push(str(root), user_id=owner_user_id)
    return {
        'ok': True, 'stableSha': candidate, 'candidateSha': candidate,
        'headDiverged': head_diverged,
    }


def _diffstat(root: Path, old: str, new: str, *, cap: int = 200) -> dict[str, Any]:
    """Files-changed summary between two revs — the answer to "what is in
    this checkpoint?" that a bare SHA can never give. Bounded: the file list
    caps at ``cap`` entries while totals always reflect the full diff."""
    if not old or not new or old == new:
        return {'files': [], 'totalFiles': 0, 'adds': 0, 'dels': 0}
    try:
        cp = _git(root, ['diff', '--numstat', old, new], timeout=30.0)
    except IntegrationError:
        # Same degrade-as-empty contract as the returncode!=0 branch and as
        # _porcelain's timedOut degrade: one slow diff (IO-stall-prone
        # mounts) must never take down the whole status endpoint.
        return {'files': [], 'totalFiles': 0, 'adds': 0, 'dels': 0}
    if cp.returncode != 0:
        return {'files': [], 'totalFiles': 0, 'adds': 0, 'dels': 0}
    files: list[dict[str, Any]] = []
    adds = dels = 0
    total = 0
    for line in cp.stdout.splitlines():
        parts = line.split('\t')
        if len(parts) < 3:
            continue
        total += 1
        try:
            a = int(parts[0]) if parts[0] != '-' else 0
            d = int(parts[1]) if parts[1] != '-' else 0
        except ValueError:
            a = d = 0
        adds += a
        dels += d
        if len(files) < cap:
            files.append({'path': parts[-1], 'adds': a, 'dels': d})
    return {'files': files, 'totalFiles': total, 'adds': adds, 'dels': dels}


def prune_worktree_metadata(project_path: str, *, user_id: int) -> dict[str, Any]:
    """Prune Git records whose worktree directories are already missing.

    This never removes a live worktree directory. The explicit UI confirmation
    authorises ``--expire=now`` so already-missing temporary checkouts do not
    linger for Git's default expiry window; active writer directories remain.
    """
    owner_user_id = _require_user_id(user_id)
    root = _repo_root(project_path)
    with _repo_lock(str(root)):
        before_total, before_prunable = _worktree_count(root)
        cp = _git(root, ['worktree', 'prune', '--verbose', '--expire=now'],
                  timeout=90.0)
        if cp.returncode != 0:
            raise IntegrationError((cp.stderr or cp.stdout).strip()[:1000])
        after_total, after_prunable = _worktree_count(root)
        _record_event(
            str(root), '', 'worktrees_pruned',
            f'Pruned {max(0, before_total - after_total)} stale Git worktree records',
            (cp.stderr or cp.stdout).strip(),
            user_id=owner_user_id,
        )
    _push(str(root), user_id=owner_user_id)
    return {
        'ok': True, 'removed': max(0, before_total - after_total),
        'beforePrunable': before_prunable, 'remainingPrunable': after_prunable,
    }


def _porcelain(path: Path, timeout: float = 12.0) -> dict[str, Any]:
    try:
        cp = _git(path, ['status', '--porcelain=v1', '-z', '--untracked-files=normal'],
                  timeout=timeout, check=True)
    except IntegrationError as exc:
        logger.debug('[Integration] status scan failed for %s: %s', path, exc)
        return {'modified': 0, 'deleted': 0, 'untracked': 0, 'total': 0,
                'timedOut': isinstance(exc.__cause__, subprocess.TimeoutExpired),
                'scanned': False, 'error': str(exc)}
    modified = deleted = untracked = 0
    entries = [part for part in cp.stdout.split('\0') if part]
    index = 0
    while index < len(entries):
        entry = entries[index]
        code = entry[:2]
        if code == '??':
            untracked += 1
        elif 'D' in code:
            deleted += 1
        else:
            modified += 1
        # In -z form a rename/copy has a second path entry with no status
        # prefix. It belongs to this record and must not inflate the count.
        index += 2 if ('R' in code or 'C' in code) else 1
    return {'modified': modified, 'deleted': deleted, 'untracked': untracked,
            'total': modified + deleted + untracked, 'timedOut': False,
            'scanned': True}


def _worktree_inventory(root: Path) -> list[dict[str, Any]]:
    cp = _git(root, ['worktree', 'list', '--porcelain'], stall_seconds=GIT_STALL_SECONDS)
    if cp.returncode != 0:
        return []
    blocks = [block for block in cp.stdout.split('\n\n') if block.strip()]
    inventory: list[dict[str, Any]] = []
    for block in blocks:
        item: dict[str, Any] = {
            'path': '', 'head': '', 'branch': '',
            'detached': False, 'prunable': False,
        }
        for line in block.splitlines():
            key, _sep, value = line.partition(' ')
            if key == 'worktree':
                item['path'] = value
            elif key == 'HEAD':
                item['head'] = value
            elif key == 'branch':
                item['branch'] = value.removeprefix('refs/heads/')
            elif key == 'detached':
                item['detached'] = True
            elif key == 'prunable':
                item['prunable'] = True
                item['prunableReason'] = value
        inventory.append(item)
    return inventory


def _worktree_count(root: Path) -> tuple[int, int]:
    inventory = _worktree_inventory(root)
    return len(inventory), sum(1 for item in inventory if item['prunable'])


def _row_payload(row: Mapping[str, Any], *, scan: bool = True) -> dict[str, Any]:
    workspace = Path(row['workspace_path'])
    dirty = (_porcelain(workspace, timeout=4.0) if scan and workspace.exists()
             else {'modified': 0, 'deleted': 0, 'untracked': 0, 'total': 0,
                   'timedOut': False, 'scanned': False})
    origin = row.get('origin') or {}
    checkpoint = row['checkpoint_sha'] or ''
    base = row['base_sha'] or ''
    # The checkpoint's CONTENT summary — "what is in this package?" — computed
    # off the shared object store (never the writer's checkout), so it works
    # even for a deleted worktree. Bounded by the same scan budget as the
    # per-row porcelain scan.
    diffstat = (_diffstat(Path(row['project_root']), base, checkpoint)
                if scan and checkpoint and base else
                {'files': [], 'totalFiles': 0, 'adds': 0, 'dels': 0})
    return {
        'workId': row['task_id'], 'title': row['title'],
        'workspacePath': row['workspace_path'], 'managed': bool(row['managed']),
        'exists': workspace.exists(), 'state': row['state'],
        'baseSha': row['base_sha'], 'checkpointSha': row['checkpoint_sha'],
        'candidateSha': row['candidate_sha'], 'error': row['error'],
        'origin': origin,
        'delivery': dict(origin.get('delivery') or {}),
        'conflictFiles': [str(f) for f in (origin.get('conflict_files') or [])],
        'diffstat': diffstat,
        'dirty': dirty, 'createdAt': _iso(row['created_at']),
        'updatedAt': _iso(row['updated_at']),
    }


def _server_identity(root: Path, candidate: str, stable: str,
                     canonical_clean: bool) -> dict[str, Any]:
    try:
        from lib.boot_identity import BOOT_ID, BOOT_TS, PID, code_fingerprint
        fingerprint = code_fingerprint()
    except Exception as exc:
        logger.debug('[Integration] server identity unavailable: %s', exc)
        return {}
    try:
        same_repo = _common_dir(root) == _common_dir(_APP_ROOT)
    except IntegrationError as exc:
        logger.debug('[Integration] common-dir comparison failed; using path identity: %s',
                     exc)
        same_repo = root == _APP_ROOT
    loaded_head = str(fingerprint.get('head') or '')
    # boot_identity intentionally fingerprints tracked source only. An
    # untracked Python/JS module may still be imported, so claiming that the
    # process serves an immutable ref additionally requires the complete
    # canonical status (including untracked files) to be clean.
    clean = fingerprint.get('dirty') is False and canonical_clean
    return {
        'pid': PID, 'bootId': BOOT_ID, 'bootedAt': _iso(BOOT_TS),
        'codeFingerprint': fingerprint, 'sameRepository': same_repo,
        'sourceTreeDirty': not clean,
        'servesCandidate': bool(same_repo and clean and loaded_head
                                and candidate.startswith(loaded_head)),
        'servesStable': bool(same_repo and clean and loaded_head
                             and stable.startswith(loaded_head)),
    }


def _scan_status_rows(rows):
    """Start independent owned scans; preserve order and unknown evidence."""
    from lib.observability import InstrumentedThreadPoolExecutor
    from runtime_guards import resolve_resource_budget
    import sys
    results = [None] * len(rows)
    with InstrumentedThreadPoolExecutor(
            max_workers=resolve_resource_budget('TOFU_AGENT_WORKERS', maximum=sys.maxsize),
            metric_pool='integration-status', thread_name_prefix='integration-status') as pool:
        futures = []
        for index, row in enumerate(rows):
            try:
                futures.append((index, pool.submit(_row_payload, row)))
            except Exception:
                # Shared submission failure is unstarted. The caller can do
                # this read itself; no duplicate scan/effect can be published.
                try:
                    results[index] = _row_payload(row)
                except Exception as diagnostic_error:
                    logger.debug('_scan_status_rows failure handled: %s', type(diagnostic_error).__name__)
                    results[index] = _row_payload(row, scan=False)
        for index, future in futures:
            try:
                results[index] = future.result()
            except Exception as diagnostic_error:
                logger.debug('_scan_status_rows failure handled: %s', type(diagnostic_error).__name__)
                results[index] = _row_payload(rows[index], scan=False)
    return results


def integration_status(
    project_path: str, *, user_id: int, use_cache: bool = True,
) -> dict[str, Any]:
    owner_user_id = _require_user_id(user_id)
    root = _repo_root(project_path)
    root_s = str(root)
    if use_cache:
        with _STATUS_CACHE_LOCK:
            cached = _STATUS_CACHE.get((owner_user_id, root_s))
            if cached and _now() - cached[0] < _STATUS_CACHE_TTL_SECONDS:
                return cached[1]
    head = _rev(root, 'HEAD')
    candidate = _rev(root, _CANDIDATE_REF) or head
    stable = _rev(root, _STABLE_REF) or candidate
    dirty = _porcelain(root)
    inventory = _worktree_inventory(root)
    total_worktrees = len(inventory)
    prunable = sum(1 for item in inventory if item['prunable'])
    rows, event_rows = _state.status_rows(
        root_s, user_id=owner_user_id)
    scan_states = {
        'running', 'checkpointed', 'ready', 'integrating',
        'quarantined', 'failed',
    }
    scannable_rows = [row for row in rows if row['state'] in scan_states]
    scanned_rows = scannable_rows
    if scanned_rows:
        scanned_payloads = _scan_status_rows(scanned_rows)
    else:
        scanned_payloads = []
    scanned_by_id = {
        int(row['id']): payload
        for row, payload in zip(scanned_rows, scanned_payloads, strict=True)
    }
    # Preserve durable newest-first ordering while avoiding porcelain/diffstat
    # subprocesses for terminal merged/discarded history.
    workspaces = [
        scanned_by_id.get(int(row['id'])) or _row_payload(row, scan=False)
        for row in rows
    ]
    registered_paths = {
        str(Path(item['workspacePath']).resolve()) for item in workspaces
        if item.get('workspacePath')
    }
    unregistered = [
        item for item in inventory
        if item['path'] and Path(item['path']).resolve() != root
        and str(Path(item['path']).resolve()) not in registered_paths
    ]
    counts: dict[str, int] = {}
    for item in workspaces:
        counts[item['state']] = counts.get(item['state'], 0) + 1
    ahead_cp = _git(root, ['rev-list', '--count', f'{stable}..{candidate}'])
    behind_cp = _git(root, ['rev-list', '--count', f'{candidate}..{stable}'])
    candidate_ahead_head_cp = (
        _git(root, ['rev-list', '--count', f'{head}..{candidate}'])
        if head else None)
    head_ahead_candidate_cp = (
        _git(root, ['rev-list', '--count', f'{candidate}..{head}'])
        if head else None)
    try:
        ahead = int(ahead_cp.stdout.strip()) if ahead_cp.returncode == 0 else 0
        behind = int(behind_cp.stdout.strip()) if behind_cp.returncode == 0 else 0
        candidate_ahead_head = (
            int(candidate_ahead_head_cp.stdout.strip())
            if candidate_ahead_head_cp is not None
            and candidate_ahead_head_cp.returncode == 0 else 0)
        head_ahead_candidate = (
            int(head_ahead_candidate_cp.stdout.strip())
            if head_ahead_candidate_cp is not None
            and head_ahead_candidate_cp.returncode == 0 else 0)
    except ValueError as exc:
        logger.debug('[Integration] invalid ahead/behind count; using zero: %s', exc)
        ahead = behind = candidate_ahead_head = head_ahead_candidate = 0
    head_candidate_diverged = bool(
        candidate_ahead_head and head_ahead_candidate)
    warnings: list[str] = []
    if dirty['total']:
        warnings.append(
            'The canonical checkout is dirty. Its files are not part of candidate or stable.')
    acceptance_command = None
    try:
        gates = select_gate_commands(root)
        acceptance_command = gates.integration
        integration_gate_configured = bool(gates.integration)
        stable_gate_configured = gates.stable_explicit
    except GatePolicyError as error:
        integration_gate_configured = stable_gate_configured = False
        warnings.append(str(error))
    from lib.project_mod.delivery_acceptance import project_acceptance
    for payload, row in zip(workspaces, rows, strict=True):
        payload['acceptance'] = project_acceptance(row, current_command=acceptance_command)
    if not integration_gate_configured:
        warnings.append(
            'No project integration gate is configured (local tofu.integrationTestCommand '
            'or scoped TOFU_INTEGRATION_TEST_CMD). Semantic code/config '
            'changes will quarantine instead of receiving syntax-only acceptance.')
    if not stable_gate_configured:
        warnings.append(
            'No explicit project stable gate is configured. Stable promotion '
            'still requires the candidate gate for semantic code/config changes.')
    if prunable:
        warnings.append(f'{prunable} Git worktree registration(s) are prunable.')
    if behind:
        warnings.append('Candidate and stable have diverged; automatic promotion is unsafe.')
    if head_candidate_diverged:
        warnings.append(
            'Canonical HEAD and candidate have diverged '
            f'(HEAD +{head_ahead_candidate}, candidate +{candidate_ahead_head}). '
            'Promoting stable does not update the canonical branch.')
    elif head_ahead_candidate:
        warnings.append(
            f'Candidate is behind canonical HEAD by {head_ahead_candidate} commit(s).')
    unscanned_active = sum(not payload['dirty'].get('scanned', False)
                           for payload in scanned_payloads)
    if unscanned_active:
        warnings.append(
            f'{unscanned_active} active/problem workspaces have no completed filesystem scan; '
            'their metadata does not prove current filesystem state.')
    events: list[dict[str, Any]] = []
    for row in event_rows:
        full_detail = str(row['detail'] or '')
        detail = full_detail[:1200]
        events.append({
            'id': row['id'], 'workId': row['task_id'], 'kind': row['kind'],
            'message': row['message'], 'detail': detail,
            'detailTruncated': len(full_detail) > len(detail),
            'createdAt': _iso(row['created_at']),
        })
    payload = {
        'ok': True, 'enabled': True, 'autorun': _autorun_enabled(),
        'repo': {
            'root': root_s, 'head': head,
            'branch': _git(root, ['branch', '--show-current']).stdout.strip(),
            'dirty': dirty, 'canonicalClean': dirty['total'] == 0,
            'worktreesTotal': total_worktrees, 'prunableWorktrees': prunable,
            'unregisteredWorktreesCount': len(unregistered),
            'unregisteredWorktrees': unregistered[:20],
        },
        'refs': {
            'candidate': candidate, 'stable': stable,
            'candidateInitialized': bool(_rev(root, _CANDIDATE_REF)),
            'stableInitialized': bool(_rev(root, _STABLE_REF)),
            'candidateAheadStable': ahead, 'stableAheadCandidate': behind,
            # Keep the historical field for existing clients; its name was
            # ambiguous, so new clients use the two explicit directions.
            'headBehindCandidate': candidate_ahead_head,
            'candidateAheadHead': candidate_ahead_head,
            'headAheadCandidate': head_ahead_candidate,
            'headCandidateDiverged': head_candidate_diverged,
        },
        'counts': counts, 'workspaces': workspaces, 'events': events,
        'gates': {
            'builtIn': [
                'git diff --check', 'forbidden-path policy',
                'Python syntax', 'JavaScript syntax', 'JSON syntax',
            ],
            'testCommandConfigured': integration_gate_configured,
            'stableCommandConfigured': stable_gate_configured,
            'projectGateRequiredSuffixes': sorted(_PROJECT_GATE_REQUIRED_SUFFIXES),
        },
        'server': _server_identity(
            root, candidate, stable, dirty['total'] == 0),
        'warnings': warnings,
    }
    with _STATUS_CACHE_LOCK:
        _STATUS_CACHE[(owner_user_id, root_s)] = (_now(), payload)
    return payload


# ── Agent-facing tool executor (integration_checkpoint / _submit / _status) ──
# The writer of an isolated work item drives its worktree through these. Resolution
# rule for an omitted task_id: exactly ONE active (running/checkpointed)
# workspace whose origin.convId is the calling conversation — anything else is
# a clear error naming the fix, never a guess.

_ACTIVE_WRITER_STATES = {'running', 'checkpointed'}


def _resolve_writer_task_id(
    project_root: str, conv_id: str, *, user_id: int,
) -> tuple[str, str]:
    """Return (task_id, error). Exactly one active workspace owned by conv_id
    resolves; zero or many returns ('', guidance)."""
    try:
        rows, _events = _state.status_rows(
            project_root, user_id=_require_user_id(user_id))
    except Exception as exc:
        logger.warning('[Integration] status_rows failed for tool executor: %s', exc)
        return '', f'Error: could not read integration state: {exc}'
    owned = [r for r in rows
             if r.get('state') in _ACTIVE_WRITER_STATES
             and str((r.get('origin') or {}).get('convId') or '') == conv_id]
    if len(owned) == 1:
        return str(owned[0]['task_id']), ''
    if not owned:
        return '', ('Error: this conversation owns no active isolated workspace. '
                    'These tools are only for an execution started in an isolated '
                    'workspace; pass its work ID (pw_…) explicitly if needed.')
    ids = ', '.join(str(r['task_id']) for r in owned)
    return '', (f'Error: ambiguous — this conversation owns {len(owned)} active '
                f'isolated workspaces ({ids}). Pass task_id explicitly.')


def execute_integration_tool(fn_name: str, fn_args: dict, *,
                             project_path: str, user_id: int,
                             conv_id: str = '', cancel=None) -> str:
    """Agent entry for checkpoint/submit only; returns text and never raises.

    ``cancel`` is the calling tool's cancellation: a Stop ends the capture.
    """
    owner_user_id = _require_user_id(user_id)
    if not project_path:
        return 'Error: integration tools require project mode (no active project).'
    try:
        root_s = str(_repo_root(project_path))
    except IntegrationError as exc:
        # Never-raises contract: a non-git / empty project must surface as a
        # curated tool result, not a raw rev-parse traceback in error.log.
        return f'Error: {exc}'

    if fn_name in ('integration_checkpoint', 'integration_submit'):
        task_id = str((fn_args or {}).get('task_id') or '').strip()
        if not task_id:
            task_id, err = _resolve_writer_task_id(
                root_s, conv_id, user_id=owner_user_id)
            if err:
                return err
        try:
            row = _state.get_workspace(
                root_s, task_id, user_id=owner_user_id)
        except Exception as e:
            logger.debug('[Integration] get_workspace failed task=%s: %s',
                         task_id, e)
            return (f'Error: no integration workspace named {task_id}. '
                    'The runtime-bound work ID has no isolated workspace.')
        state = str(row.get('state') or '')
        if state in ('discarded', 'merged'):
            return (f'Error: workspace {task_id} is {state} — it is no longer '
                    'writable. A later request must create a new work item.')
        # Quarantined/failed workspaces remain writable so their assigned
        # conversation can repair the isolated checkout and resubmit it.
        try:
            if fn_name == 'integration_checkpoint':
                note = str((fn_args or {}).get('note') or '').strip()
                if note:
                    _set_meta(
                        root_s, task_id,
                        {'lastCheckpointNote': note[:500]},
                        user_id=owner_user_id,
                    )
                res = checkpoint_workspace(
                    root_s, task_id, user_id=owner_user_id, cancel=cancel)
                audit_log('integration_checkpoint', project_path=root_s,
                          task_id=task_id, conv_id=conv_id)
                return (f'Checkpoint saved for {task_id}: '
                        f"{str(res.get('checkpointSha') or '')[:12]} "
                        f'(ref {res.get("checkpointRef", "")}). The shared '
                        'checkout is untouched; keep working, and run '
                        'integration_submit when this work is done.')
            summary = str((fn_args or {}).get('summary') or '').strip()
            if not summary:
                return ('Error: integration_submit requires `summary` — tell '
                        'the human reviewer what changed, why, and how you '
                        'verified it.')
            _set_meta(
                root_s, task_id, {'submitSummary': summary[:2000]},
                user_id=owner_user_id,
            )
            if (row.get('origin') or {}).get('executionMode') == 'isolated-task':
                # Automatic task deltas own terminal publication. Sending their
                # borrowed-input snapshot through candidate integration creates
                # a second publication path and can include unrelated WIP.
                res = checkpoint_workspace(root_s, task_id, user_id=owner_user_id,
                                           cancel=cancel)
                audit_log('integration_submit', project_path=root_s,
                          task_id=task_id, conv_id=conv_id)
                return (f'Checkpoint saved for {task_id}: '
                        f"{str(res.get('checkpointSha') or '')[:12]}. "
                        'Prepared for automatic task delivery after successful '
                        'task completion; the task-only delta will be merged '
                        'into the current canonical workspace without requiring a commit. '
                        'The shared checkout is untouched.')
            res = submit_workspace(
                root_s, task_id, user_id=owner_user_id, cancel=cancel)
            audit_log('integration_submit', project_path=root_s,
                      task_id=task_id, conv_id=conv_id)
            return (f'Submitted {task_id} for HUMAN review '
                    f"(final checkpoint {str(res.get('checkpointSha') or '')[:12]}). "
                    'The workspace is now IMMUTABLE — do not edit it further. '
                    'Human review and project checker results determine '
                    'whether it may move to the candidate branch.')
        except IntegrationError as exc:
            return f'Error: {exc}'
        except Exception as exc:
            logger.warning('[Integration] %s failed for %s: %s',
                           fn_name, task_id, exc, exc_info=True)
            return f'Error: {fn_name} failed: {exc}'

    return f'Unknown integration tool: {fn_name}'


__all__ = [
    'IntegrationError', 'checkpoint_workspace', 'create_workspace',
    'discard_workspace', 'ensure_worker_started', 'execute_integration_tool',
    'has_active_workspace_for_work', 'integration_status',
    'process_ready_once',
    'promote_stable', 'reconcile_candidate_with_head', 'register_workspace',
    'retry_workspace',
    'prune_worktree_metadata', 'submit_workspace',
]


def bind_task_workspace(project_path: str, task_id: str, *, user_id: int,
                        conversation_id: str = '', title: str = '',
                        cancel=None, executor_task_id: str = '') -> dict | None:
    from lib.project_mod.delivery import bind_task_workspace as bind
    return bind(project_path, task_id, user_id=user_id,
                conversation_id=conversation_id, title=title, cancel=cancel,
                executor_task_id=executor_task_id)


def settle_task_workspace(project_path: str, task_id: str, *, user_id: int,
                          outcome: str, executor_task_id: str = '') -> dict | None:
    """Task completion's receiver: durable terminal intent, never the merge.

    The worker's receiver lanes capture, merge, publish and retry it
    ("Completion acknowledges durable intent" in docs/modules/project_integration.md).
    """
    from lib.project_mod.delivery import record_task_workspace_intent as record
    return record(project_path, task_id, user_id=user_id, outcome=outcome,
                  executor_task_id=executor_task_id, save_paused_work=True)


def record_task_workspace_intent(project_path: str, task_id: str, *, user_id: int,
                                  outcome: str, executor_task_id: str = '') -> dict | None:
    from lib.project_mod.delivery import record_task_workspace_intent as record
    return record(project_path, task_id, user_id=user_id, outcome=outcome,
                  executor_task_id=executor_task_id)


def release_publication_hold(project_path: str, task_id: str, *, user_id: int) -> dict:
    from lib.project_mod.delivery import release_publication_hold as release
    return release(project_path, task_id, user_id=user_id)
