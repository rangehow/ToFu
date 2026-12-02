"""Durable merge queue for conversation lanes.

Responsibility
    Own the path from "a lane is ready to land" to "its work is on the shared
    checkout's branch". ``scripts/git_land.py`` submits a landing intent instead
    of making one attempt the conversation must babysit; this module retries it
    when the branch or the shared branch moves, classifies every refusal, and
    routes a conflict or a merged-result regression back to the conversation
    that owns the lane as one nonhuman repair Turn. Unchanged inputs never
    re-run a merge or a test selection.

Entry points
    ``submit`` records (or refreshes) one branch's intent;
    ``resume_due`` starts a per-repository driver from the existing integration
    worker; ``drain`` runs one repository synchronously (the CLI and tests);
    ``records`` / ``branch_state`` expose the durable state; ``stop`` joins the
    drivers at shutdown. ``clear`` removes a record after its landing.

Durability and concurrency
    The queue is one atomically replaced JSON document under the repository's
    common Git directory (``tofu-merge-queue.json``); a file lock makes each
    read-modify-write atomic across processes. A separate non-blocking driver
    lock makes one process drain a repository at a time. ``runtime_paths``
    holds the small registry of repositories that have queue state, so the
    server worker finds them without scanning the filesystem. Queue state is
    coordination evidence, reconstructible from the lanes; the branch commits
    and WIP refs remain the durable work.

Landing
    A driver calls ``lib.project_mod.branch_landing.land`` in-process. That
    owner keeps Git merge, generated-output rebuilding, concurrent-edit
    carry-forward and atomic publication. The queue adds no second merge
    implementation.

Repair
    A semantic conflict or a reproduced merged-result regression asks the
    lane's owning conversation to resolve it. The Turn is a nonhuman notice
    (``INITIATOR_OPERATOR``) started through the ordinary scheduler dispatch
    (``dispatch_scheduled_turn``), so it obeys the conversation's own tools,
    project binding, Plan mode and busy-lane rules. A missing owner or user id
    leaves a durable ``owner_unavailable`` record instead of guessing.

Dependencies: the Git executable; ``lanes`` (repository, lane identity,
checkpointing); ``workspace_binding`` (owner lookup); ``branch_landing``
(lazily, only when a driver runs); ``lib.runtime.runtime_paths`` (registry);
the scheduler's dispatch owner (lazily, server only). Standard library
otherwise.
Contract: docs/modules/project_integration.md, "Merge queue".
"""
from __future__ import annotations

import contextlib
import dataclasses
import fcntl
import hashlib
import json
from pathlib import Path
import subprocess
import sys
import threading
import time

from lib.project_mod import _rust_bridge

VERSION = 1
QUEUE_FILE = 'tofu-merge-queue.json'
QUEUE_LOCK = 'tofu-merge-queue.lock'
DRIVER_LOCK = 'tofu-merge-queue.driver.lock'
REGISTRY_DIR = 'merge-queue'
REGISTRY_FILE = 'repos.json'
_TERMINAL = frozenset({'landed', 'already-merged'})
_REPAIR_STATES = frozenset({'conflict', 'verification'})
_DRIVERS: dict[str, threading.Thread] = {}
_DRIVERS_LOCK = threading.Lock()
_LANDER = None


class MergeQueueError(RuntimeError):
    """The queue cannot record or process this intent; the message says why."""


@dataclasses.dataclass(frozen=True)
class Record:
    branch: str
    checkout: str
    owner: str
    owner_user_id: int
    source_tip: str
    state: str
    reason: str
    error: str
    paths: tuple[str, ...]
    fingerprint: str
    repair: dict
    verification: dict
    attempts: int
    submitted_at: int
    updated_at: int
    started_at: int = 0
    heartbeat_at: int = 0

    def as_dict(self) -> dict:
        return dataclasses.asdict(self)


def _git(cwd, *args: str, check: bool = True) -> subprocess.CompletedProcess:
    from lib.tools.process_environment import inherited_child_environment
    environment = {key: value for key, value in inherited_child_environment().items()
                   if not key.startswith('GIT_')}
    environment.update(LC_ALL='C', GIT_OPTIONAL_LOCKS='0')
    result = subprocess.run(
        ['git', '-c', 'core.hooksPath=/dev/null', '-c', 'core.fsmonitor=false', *args],
        cwd=str(cwd), env=environment, capture_output=True, text=True)
    if check and result.returncode:
        raise MergeQueueError(f'git {args[0]} failed: {result.stderr.strip()[:600]}')
    return result


def _rev(cwd, revision: str) -> str:
    return _git(cwd, 'rev-parse', '--verify', '--quiet', f'{revision}^{{commit}}',
                check=False).stdout.strip()


def _repository(path):
    from lib.project_mod import lanes
    return lanes.repository(path)


def _lane_checkout(repo, branch: str) -> Path | None:
    from lib.project_mod import lanes, worktree_registry
    found = worktree_registry.worktree_with_branch(repo.common, f'refs/heads/{branch}')
    if found is None or not lanes.is_lane(repo, found):
        return None
    return found


def queue_path(repo) -> Path:
    return repo.common / QUEUE_FILE


def _empty() -> dict:
    return {'version': VERSION, 'records': {}}


def _read(repo) -> dict:
    try:
        return _rust_bridge.call('mq_read_doc', {'path': str(queue_path(repo))})
    except RuntimeError as error:
        raise MergeQueueError(str(error)) from error


def _atomic_write(path: Path, payload: dict) -> None:
    _rust_bridge.call('mq_atomic_write', {'path': str(path), 'payload': payload})


@contextlib.contextmanager
def _file_lock(path: Path, *, blocking: bool = True):
    path.parent.mkdir(parents=True, exist_ok=True)
    handle = open(path, 'a+')
    try:
        if blocking:
            fcntl.flock(handle, fcntl.LOCK_EX)
        else:
            try:
                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
            except BlockingIOError:
                yield False
                return
        yield True
    finally:
        handle.close()


def _update(repo, change):
    """Serialize one read-modify-write of the repository's queue document."""
    with _file_lock(repo.common / QUEUE_LOCK):
        payload = _read(repo)
        result = change(payload)
        if result is not False:
            _atomic_write(queue_path(repo), payload)
        return result


def _record(payload: dict, branch: str) -> dict | None:
    record = payload['records'].get(branch)
    return dict(record) if isinstance(record, dict) else None


def _shape(record: dict, branch: str) -> Record:
    s = _rust_bridge.call('mq_shape_record', {'record': record, 'branch': branch})
    return Record(**{**s, 'paths': tuple(s['paths'])})


def _fingerprint(trunk: str, source: str, checkout: str = '') -> str:
    return _rust_bridge.call('mq_fingerprint', {'trunk': trunk, 'source': source, 'checkout': checkout})


def _paths_fingerprint(root: Path, paths) -> str:
    return _rust_bridge.call(
        'mq_paths_fingerprint',
        {'root': str(root), 'paths': [str(p) for p in paths or () if p]},
    )


def _refusal_paths(paths) -> list[str]:
    """Strip the ``path: reason`` suffix the checkout-landing refusal adds."""
    return _rust_bridge.call('mq_refusal_paths', {'paths': [str(item or '') for item in paths or ()]})


def _bounded_paths(paths) -> list[str]:
    from lib.project_mod.delivery_retry import MAX_CONFLICT_PATHS, MAX_CONFLICT_PATH_BYTES
    return _rust_bridge.call(
        'mq_bounded_paths',
        {
            'paths': [str(p) for p in paths or ()],
            'max_paths': MAX_CONFLICT_PATHS,
            'max_bytes': MAX_CONFLICT_PATH_BYTES,
        },
    )


def submit(repo_path, branch: str, *, source_tip: str = '', checkout: str = '',
           owner: str = '', owner_user_id: int = 0, reason: str = '') -> Record:
    """Record or refresh BRANCH's landing intent; safe to call repeatedly."""
    repo = _repository(repo_path)
    branch = str(branch or '').strip()
    if not branch:
        raise MergeQueueError('a merge queue intent needs a branch')
    source = source_tip or _rev(repo.top, branch)
    if not source:
        raise MergeQueueError(f'branch {branch} does not name a commit')
    lane_root = Path(checkout) if checkout else _lane_checkout(repo, branch)
    binding = None
    if lane_root is not None:
        from lib.project_mod import workspace_binding
        binding = workspace_binding.binding_for_root(repo.top, lane_root)
    if binding is not None:
        owner = owner or binding.conversation
        owner_user_id = owner_user_id or binding.user_id
    trunk = _rev(repo.top, 'HEAD')
    fingerprint = _fingerprint(trunk, source)
    now = int(time.time())

    def change(payload):
        record = _rust_bridge.call('mq_build_submit_record', {
            'old': payload['records'].get(branch) or {},
            'branch': branch,
            'checkout': str(lane_root or ''),
            'owner': str(owner or ''),
            'owner_user_id': int(owner_user_id or 0),
            'source': source,
            'trunk': trunk,
            'reason': str(reason or ''),
            'fingerprint': fingerprint,
            'now': now,
        })
        payload['records'][branch] = record
        return record

    record = _update(repo, change)
    _register(repo)
    return _shape(record, branch)


def clear(repo_path, branch: str, *, through: str = '') -> bool:
    """Remove BRANCH's intent once its source is contained in THROUGH.

    A newer submission may have replaced the record while a landing ran; it
    must survive the older landing's cleanup and be processed on its own.
    """
    repo = _repository(repo_path)
    branch = str(branch)
    def change(payload):
        record = payload['records'].get(branch)
        if not isinstance(record, dict):
            return False
        source = str(record.get('sourceTip') or '')
        if through and source and source != through:
            contained = _git(repo.top, 'merge-base', '--is-ancestor', source, through,
                             check=False).returncode == 0
            if not contained:
                return False
        payload['records'].pop(branch, None)
        return True
    return bool(_update(repo, change))


def records(repo_path) -> list[Record]:
    repo = _repository(repo_path)
    payload = _read(repo)
    rows = [_shape(record, branch) for branch, record in payload['records'].items()
            if isinstance(record, dict)]
    return sorted(rows, key=lambda row: (row.submitted_at, row.branch))


def states(repo_path) -> dict[str, Record]:
    repo = _repository(repo_path)
    payload = _read(repo)
    return {branch: _shape(record, branch)
            for branch, record in payload['records'].items()
            if isinstance(record, dict)}


def branch_state(repo_path, branch: str) -> Record | None:
    repo = _repository(repo_path)
    record = _record(_read(repo), str(branch))
    return _shape(record, branch) if record else None


def queue_summary(repo_path) -> list[dict]:
    """Queue rows plus age/progress facts for operators (Rust)."""
    repo = _repository(repo_path)
    rows = _rust_bridge.call('mq_summary_rows', {
        'records': _read(repo)['records'], 'now': int(time.time()),
    })
    return [{**row, 'paths': tuple(row['paths'])} for row in rows]


# ─── Registry: which repositories have queue state ──────────────────────────

def _registry_path() -> Path | None:
    try:
        from lib.runtime.runtime_paths import data_root
        return Path(data_root()) / REGISTRY_DIR / REGISTRY_FILE
    except Exception:
        return None


def _register(repo) -> None:
    path = _registry_path()
    if path is None:
        return
    with _file_lock(path.with_name(REGISTRY_FILE + '.lock')):
        _rust_bridge.call('mq_register_repo', {
            'path': str(path), 'top': str(repo.top), 'version': VERSION,
        })


def register_repo(repo_path) -> None:
    """Register REPO_PATH with the shared merge-queue & Green Spine repository index."""
    try:
        _register(_repository(repo_path))
    except (MergeQueueError, OSError):
        pass


def registered_repos() -> list[Path]:
    path = _registry_path()
    if path is None:
        return []
    return [Path(p) for p in _rust_bridge.call('mq_registered_repos', {'path': str(path)})]


# ─── Draining ───────────────────────────────────────────────────────────────

def _resume(record: dict, repo, trunk: str, source: str) -> str:
    """The fingerprint for this attempt; checkout-busy adds the refused bytes' identity."""
    if record.get('reason') == 'checkout_busy':
        paths = _refusal_paths(record.get('paths') or ())
        return _fingerprint(trunk, source, _paths_fingerprint(repo.top, paths))
    return _fingerprint(trunk, source)


def _classify(result: dict) -> str:
    return _rust_bridge.call('mq_classify', {'result': result})


def _repair_accepted(record: dict) -> bool:
    return _rust_bridge.call('mq_repair_accepted', {'record': record})


def _repair_text(record: dict, trunk_branch: str) -> str:
    from lib.project_mod.delivery_retry import MAX_CONFLICT_PATHS, MAX_CONFLICT_PATH_BYTES
    return _rust_bridge.call(
        'mq_repair_text',
        {
            'record': record,
            'trunk_branch': trunk_branch,
            'max_paths': MAX_CONFLICT_PATHS,
            'max_bytes': MAX_CONFLICT_PATH_BYTES,
        },
    )


def _request_repair(repo, record: dict, trunk_branch: str) -> dict:
    """Ask the lane's owning conversation for one repair Turn; never raise."""
    fingerprint = str(record.get('fingerprint') or '')
    previous = dict(record.get('repair') or {})
    if previous.get('fingerprint') == fingerprint and _repair_accepted(record):
        return previous
    checkout_text = str(record.get('checkout') or '')
    binding = None
    if checkout_text:
        from lib.project_mod import workspace_binding
        binding = workspace_binding.binding_for_root(repo.top, checkout_text)
    owner = str((binding.conversation if binding else '') or record.get('owner') or '')
    owner_user_id = int((binding.user_id if binding else 0)
                        or record.get('ownerUserId') or 0)
    if not owner or owner_user_id <= 0:
        return {'fingerprint': fingerprint, 'disposition': 'owner_unavailable',
                'requestedAt': int(time.time())}
    try:
        from lib.scheduler.conversation_dispatch import dispatch_scheduled_turn
        from lib.turn_initiation import INITIATOR_OPERATOR, stamp_initiator
    except Exception as error:  # a CLI-only process has no scheduler; the server will retry
        return {'fingerprint': fingerprint, 'disposition': 'unavailable',
                'requestedAt': int(time.time()), 'detail': str(error)[:300]}
    message = stamp_initiator({
        'role': 'user',
        'content': _repair_text(record, trunk_branch),
        'origin': {'initiator': INITIATOR_OPERATOR, 'source': 'merge_queue',
                   'branch': str(record.get('branch') or ''),
                   'fingerprint': fingerprint},
    }, INITIATOR_OPERATOR)
    command_id = 'merge-queue-repair:' + hashlib.sha256(json.dumps(
        [str(repo.top), str(record.get('branch') or ''), fingerprint],
        separators=(',', ':')).encode('utf-8')).hexdigest()
    try:
        outcome = dispatch_scheduled_turn(
            owner, message, {}, user_id=owner_user_id, command_id=command_id,
            log_prefix='[MergeQueue]', inject_mode='queue')
        disposition = str(getattr(outcome, 'disposition', '') or '')
    except Exception as error:  # a failed dispatch is durable debt, not a lost landing
        disposition = 'error:' + str(error)[:200]
    return {'fingerprint': fingerprint, 'disposition': disposition,
            'commandId': command_id, 'requestedAt': int(time.time())}


def _default_lander(repo, branch: str) -> dict:
    from lib.project_mod import branch_landing
    try:
        # Fast-land decoupled from slow test verification (owner decision
        # 2026-11-30): protected_step('git_land') now wraps ONLY the ~50ms
        # publish critical section inside branch_landing._publish.
        result = branch_landing.land(branch, into=str(repo.top), from_queue=True,
                                     verify=False)
        return dict(result or {'status': 'landed'})
    except branch_landing.Refused as refusal:
        return {'status': 'refused', 'reason': refusal.reason,
                'paths': list(refusal.paths), 'advice': refusal.advice,
                'verification': dict(getattr(refusal, 'verification', {}) or {})}
    except branch_landing.LandingError as error:
        return {'status': 'error', 'reason': str(error)[:800]}


def _land(repo, branch: str) -> dict:
    lander = _LANDER or _default_lander
    return lander(repo, branch)


def _process(repo, branch: str, trunk_branch: str) -> None:
    record = _record(_read(repo), branch)
    if record is None:
        return
    trunk = _rev(repo.top, 'HEAD')
    source = _rev(repo.top, branch)
    if not source:
        # The branch is gone. Its work is either on the branch already (the
        # landing retired it) or irrecoverable-by-name; the lane's WIP ref and
        # cleanup report own the latter.
        clear(repo.top, branch)
        return
    if _git(repo.top, 'merge-base', '--is-ancestor', source, trunk,
            check=False).returncode == 0:
        clear(repo.top, branch)
        return
    fingerprint = _resume(record, repo, trunk, source)
    state = str(record.get('state') or 'queued')
    if state == 'blocked' and str(record.get('fingerprint') or '') == fingerprint:
        if str(record.get('reason') or '') in _REPAIR_STATES and not _repair_accepted(record):
            repair = _request_repair(repo, {**record, 'fingerprint': fingerprint}, trunk_branch)
            _save(repo, branch, repair=repair)
        return

    started = int(time.time())
    _save(repo, branch, state='processing', reason='', paths=[], fingerprint=fingerprint,
          attempts=int(record.get('attempts') or 0) + 1,
          startedAt=started, heartbeatAt=started)
    try:
        result = _land(repo, branch)
    except Exception as error:  # a driver must keep the durable debt, never die on it
        result = {'status': 'error', 'reason': f'{type(error).__name__}: {error}'}
    decision = _rust_bridge.call('mq_process_result_decision', {
        'result': result, 'trunk': trunk, 'source': source, 'repo_top': str(repo.top),
    })
    if decision['action'] == 'clear':
        clear(repo.top, branch, through=decision['through'])
        return
    _save(repo, branch, **decision['changes'])
    if decision['request_repair']:
        blocked = _record(_read(repo), branch) or {}
        repair = _request_repair(repo, blocked, trunk_branch)
        _save(repo, branch, repair=repair)


def _save(repo, branch: str, **changes) -> None:
    def change(payload):
        record = payload['records'].get(branch)
        if not isinstance(record, dict):
            return False
        record.update(changes)
        now = int(time.time())
        record['updatedAt'] = now
        record['heartbeatAt'] = now
        return True
    _update(repo, change)


def drain(repo_path) -> dict:
    """Process one repository's queue synchronously; returns a small report."""
    repo = _repository(repo_path)
    report = {'repo': str(repo.top), 'processed': [], 'busy': False}
    with _file_lock(repo.common / DRIVER_LOCK, blocking=False) as acquired:
        if not acquired:
            report['busy'] = True
            return report
        payload = _read(repo)
        for record in list(payload['records'].values()):
            if isinstance(record, dict) and record.get('state') == 'processing':
                branch = str(record.get('branch') or '')
                if branch:
                    _save(repo, branch, state='queued')
        trunk_branch = _git(repo.top, 'symbolic-ref', '-q', '--short', 'HEAD',
                            check=False).stdout.strip() or 'the shared branch'
        for branch in [row.branch for row in records(repo.top)]:
            report['processed'].append(branch)
            _process(repo, branch, trunk_branch)
    return report


def resume_due() -> bool:
    """Start one driver for each registered repository with queue state."""
    started = False
    for path in registered_repos():
        if not path.is_dir():
            continue
        try:
            repo = _repository(path)
            if not _read(repo)['records']:
                continue
        except (MergeQueueError, OSError):
            continue
        key = str(repo.top)
        with _DRIVERS_LOCK:
            running = _DRIVERS.get(key)
            if running is not None and running.is_alive():
                continue
            thread = threading.Thread(
                target=_drain_registered, args=(key,),
                name=f'tofu-merge-queue:{repo.top.name}', daemon=True)
            _DRIVERS[key] = thread
            thread.start()
            started = True
    return started


def _drain_registered(repo_path: str) -> None:
    try:
        drain(repo_path)
    except Exception as error:
        print(f'[MergeQueue] {repo_path}: {error}', file=sys.stderr, flush=True)
    finally:
        with _DRIVERS_LOCK:
            _DRIVERS.pop(repo_path, None)


def stop(timeout: float = 2.0) -> bool:
    """Join running drivers within TIMEOUT; queued records stay durable."""
    with _DRIVERS_LOCK:
        threads = list(_DRIVERS.values())
    deadline = time.monotonic() + max(0.0, float(timeout))
    for thread in threads:
        if thread is not threading.current_thread():
            thread.join(max(0.0, deadline - time.monotonic()))
    return not any(thread.is_alive() for thread in threads)
