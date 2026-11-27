"""Task-owned delivery of registered worktrees, through integration authority.

The existing workspace row/origin is the only durable owner. Explicit candidate
validation/adoption and automatic task-delta publication use the same intent
and recovery receiver; no detached job ledger or second publication authority. Failed/cancelled tasks preserve, never auto-publish.
The receiver loop hands each page's rows to per-project lanes and never waits
on row work; each lane runs its project's rows one at a time, in arrival order.
External processes not using workspace_write_lease remain an explicit limit.
"""
from __future__ import annotations

from contextlib import nullcontext
import os
from pathlib import Path
import sys
import threading
import time
from typing import Any

from lib import integration_state_repository as state
from lib.log import get_logger
from lib.storage.errors import StorageError, TRANSIENT_STORAGE_CODES

logger = get_logger(__name__)

_RECOVERY_CURSOR = 0
_DELIVERY_KEY = 'delivery'
_RETRYABLE_CAPTURE_PHASE = 'checkpoint_spawn_retry'
_PROJECT_ROOT_MISSING = 'project_root_missing'
# Pass state, owned by the worker thread: a recovery pass also rechecks
# retained sources; rows seen by the current or last pass keep the next tick due.
_RECOVERY_RETAINED = False
_ACTION_OUTSTANDING = False
# Requests arrive from committing threads and the worker's error paths.
_SCAN_LOCK = threading.Lock()
_SCAN_REQUESTED = False
_RECOVERY_REQUESTED = False
# Receiver lanes by canonical project root. An entry lives while its lane has
# queued rows or a running thread, so the registry is bounded by the projects
# that currently have delivery work.
_LANES_LOCK = threading.Lock()
_LANES: dict[str, '_ProjectLane'] = {}
# Marks lane threads: their work is the receiver's own, like the loop's.
_LANE_THREAD = threading.local()

# Commands whose effects the resume pass reads: receipts and acknowledgements
# (set_meta), registration, and the row states pending deliveries wait on.
DELIVERY_STATE_OPERATIONS = (
    'integration.workspace.register',
    'integration.workspace.set_meta',
    'integration.workspace.save_checkpoint',
    'integration.workspace.submit',
    'integration.workspace.retry',
    'integration.workspace.discard',
    'integration.workspace.mark_merged',
    'integration.workspace.mark_failed',
    'integration.workspace.quarantine',
)


def _control():
    from lib import integration_control
    return integration_control


def _canonical(path: str, *, cancel=None) -> tuple[Path, Path]:
    # Identity reads that task admission depends on wait as long as the volume
    # does (GIT_STALL_SECONDS window, no total deadline; project_integration.md).
    ic = _control()
    raw = str(path or '').strip()
    if not raw:
        raise ic.IntegrationError('No project path is active')
    candidate = Path(raw).expanduser().resolve()
    if not candidate.exists():
        raise ic.IntegrationError(f'Project path does not exist: {candidate}')
    # One observation binds both values to the same cwd/environment. Do not
    # reuse this identity across calls or publication admission boundaries.
    # Identity reads wait on the volume, not on the work: no wall-clock deadline.
    values = ic._git(candidate, ['rev-parse', '--show-toplevel', '--git-common-dir'],
                     check=True, stall_seconds=ic.GIT_STALL_SECONDS,
                     cancel=cancel).stdout.strip().splitlines()
    if len(values) != 2 or not all(values):
        raise ic.IntegrationError('Incomplete workspace repository identity')
    workspace = Path(values[0]).resolve()
    common = (candidate / values[1]).resolve()
    root = _main_checkout(workspace, common, cancel=cancel)
    # Identical resolved paths have identical repository identity. A linked
    # destination still requires an independent canonical-repository check.
    if root != workspace and ic._common_dir(root) != common:
        raise ic.IntegrationError('Workspace and canonical repository differ')
    return root, workspace


_TRUE_CONFIG = frozenset({'true', 'yes', 'on', '1'})


def _main_checkout(workspace: Path, common: Path, *, cancel=None) -> Path:
    """The canonical checkout of the repository whose common Git directory is COMMON.

    A standard repository keeps that directory as ``.git`` in its main
    checkout, which is then its parent unless the repository is bare or
    ``core.worktree`` moves the checkout. Listing every worktree instead reads
    each registration on the project volume, seconds once hundreds of task
    checkouts exist, so the listing answers only for other layouts.
    """
    ic = _control()
    if common.name == '.git':
        layout = ic._git(workspace, ['config', '--file', str(common / 'config'),
                                     '--get-regexp', r'^core\.(bare|worktree)$'],
                         stall_seconds=ic.GIT_STALL_SECONDS, cancel=cancel)
        settings = dict(line.partition(' ')[::2] for line in layout.stdout.splitlines())
        if (layout.returncode in (0, 1) and 'core.worktree' not in settings
                and settings.get('core.bare', '').strip().lower() not in _TRUE_CONFIG):
            return common.parent
    listing = ic._git(workspace, ['worktree', 'list', '--porcelain'], check=True,
                      stall_seconds=ic.GIT_STALL_SECONDS, cancel=cancel).stdout
    first = next((line[9:] for line in listing.splitlines()
                  if line.startswith('worktree ')), '')
    if not first:
        raise ic.IntegrationError('Git did not identify a canonical worktree')
    return Path(first).resolve()


def _receipt(row: dict) -> dict:
    return dict((row.get('origin') or {}).get(_DELIVERY_KEY) or {})


# Receipt states of a delivery that can never publish: a cancel or a
# reject/rework review settles ``closed``, and an attempt's own outcome is
# sticky. Their checkpoints are kept on purpose, so the bytes such a delivery
# recorded stay identifiable (docs/modules/project_integration.md, "Stale
# residue never blocks a landing").
_CLOSED_OUTCOMES = frozenset({'cancelled', 'failed', 'stopped'})


def disposable_checkpoints(project_root: str, *, user_id: int) -> list[dict]:
    """Unpublished deliveries of this project, with what each recorded as its own.

    Passed to ``stale_residue.prove``: a checkout's uncommitted bytes that are
    exactly such a delivery's own content are abandoned residue, never a
    concurrent writer's work. Only the content proof decides which paths those
    are, so this list grants nothing by itself.
    """
    rows, _events = state.status_rows(str(project_root), user_id=int(user_id))
    return _disposable_evidence(rows)


def persisted_disposable_checkpoints(
    project_root: str, *, user_id: int, data_dir=None,
) -> list[dict]:
    """The same evidence from the persisted authority when no client is attached.

    A standalone tool holds no Sidecar token or port, so the live client can be
    unavailable while the configured authority is healthy and its committed
    rows stay readable. This reads them read-only through the proven active
    SQLite file (``offline_integration``) and applies the same receipt filter;
    it grants no new proof and fails closed when the authority cannot be proven.
    """
    from lib.storage_authority_sql.offline_integration import readonly_status

    # A migrated installation can retain a readable stale SQLite file; its
    # existence is not authority when the deployment selects another backend.
    # Match the debug inspector's fail-closed rule (inspect_conversation).
    from runtime_guards import load_deployment_configuration
    try:
        backend = load_deployment_configuration(os.environ).storage_backend
    except (OSError, RuntimeError, ValueError) as error:
        raise RuntimeError(f'cannot validate storage configuration: {error}') from error
    if backend != 'sqlite':
        raise RuntimeError(
            f'configuration selects {backend}, not SQLite; refusing to read a leftover '
            'SQLite file as the live delivery store')
    if data_dir is None:
        from lib.runtime.runtime_paths import data_root
        data_dir = data_root()
    return _disposable_evidence(readonly_status(
        str(project_root), user_id=int(user_id), data_dir=data_dir)['rows'])


def disposable_checkpoints_or_persisted(
    project_root: str, *, user_id: int, data_dir=None,
) -> list[dict]:
    """The live delivery store, or its persisted rows when only it is unreachable.

    Only a transient storage classification falls back: the read is the one the
    client says may be retried identically, and the persisted read answers the
    same committed rows. A proof is still made solely by ``stale_residue`` from
    the returned evidence; when neither source answers, ``EvidenceUnavailable``
    says so instead of letting a caller read the silence as a negative proof.
    """
    try:
        return disposable_checkpoints(project_root, user_id=user_id)
    except StorageError as live_error:
        if live_error.code not in TRANSIENT_STORAGE_CODES:
            raise
        try:
            return persisted_disposable_checkpoints(
                project_root, user_id=user_id, data_dir=data_dir)
        except Exception as persisted_error:
            from lib.project_mod.stale_residue import EvidenceUnavailable
            raise EvidenceUnavailable(
                f'could not read the delivery store ({live_error}) or its persisted '
                f'rows ({persisted_error})') from persisted_error


def _disposable_evidence(rows) -> list[dict]:
    """Receipts that can never publish, from one project's status rows."""
    found, seen = [], set()
    for row in rows:
        receipt = _receipt(row)
        outcome = str(receipt.get('taskOutcome') or '')
        if not (row.get('state') == 'discarded' or receipt.get('state') == 'closed'
                or outcome in _CLOSED_OUTCOMES):
            continue
        origin = row.get('origin') or {}
        checkpoint = str(row.get('checkpoint_sha') or receipt.get('checkpointSha') or '')
        if not checkpoint or checkpoint in seen:
            continue
        seen.add(checkpoint)
        found.append({'label': f"work {row.get('task_id')} ({outcome or row.get('state')})",
                      'checkpoint': checkpoint,
                      'source_head': str(origin.get('sourceHead') or ''),
                      'source_snapshot': str(origin.get('sourceSnapshot') or '')})
    return found


def _generation(receipt: dict) -> str:
    """The physical attempt whose outcome ``receipt`` records (its generation).

    Every attempt of a project Worker's assignment works under one work id, so
    one receipt outlives its attempts. Both storage authorities drop a write
    naming another generation unless it is the fresh ``working`` receipt that
    opens the next one. Receipts recorded before generations name none.
    """
    value = receipt.get('executorTaskId')
    return value if isinstance(value, str) else ''


def _opens_generation(receipt: dict, executor_task_id: str) -> bool:
    """No receipt yet, or another attempt's receipt that never delivered."""
    if not receipt:
        return True
    return (bool(executor_task_id) and _generation(receipt) != executor_task_id
            and receipt.get('state') != 'delivered')


def _superseded(receipt: dict, executor_task_id: str) -> bool:
    """A settlement of an attempt whose receipt a later attempt has opened."""
    generation = _generation(receipt)
    return bool(executor_task_id and generation and generation != executor_task_id)


def canonical_delivery(origin: dict) -> bool:
    """The receipt proves its delta is committed on the branch.

    A commit-mode delivery says ``delivered`` only once its commit is verified
    reachable from the branch, and a no-change delivery names HEAD. A
    working-tree publication becomes canonical only through its commit
    acknowledgement (``deliveryCheckpoint``): the delta committed or already
    present, or a repository that takes no automatic commits, whose working
    tree is then the publication. A whole-workspace (linear) checkpoint never
    proves one delta, and an entangled or skipped commit leaves it uncommitted.
    """
    receipt = origin.get(_DELIVERY_KEY) or {}
    if receipt.get('state') != 'delivered':
        return False
    if receipt.get('publicationMode') != 'working_tree' or receipt.get('phase') == 'no_changes':
        return True
    acknowledgement = origin.get('deliveryCheckpoint') or {}
    if 'schema' in acknowledgement:
        return False
    status = acknowledgement.get('status')
    return status in ('no_changes', 'disabled') or (
        status == 'committed' and bool(acknowledgement.get('commitSha')))


def _save(row: dict, delivery: dict, **updates: Any) -> dict:
    ic = _control()
    value = dict(delivery, **updates)
    previous = _receipt(row)
    if {k: v for k, v in previous.items() if k != 'updatedAt'} == {
            k: v for k, v in value.items() if k != 'updatedAt'}:
        return previous
    value['updatedAt'] = ic._now()
    # Unlike optional narrative metadata, intent is publication authority.
    # A failed durable write must prevent checkpoint/submission/adoption.
    origin = state.set_workspace_meta(
        project_root=row['project_root'], task_id=row['task_id'],
        patch={_DELIVERY_KEY: value}, user_id=int(row['user_id']), now=ic._now())
    value = dict(origin[_DELIVERY_KEY])
    row['origin'] = origin
    ic._push(row['project_root'], user_id=int(row['user_id']))
    retry = value.get('retry') or {}
    if retry and retry != previous.get('retry'):
        # Optional project projection after durable intent. Narrative is
        # diagnostic context for authorized repair, never a new model task.
        try:
            from lib.conversations.project_brain import record_integration_failure
            record_integration_failure(
                row['project_root'], work_id=row['task_id'], user_id=int(row['user_id']),
                reason=f"{value.get('reason', '')}; retry={retry['condition']}; "
                       f"baseline={retry['baselineSha']}; checkpoint={retry['checkpointSha']}; "
                       f"canonical={retry['sourceSha']}; conflicts={retry.get('conflictPathCount', 0)}")
        except Exception:
            from lib.log import get_logger
            get_logger(__name__).warning('Delivery repair projection pending', exc_info=True)
    return value


def _transient_git_spawn_error(error: BaseException) -> bool:
    import errno
    cause = error.__cause__
    return (isinstance(cause, OSError)
            and cause.errno in {errno.EAGAIN, errno.EINTR, errno.ENOMEM})


def _git_deadline_expired(error: BaseException) -> bool:
    """A Git wall-clock deadline or liveness stall: the immutable inputs are intact.

    Expiry measures the host and volume, not the delivery, so it is retried by
    the next pass instead of settling as a terminal hold.
    """
    import subprocess
    from lib.project_mod.activity_supervised_process import ProcessStalled
    return isinstance(error.__cause__, (subprocess.TimeoutExpired, ProcessStalled))


# Reasons a receipt was blocked with before deadline expiry was retryable.
_LEGACY_GIT_DEADLINE_REASONS = ('timed out after', 'made no progress for')


def _legacy_git_deadline_receipt(receipt: dict) -> bool:
    reason = str(receipt.get('reason') or '')
    return (receipt.get('state') == 'blocked' and not receipt.get('retry')
            and reason.startswith('git ')
            and any(label in reason for label in _LEGACY_GIT_DEADLINE_REASONS))


def _legacy_transient_capture_receipt(receipt: dict) -> bool:
    reason = str(receipt.get('reason') or '')
    return (receipt.get('state') == 'blocked' and not receipt.get('retry')
            and reason.startswith('git ')
            and any(label in reason for label in (
                '[Errno 11]', '[Errno 4]', '[Errno 12]')))


def _publication_hold(row: dict, receipt: dict) -> dict | None:
    from lib.project_mod.task_delta_delivery import checkpoint_contained, checkpoint_has_no_delta
    if receipt.get('taskOutcome') == 'completed' and (
            checkpoint_has_no_delta(row) or checkpoint_contained(row)):
        return None
    from lib.project_dispatch.publication import CLOSED, closed_cause, publication_reason
    reason = publication_reason(row, receipt)
    if reason == CLOSED and receipt.get('state') != 'delivered':
        return _close(row, receipt, closed_cause(row, receipt, afresh=False))
    if reason:
        return _save(row, receipt, state='blocked', phase='workspace_adoption',
                     reason=reason, retry=None)
    return None


def _close(row: dict, receipt: dict, cause: str) -> dict:
    """Settle a delivery its assignment can never publish: nothing is left to act on.

    ``closed`` is terminal and asks the receiver for nothing; the checkpoint and
    its refs stay, so a successor may still merge it.
    """
    from lib.project_dispatch.publication import CLOSED
    return _save(row, receipt, state='closed', phase=receipt.get('phase') or 'workspace_adoption',
                 reason=f'{CLOSED}: assignment {cause}; checkpoint retained without publication',
                 retry=None)


def release_publication_hold(project_path: str, task_id: str, *, user_id: int) -> dict:
    """Mark a publication hold pending once its live fence clears; never publish.

    The caller holds repository admission, as the publication pin does. A hold
    written before the pin otherwise stays visible as a refusal until the
    receiver's next pass; the receiver still delivers and rechecks every fence.
    """
    ic = _control()
    row = state.get_workspace(str(ic._repo_root(project_path)), str(task_id), user_id=user_id)
    if not row:
        return {}
    from lib.project_dispatch.publication import forget_assignment_decision, publication_reason
    # A release follows a commit of the row's assignment: decide it afresh,
    # here and on the receiver's next pass, even when this attempt fails.
    forget_assignment_decision(row)
    receipt = _receipt(row)
    if receipt.get('state') == 'preserved' or (
            receipt.get('state') == 'blocked' and receipt.get('taskOutcome') == 'completed'):
        # A cancel or a reject/rework review also commits to the assignment: a
        # hold it made final closes now, whatever kept it before.
        from lib.project_dispatch.publication import closed_cause
        from lib.project_mod.task_delta_delivery import checkpoint_contained, checkpoint_has_no_delta
        landed = receipt.get('taskOutcome') == 'completed' and (
            checkpoint_has_no_delta(row) or checkpoint_contained(row))
        cause = '' if landed else closed_cause(row, receipt)
        if cause:
            return _close(row, receipt, cause)
    if (receipt.get('state') != 'blocked' or receipt.get('taskOutcome') != 'completed'
            or not str(receipt.get('reason') or '').startswith('project_publication_')):
        return receipt
    if publication_reason(row, receipt):
        forget_assignment_decision(row)
        return receipt
    return _save(row, receipt, state='pending', reason='')


# Receipts that settle a publication without delivering it: news to the
# Worker's Coordinator only (lib.project_dispatch.continuation.HELD_DELIVERY).
_HELD_STATES = frozenset({'blocked', 'failed', 'preserved'})
# Receipts no later pass changes: delivered, preserved (an attempt that did not
# complete) and closed (an assignment that can never publish, ``_close``).
_FINAL_STATES = frozenset({'delivered', 'preserved', 'closed'})


def _wake_delivered_dependents(row: dict, receipt: dict | None) -> None:
    """Notify from the receiver's unlocked return, never from its save callback.

    Ref publication is insufficient. A successful delivered ACK or a durable
    delivered reread after uncertain ACK/crash is required. Readiness still
    checks exact task association, checkpoint, review and publication pins.
    A held receipt (blocked, failed, preserved) wakes the Worker's idle
    Coordinator instead: it is the one who acts on its reason.
    """
    from lib.project_dispatch.admission import KEY
    binding = (row.get('origin') or {}).get(KEY)
    state_name = (receipt or {}).get('state')
    if not isinstance(binding, dict) or state_name not in _HELD_STATES | {'delivered'}:
        return
    try:
        latest = state.get_workspace(row['project_root'], row['task_id'], user_id=int(row['user_id']))
        if (_receipt(latest).get('state') != state_name
                or (latest.get('origin') or {}).get(KEY) != binding
                or binding['owner'] != latest['user_id']
                or binding['projectPath'] != latest['project_root']):
            return
        if state_name != 'delivered':
            from lib.project_dispatch.recovery import wake_coordinators
            wake_coordinators(binding['owner'], binding['projectPath'])
            return
        from lib.project_dispatch.recovery import wake_project_dependents
        wake_project_dependents(binding['owner'], binding['projectPath'], binding['assignmentId'])
    except Exception:
        from lib.log import get_logger
        get_logger(__name__).warning('Delivered dependency wake retained for recovery task=%s',
                                     row['task_id'], exc_info=True)


def _wake_workspace_dependents(project_path: str, task_id: str, user_id: int,
                               receipt: dict | None) -> None:
    if not receipt or receipt.get('state') not in _HELD_STATES | {'delivered'}:
        return
    try:
        root = str(_control()._repo_root(project_path))
        row = state.get_workspace(root, str(task_id), user_id=user_id)
        _wake_delivered_dependents(row, receipt)
    except Exception:
        from lib.log import get_logger
        get_logger(__name__).warning('Delivered dependency wake read retained for recovery task=%s',
                                     task_id, exc_info=True)


def bind_task_workspace(project_path: str, task_id: str, *, user_id: int,
                        conversation_id: str = '', title: str = '',
                        cancel=None, executor_task_id: str = '') -> dict | None:
    """Register only the linked checkout actually selected by this task.

    Never silently move a task away from dirty canonical context. Existing
    registration wins; a canonical checkout without registration is unchanged.
    ``cancel`` is the starting task's Stop: binding reads observe it.

    ``executor_task_id`` names the physical attempt that starts in the checkout
    (only a start binding passes it). A receipt another attempt left there,
    preserved, held, failed or restart-paused but never delivered, predates
    this attempt's work: it reopens as this attempt's generation, ``working``
    with nothing captured, so this attempt's own settlement decides delivery.
    """
    ic = _control()
    user_id = ic._require_user_id(user_id)
    root, workspace = _canonical(project_path, cancel=cancel)
    row = state.find_workspace(str(root), str(task_id), user_id=user_id)
    if row is None:
        if root == workspace:
            return None
        # Storage claims this normalized physical checkout atomically across
        # users. UI status pagination is neither ownership nor authorization.
        target_head = ic._rev(root, 'HEAD')
        workspace_head = ic._rev(workspace, 'HEAD')
        base = ic._git(root, ['merge-base', target_head, workspace_head], check=True,
                       stall_seconds=ic.GIT_STALL_SECONDS, cancel=cancel).stdout.strip()
        state.register_workspace(
            project_root=str(root), task_id=str(task_id), title=title or str(task_id),
            workspace_path=str(workspace), base_sha=base,
            managed=False, user_id=user_id, now=ic._now())
        row = state.get_workspace(str(root), str(task_id), user_id=user_id)
    actual = Path(row['workspace_path']).resolve()
    if not actual.is_dir() or ic._common_dir(actual) != ic._common_dir(root):
        raise ic.IntegrationError('Registered workspace is unavailable; refusing wrong-root fallback')
    delivery = _receipt(row)
    if _opens_generation(delivery, executor_task_id):
        # No repository admission: a start never waits for a publication. The
        # storage authority orders this against settlement and the receiver
        # (``_delivery_patch``): it accepts this fresh ``working`` receipt and
        # drops any later write naming an earlier attempt, so an old receipt's
        # capture or publication decision cannot overwrite this generation.
        if delivery:
            logger.info('[WorkspaceDelivery] attempt %s reopens work=%s from %s (%s) of %s',
                        executor_task_id, task_id, delivery.get('state'),
                        delivery.get('reason') or delivery.get('taskOutcome') or '-',
                        _generation(delivery) or 'an earlier attempt')
        origin = row.get('origin') or {}
        branch = (origin.get('sourceRef') if origin.get('executionMode') == 'isolated-task'
                  else ic._git(root, ['symbolic-ref', '-q', 'HEAD'],
                               stall_seconds=ic.GIT_STALL_SECONDS, cancel=cancel).stdout.strip())
        generation = {'executorTaskId': executor_task_id} if executor_task_id else {}
        delivery = _save(row, {}, state='working', targetRef=branch,
                         baseHead=ic._rev(root, 'HEAD'), conversationId=conversation_id,
                         reason='', taskOutcome='', **generation)
    return {'canonicalRoot': str(root), 'workspacePath': str(actual),
            'workId': str(task_id), 'delivery': delivery}


def settle_task_workspace(project_path: str, task_id: str, *, user_id: int,
                          outcome: str, executor_task_id: str = '') -> dict | None:
    """Persist intent and deliver automatic tasks before returning (receiver lanes)."""
    result = _settle_task_workspace(project_path, task_id, user_id=user_id, outcome=outcome,
                                    deliver=True, save_paused_work=True,
                                    executor_task_id=executor_task_id)
    _wake_workspace_dependents(project_path, task_id, user_id, result)
    return result


def record_task_workspace_intent(project_path: str, task_id: str, *, user_id: int,
                                  outcome: str, executor_task_id: str = '',
                                  save_paused_work: bool = False) -> dict | None:
    """Persist terminal intent; the integration worker captures and delivers it.

    Task completion is acknowledged here, never after a merge (owner decision
    2026-11-11); it passes ``save_paused_work`` so a restart pause still saves
    its local checkout's work in progress first. Boot handoff records only.
    """
    return _settle_task_workspace(
        project_path, task_id, user_id=user_id, outcome=outcome, deliver=False,
        save_paused_work=save_paused_work, executor_task_id=executor_task_id)


def _settle_task_workspace(project_path: str, task_id: str, *, user_id: int,
                           outcome: str, deliver: bool, save_paused_work: bool,
                           executor_task_id: str = '') -> dict | None:
    """Persist intention BEFORE checkpoint/submit, so restart can finish it.

    ``deliver`` captures, merges and publishes before returning; otherwise the
    receipt's durable write is the debt the integration worker's receiver
    lanes act on, and reclaiming a delivered checkout is theirs too.

    A restart pause (``interrupted``) owes nothing yet: the receipt stays
    ``working`` and nothing is captured, preserved or published until a later
    attempt of the same task settles it. A local checkout still saves its work
    in progress at its WIP ref (never publication authority), because its
    volume may not outlive the restart. Failed/cancelled/stopped remain sticky
    within the receipt's generation; both storage authorities refuse to change a
    recorded denial. ``executor_task_id`` names the settling attempt: once a
    later attempt opened the receipt, an earlier attempt's settlement is stale.
    """
    ic = _control()
    from lib.tasks_pkg.workspace_delivery import RESTART_INTERRUPTED
    if outcome not in {'completed', 'failed', 'cancelled', 'stopped', RESTART_INTERRUPTED}:
        raise ic.IntegrationError('Unknown task outcome; publication denied')
    # A delivered automatic task may have reclaimed its source clone after
    # durable completion. Terminal receipts remain idempotent without opening
    # that removed checkout again.
    canonical, _selected = _canonical(project_path)
    existing = state.find_workspace(str(canonical), str(task_id), user_id=user_id)
    if existing and _superseded(_receipt(existing), executor_task_id):
        logger.info('[WorkspaceDelivery] settlement of attempt %s ignored for work=%s: '
                    'attempt %s owns the receipt', executor_task_id, task_id,
                    _generation(_receipt(existing)))
        return _receipt(existing)
    if existing and _receipt(existing).get('state') in _FINAL_STATES:
        if _receipt(existing).get('state') == 'delivered':
            held = _publication_hold(existing, _receipt(existing))
            if held is not None:
                return held
            if deliver:
                _reclaim_completed_source(existing)
        return _receipt(existing)
    bound = bind_task_workspace(project_path, task_id, user_id=user_id)
    if bound is None:
        return None
    # Capture and publication act only on receipts that ask for action, and each
    # rereads its receipt under repository admission; a working receipt is never
    # one. Recording a working receipt's outcome therefore needs only this
    # checkout's admission, which also orders settlements of one generation
    # (completion, boot handoff, recovery). Any other receipt is a revocation
    # that repository admission still linearizes with publication.
    with ic._destination_admission(Path(bound['workspacePath'])):
        row = state.get_workspace(bound['canonicalRoot'], str(task_id), user_id=user_id)
        if _receipt(row).get('state') == 'working':
            receipt, paused, decided = _record_terminal_intent(row, outcome, executor_task_id)
        else:
            with ic._repo_lock(bound['canonicalRoot']):
                row = state.get_workspace(bound['canonicalRoot'], str(task_id), user_id=user_id)
                receipt, paused, decided = _record_terminal_intent(row, outcome, executor_task_id)
    if decided:
        return receipt
    if paused:
        if save_paused_work:
            # Outside repository admission: the save walks the whole checkout.
            _save_paused_checkout(bound['canonicalRoot'], str(task_id), user_id)
        return receipt
    if deliver and (row.get('origin') or {}).get('executionMode') == 'isolated-task':
        result = _settle_registered(row, receipt)
        if result.get('state') not in _FINAL_STATES:
            ic._start_or_wake_worker()
        return result
    ic._start_or_wake_worker()
    return receipt


def _record_terminal_intent(row: dict, outcome: str,
                            executor_task_id: str) -> tuple[dict, bool, bool]:
    """Record OUTCOME on ROW's receipt: ``(receipt, paused, decided)``.

    ``decided`` means the receipt already settled this work (another attempt's
    generation, a terminal state or a publication hold) and is the result.
    """
    from lib.tasks_pkg.workspace_delivery import RESTART_INTERRUPTED
    receipt = _receipt(row)
    if _superseded(receipt, executor_task_id):
        return receipt, False, True
    if receipt.get('state') in _FINAL_STATES:
        if receipt.get('state') == 'delivered':
            held = _publication_hold(row, receipt)
            if held is not None:
                return held, False, True
        return receipt, False, True
    previous = receipt.get('taskOutcome')
    original_outcome = previous if previous in {'failed', 'cancelled', 'stopped'} else outcome
    if original_outcome == RESTART_INTERRUPTED:
        if receipt.get('state') != 'working' or previous != RESTART_INTERRUPTED:
            # A capture taken before the pause predates the resumed work.
            receipt = _save(row, receipt, state='working', taskOutcome=RESTART_INTERRUPTED,
                            checkpointSha='', reason='')
        return receipt, True, False
    if receipt.get('taskOutcome') != original_outcome or receipt.get('state') == 'working':
        receipt = _save(row, receipt, state='pending', phase='checkpoint',
                        taskOutcome=original_outcome, reason='')
    return receipt, False, False


def _save_paused_checkout(canonical_root: str, task_id: str, user_id: int) -> None:
    """Save a paused task's local checkout; a failed save leaves the pause receipt standing."""
    try:
        saved = _control().save_workspace_wip(canonical_root, task_id, user_id=user_id)
    except Exception as error:
        logger.warning('Paused checkout work not saved task=%s: %s', task_id, error)
        return
    if saved:
        logger.info('[WorkspaceDelivery] paused checkout work saved task=%s wip=%s', task_id, saved)


def retry_task_delivery(project_path: str, task_id: str, *, user_id: int) -> dict:
    """Explicit retry of an owned frozen automatic checkpoint, never candidate.

    A repair checkpoints its registered source through the existing API first.
    Retry cannot upgrade a cancelled/failed task outcome, recapture a live writer,
    reopen terminal delivery or transfer another task's publication authority.
    """
    ic = _control()
    owner = ic._require_user_id(user_id)
    root = str(ic._repo_root(project_path))
    def admitted(row, receipt):
        return ((row.get('origin') or {}).get('executionMode') == 'isolated-task'
                and receipt.get('taskOutcome') == 'completed'
                and receipt.get('state') not in _FINAL_STATES
                and row['state'] != 'discarded' and bool(row.get('checkpoint_sha')))

    with ic._repo_lock(root):
        row = state.get_workspace(root, task_id, user_id=owner)
        receipt = _receipt(row)
        if not admitted(row, receipt):
            raise ic.IntegrationError('Only an unpublished completed owned task checkpoint can retry delivery')
        captured = _checkpoint_identity(row)
    from lib.project_mod.delivery_retry import prepare_conflict_repair
    repair = prepare_conflict_repair(row, receipt)
    with ic._repo_lock(root):
        latest = state.get_workspace(root, task_id, user_id=owner)
        current = _receipt(latest)
        if (not admitted(latest, current) or _checkpoint_identity(latest) != captured
                or current != receipt):
            raise ic.IntegrationError('Repair authority changed during preparation; refresh and retry')
        def persist():
            return _save(latest, current, state='pending', phase='checkpoint',
                         checkpointSha=latest['checkpoint_sha'], repair=repair, retry=None, reason='')
        if repair:
            from lib.project_mod.delivery_retry import pin_receipt
            ref = f'refs/tofu/delivery-repairs/u{owner}/{ic._safe_task(task_id)}'
            receipt = pin_receipt(Path(root), ref, repair['checkpointSha'], persist)
        else:
            receipt = persist()
    ic._start_or_wake_worker()
    return {'ok': True, 'workId': task_id, 'state': 'pending', 'delivery': receipt}


def _settle_registered(row: dict, receipt: dict) -> dict:
    result = _settle_registered_delivery(row, receipt)
    if result.get('state') == 'delivered':
        _reclaim_completed_source(row)
    elif result.get('state') == 'preserved':
        _retire_discarded_checkout(row)
    _wake_delivered_dependents(row, result)
    return result


def _retire_discarded_checkout(row: dict) -> None:
    """A discard kept a local checkout an attempt was working in; that attempt has now settled."""
    try:
        _control().retire_discarded_checkout(row['project_root'], row['task_id'],
                                             user_id=int(row['user_id']))
    except Exception as error:
        logger.warning('Discarded checkout retained task=%s: %s', row.get('task_id', '?'), error)


def _retained_under_earlier_rule(row: dict) -> bool:
    """A delivered source kept by a reclamation rule that has since changed.

    Only cleanup remains for it: a delivery that still owes its commit
    acknowledgement (``_checkpoint_delivered_workspace``) is ordinary work.
    """
    from lib.project_mod.task_delta_delivery import RECLAMATION_RULE
    origin = row.get('origin') or {}
    receipt = origin.get('delivery') or {}
    owes_commit = ('deliveryCheckpoint' not in origin
                   and receipt.get('taskOutcome') == 'completed'
                   and receipt.get('publicationMode') == 'working_tree')
    return (receipt.get('state') == 'delivered' and not owes_commit
            and origin.get('sourceRetirement') == 'retained'
            and origin.get('sourceRetirementRule') != RECLAMATION_RULE)


def _reclaim_completed_source(row: dict, *, reconsider: bool = False) -> None:
    """Acknowledge source retirement once; transient errors use the existing worker.

    This marker records cleanup only. It neither grants publication authority
    nor changes the terminal delivery receipt. Retained checkouts are not
    repeatedly scanned: the marker names the reclamation rule that kept one
    (``task_delta_delivery.RECLAMATION_RULE``), and only one kept under an
    earlier rule is reconsidered, once, from its project lane's backlog
    (``reconsider``). Retired placeholders, missing ACKs and busy leases
    remain retryable.
    """
    origin = row.get('origin') or {}
    if (not row.get('managed') or origin.get('executionMode') != 'isolated-task'
            or origin.get('sourceRetirement') == 'reclaimed'):
        return
    if origin.get('sourceRetirement') == 'retained':
        marker = Path(row['workspace_path']) / '.git'
        if ((marker.exists() or marker.is_symlink())
                and not (reconsider and _retained_under_earlier_rule(row))):
            return
    ic = _control()
    root, task_id, owner = row['project_root'], row['task_id'], int(row['user_id'])
    try:
        from lib.project_mod.task_delta_delivery import checkpoint_has_no_delta, reclaim_delivered_workspace
        from lib.project_mod.workspace_lease import workspace_claims_lease
        row = state.get_workspace(root, task_id, user_id=owner)
        with workspace_claims_lease(
                [('metadata', root), ('tree', row['workspace_path'])], timeout=0.0):
            latest = state.get_workspace(root, task_id, user_id=owner)
            receipt = _receipt(latest)
            if (_checkpoint_identity(latest) != _checkpoint_identity(row)
                    or receipt.get('state') != 'delivered'
                    or receipt.get('taskOutcome') != 'completed'):
                return
            from lib.project_dispatch.publication import publication_reason
            if publication_reason(latest, receipt) and not checkpoint_has_no_delta(latest):
                return
            reclaimed = reclaim_delivered_workspace(latest)
            from lib.project_mod.task_delta_delivery import RECLAMATION_RULE
            with ic._repo_lock(root):
                origin = state.set_workspace_meta(
                    project_root=root, task_id=task_id, user_id=owner, now=ic._now(),
                    patch={'sourceRetirement': 'reclaimed' if reclaimed else 'retained',
                           'sourceRetirementRule': RECLAMATION_RULE})
        if reclaimed:
            _retire_task_refs(dict(latest, origin=origin))
    except Exception as cleanup_error:
        logger.warning('Completed source clone retained for retry: %s', cleanup_error)


def _delivered_commit(row: dict) -> tuple[str, str] | None:
    """``(branch ref, commit)``: a commit whose history holds ROW's delivered delta, or None.

    Only a completed delivery that ``canonical_delivery`` accepts and that names
    commit evidence qualifies: a commit-mode delivery's verified commit (HEAD
    itself when HEAD already held the delta), or a working-tree delivery's
    commit acknowledgement. A repository that takes no automatic commits
    (``disabled``) holds the delta outside Git's history.
    """
    origin = row.get('origin') or {}
    receipt = _receipt(row)
    if receipt.get('taskOutcome') != 'completed' or not canonical_delivery(origin):
        return None
    if receipt.get('publicationMode') != 'working_tree' or receipt.get('phase') == 'no_changes':
        branch, commit = receipt.get('targetRef'), receipt.get('targetSha')
    else:
        acknowledgement = origin.get('deliveryCheckpoint') or {}
        branch = acknowledgement.get('branchRef')
        commit = acknowledgement.get('commitSha') or (
            acknowledgement.get('headSha') if acknowledgement.get('status') == 'no_changes' else '')
    if not branch:
        # A no-change delivery names HEAD, not its branch: the checkout's current one.
        ic = _control()
        current = ic._git(Path(row['project_root']), ['symbolic-ref', '-q', 'HEAD'],
                          stall_seconds=ic.GIT_STALL_SECONDS)
        branch = current.stdout.strip() if current.returncode == 0 else ''
    if not (isinstance(branch, str) and branch.startswith('refs/heads/') and commit):
        return None
    return branch, commit


def _retire_task_refs(row: dict) -> None:
    """Drop a reclaimed delivered task's own refs once its branch holds its delta.

    Nothing reads them again: a delivered receipt never reopens
    (``_opens_generation``), so no later attempt restores this checkout. Rows
    that are preserved, discarded or not yet delivered, and deliveries whose
    delta is not in the branch's history, keep every ref. Retirement is
    cleanup: a refusal or failure keeps the refs and changes no receipt.
    """
    origin = row.get('origin') or {}
    if (not row.get('managed') or origin.get('executionMode') != 'isolated-task'
            or origin.get('sourceRetirement') != 'reclaimed'):
        return
    try:
        proof = _delivered_commit(row)
        if proof is None:
            return
        retired = _control().retire_task_refs(
            Path(row['project_root']), int(row['user_id']), str(row['task_id']),
            branch=proof[0], delivered=proof[1], checkpoint=_receipt(row).get('checkpointSha') or '')
    except Exception as error:
        logger.warning('[WorkspaceDelivery] refs of delivered task %s kept: %s',
                       row.get('task_id', '?'), error)
        return
    if retired:
        logger.info('[WorkspaceDelivery] retired refs of delivered task %s: %s',
                    row.get('task_id', '?'), ', '.join(retired))


def _checkpoint_delivered_workspace(row: dict) -> None:
    """Commit a delivered task once the repository opted into automatic commits.

    A Coordinator-reviewed project delivery is committed as exactly its own
    delta (``commit_delivered_task_delta``); the review is its verification.
    Other tasks keep the whole-workspace checkpoint with its coalescing policy
    and verification gates. A terminal receipt proves task outcome, never the
    opt-in. One acknowledgement on the existing origin avoids rescanning cold
    history; a transient refusal records none, so the next pass retries.

    Recording it wakes the delivery's dependents again: readiness counts a
    working-tree publication only from this acknowledgement on
    (``canonical_delivery``), so the wake at its delivered ACK found them waiting.
    """
    origin = row.get('origin') or {}
    receipt = _receipt(row)
    if (origin.get('executionMode') != 'isolated-task'
            or 'deliveryCheckpoint' in origin
            or receipt.get('state') != 'delivered'
            or receipt.get('taskOutcome') != 'completed'
            or receipt.get('publicationMode') != 'working_tree'):
        return
    try:
        from lib.project_dispatch.publication import publication_reason
        if publication_reason(row, receipt):
            return
        from lib.project_dispatch.admission import KEY
        if KEY in origin:
            result = _commit_reviewed_delivery(row)
            if result is None:
                return
        else:
            from lib.linear_git_checkpoint import settle_task_checkpoint
            from lib.project_mod.task_delta_delivery import delivered_paths
            task = {'id': row['task_id'], 'convId': origin.get('conversationId', ''),
                    'status': 'done', 'finishReason': 'stop'}
            result = settle_task_checkpoint(task, user_id=int(row['user_id']),
                                            project_path=row['project_root'],
                                            own_paths=delivered_paths(row))
            if result and result.get('status') == 'deferred':
                return
        acknowledgement = result or {'status': 'disabled'}
        acknowledged = state.set_workspace_meta(
            project_root=row['project_root'], task_id=row['task_id'],
            user_id=int(row['user_id']), now=_control()._now(),
            patch={'deliveryCheckpoint': acknowledgement})
    except Exception as error:
        logger.warning('Delivered workspace checkpoint retained for retry: %s', error)
        return
    if acknowledged.get('sourceRetirement') == 'reclaimed':
        # Reclamation ran before this acknowledgement put the delta on the branch.
        _retire_task_refs(dict(row, origin=acknowledged))
    if acknowledgement.get('status') == 'committed':
        # The branch moved: the next Worker, often a dependent woken below,
        # takes a spare already at the new HEAD.
        from lib.project_mod import git_object_maintenance, task_spares
        task_spares.ensure(Path(row['project_root']))
        git_object_maintenance.run_when_due(Path(row['project_root']))
    _wake_delivered_dependents(row, receipt)


def _commit_reviewed_delivery(row: dict) -> dict | None:
    from lib.linear_git_checkpoint import is_enabled
    if not is_enabled(row['project_root']):
        return {'status': 'disabled'}
    from lib.project_mod.task_delta_delivery import commit_delivered_task_delta
    result = commit_delivered_task_delta(row)
    if result is not None:
        logger.info('[WorkspaceDelivery] reviewed delivery commit task=%s status=%s commit=%s reason=%s',
                    row['task_id'], result.get('status'), result.get('commitSha', ''),
                    result.get('reason', ''))
    return result


def _settle_registered_delivery(row: dict, receipt: dict) -> dict:
    ic = _control()
    root, task_id, user_id = row['project_root'], row['task_id'], int(row['user_id'])
    if (receipt.get('state') in {'pending', 'blocked'} and row['state'] != 'discarded'
            and not Path(root).is_dir()):
        # Capture and publication both need the canonical root. Without it the
        # worktree lease (its common directory is gone) and Git (its cwd is
        # gone) refused in turn, so every pass rewrote the receipt and that
        # write made the next pass due. One stable hold is written once; the
        # first pass that sees the root again resumes it as an admission hold.
        return _save(row, receipt, state='blocked', phase=receipt.get('phase') or 'checkpoint',
                     reason=_PROJECT_ROOT_MISSING)
    from lib.project_mod.workspace_lease import WorkspaceBusyError, workspace_write_lease
    try:
        failed_capture = (receipt.get('state') == 'blocked'
                          and receipt.get('phase') == 'checkpoint'
                          and receipt.get('taskOutcome') == 'completed'
                          and not receipt.get('retry')
                          # Older publication holds used the capture phase even
                          # though the immutable checkpoint was already ready.
                          and not str(receipt.get('reason') or '').startswith('project_publication_')
                          # An expired Git deadline is not a capture verdict.
                          and not _legacy_git_deadline_receipt(receipt)
                          # Admission holds refused the capture before it ran;
                          # each clears by itself and is retried on the next pass.
                          and receipt.get('reason') not in {
                              'task_background_commands_running',
                              'task_child_agents_running',
                              'workspace_busy',
                              _PROJECT_ROOT_MISSING})
        retry_legacy_capture = _legacy_transient_capture_receipt(receipt)
        recapture_transient = (receipt.get('state') == 'pending'
                               and receipt.get('phase') == _RETRYABLE_CAPTURE_PHASE
                               or retry_legacy_capture)
        frozen = (not recapture_transient and not failed_capture
                  and (row.get('origin') or {}).get('executionMode') == 'isolated-task'
                  and row['state'] == 'checkpointed'
                  and receipt.get('taskOutcome') == 'completed'
                  and receipt.get('checkpointSha') == row.get('checkpoint_sha')
                  and bool(row.get('checkpoint_sha')))
        captured_identity = _checkpoint_identity(row)
        # Once captured, recovery consumes immutable objects. The source may
        # have unrelated ongoing edits; only fresh capture needs its writer
        # lease. Canonical publication and descendants remain independently
        # fenced below and in the delta receiver.
        admission = (nullcontext() if frozen else
                     workspace_write_lease(row['workspace_path'], timeout=0.0))
        with admission:
            row = state.get_workspace(root, task_id, user_id=user_id)
            receipt = _receipt(row)
            if frozen and _checkpoint_identity(row) != captured_identity:
                raise ic.IntegrationError('checkpoint_changed_during_recovery')
            if receipt.get('state') == 'working':
                # A later attempt reopened the receipt and is executing in the
                # checkout; its own settlement captures and delivers it.
                return receipt
            if receipt.get('state') in _FINAL_STATES:
                held = _publication_hold(row, receipt) if receipt.get('state') == 'delivered' else None
                return held if held is not None else receipt
            if row['state'] == 'discarded':
                from lib.tasks_pkg.background_commands import task_has_running_commands
                if task_has_running_commands(task_id=task_id, user_id=user_id):
                    return _save(row, receipt, state='blocked', phase='checkpoint',
                                 reason='task_background_commands_running')
                return _save(row, receipt, state='preserved', reason='Workspace was explicitly discarded')
            automatic = (row.get('origin') or {}).get('executionMode') == 'isolated-task'
            if automatic:
                from lib.tasks_pkg.background_commands import task_has_running_commands
                if task_has_running_commands(task_id=task_id, user_id=user_id):
                    return _save(row, receipt, state='blocked', phase='checkpoint',
                                 reason='task_background_commands_running')
                from lib.swarm.integration import task_has_running_agents
                if task_has_running_agents(task_id=task_id, user_id=user_id):
                    return _save(row, receipt, state='blocked', phase='checkpoint',
                                 reason='task_child_agents_running')
            captured_task = (automatic and not recapture_transient and not failed_capture
                             and row['state'] == 'checkpointed'
                             and receipt.get('checkpointSha') == row.get('checkpoint_sha')
                             and bool(row.get('checkpoint_sha')))
            if not captured_task and row['state'] not in {'ready', 'integrating', 'merged', 'quarantined', 'failed'}:
                if failed_capture and not retry_legacy_capture:
                    return receipt
                try:
                    ic.checkpoint_workspace(root, task_id, user_id=user_id)
                except Exception as exc:
                    if not _transient_git_spawn_error(exc):
                        raise
                    return _save(row, receipt, state='pending', phase=_RETRYABLE_CAPTURE_PHASE,
                                 reason=f'retryable git spawn failure: {exc}'[:900],
                                 checkpointSha=row.get('checkpoint_sha') or '')
                row = state.get_workspace(root, task_id, user_id=user_id)
                if automatic:
                    with ic._repo_lock(root):
                        row = state.get_workspace(root, task_id, user_id=user_id)
                        receipt = _receipt(row)
                        if receipt.get('state') == 'working':
                            return receipt
                        receipt = _save(row, receipt, checkpointSha=row['checkpoint_sha'])
            if receipt.get('taskOutcome') != 'completed':
                from lib.project_dispatch.publication import closed_cause
                cause = closed_cause(row, receipt)
                if cause:
                    return _close(row, receipt, cause)
                return _save(row, receipt, state='preserved', phase='checkpoint',
                             reason='Task did not complete; checkpoint retained without publication')
            held = _publication_hold(row, receipt)
            if held is not None:
                return held
            if automatic:
                # Merge computation consumes immutable objects, not the source checkout.
                # Leave source admission below; publication saves fence the row.
                captured = row
            else:
                return _settle_explicit_checkpoint(row, receipt)
        result = _deliver_task_delta(captured, receipt)
        return result
    except WorkspaceBusyError:
        with ic._repo_lock(root):
            row = state.get_workspace(root, task_id, user_id=user_id)
            receipt = _receipt(row)
            if receipt.get('state') == 'delivered' and receipt.get('taskOutcome') == 'completed':
                held = _publication_hold(row, receipt)
                if held is not None:
                    return held
            if receipt.get('state') in _FINAL_STATES or receipt.get('taskOutcome') != 'completed':
                return receipt
            if row['state'] == 'discarded':
                return _save(row, receipt, state='preserved', phase='checkpoint',
                             reason='Workspace was explicitly discarded')
            return _save(row, receipt, state='blocked', phase='checkpoint',
                         reason='workspace_busy')
    except Exception as exc:
        row = state.get_workspace(root, task_id, user_id=user_id)
        receipt = _receipt(row)
        if receipt.get('state') == 'delivered' and receipt.get('taskOutcome') == 'completed':
            held = _publication_hold(row, receipt)
            if held is not None:
                return held
        if receipt.get('state') in _FINAL_STATES | {'working'}:
            return receipt
        if _transient_git_spawn_error(exc):
            return _save(row, receipt, state='pending', phase=_RETRYABLE_CAPTURE_PHASE,
                         reason=f'retryable git spawn failure: {exc}'[:900],
                         checkpointSha=row.get('checkpoint_sha') or '')
        if _git_deadline_expired(exc):
            # Pending keeps the phase: a captured checkpoint is merged again
            # from its immutable commits, never recaptured.
            return _save(row, receipt, state='pending', phase=receipt.get('phase') or 'checkpoint',
                         reason=f'retryable git deadline: {exc}'[:900])
        permanent = any(term in str(exc).lower() for term in ('forbidden', 'prohibited', 'not allowed'))
        return _save(row, receipt, state='failed' if permanent else 'blocked',
                     phase=receipt.get('phase') or 'checkpoint', reason=str(exc)[:900])


def _settle_explicit_checkpoint(row: dict, receipt: dict) -> dict:
    ic = _control()
    root, task_id, user_id = row['project_root'], row['task_id'], int(row['user_id'])
    held = _publication_hold(row, receipt)
    if held is not None:
        return held
    publication = ic.task_publication_checkpoint(row)
    if publication == (row.get('origin') or {}).get('inputHeadSha'):
        return _save(row, receipt, state='delivered', phase='no_changes', reason='',
                     headSha=publication, targetSha=publication)
    receipt = _save(row, receipt, state='pending', phase='integration', reason='')
    if row['state'] in {'running', 'checkpointed'}:
        ic.submit_workspace(root, task_id, user_id=user_id)
    return receipt


def _canonical_in_use(root: Path, conversation_id: str, user_id: int) -> bool:
    # Background publication is stricter than the advisory model-facing guard:
    # presence failure must not authorize a checkout mutation.
    from lib import presence
    try:
        peers = presence.snapshot(str(root), user_id=user_id).get('peers') or []
        return any(p.get('convId') != conversation_id for p in peers)
    except Exception as diagnostic_error:
        logger.debug('_canonical_in_use failure handled: %s', type(diagnostic_error).__name__)
        return True


def _checkpoint_identity(row: dict) -> tuple:
    from lib.project_dispatch.admission import KEY
    origin = row.get('origin') or {}
    return (row['state'], row.get('checkpoint_sha'), row['workspace_path'],
            origin.get('sourceSnapshot'), origin.get('inputBaseSha'), origin.get('inputHeadSha'),
            KEY in origin, origin.get(KEY))


def _deliver_task_delta(row: dict, receipt: dict) -> dict:
    from lib.project_mod.task_delta_delivery import deliver_task_delta
    captured = _checkpoint_identity(row)

    def save_exact(latest, current, **updates):
        # The delta receiver calls its save boundary under the repository lock,
        # including the durable intent immediately before git apply. Fence the
        # mutable registration, independently of uncheckpointed source bytes.
        if (_checkpoint_identity(latest) != captured or latest['state'] == 'discarded'
                or (current.get('repair') or {}) != (receipt.get('repair') or {})):
            raise _control().IntegrationError('checkpoint_changed_during_validation')
        return _save(latest, current, **updates)

    return deliver_task_delta(row, receipt, save_exact)


def deliver_registered_workspace(project_path: str, task_id: str, *, user_id: int) -> dict:
    """Adopt the checkpoint, then notify after ACK and all publication release."""
    result = _deliver_registered_workspace(project_path, task_id, user_id=user_id)
    _wake_workspace_dependents(project_path, task_id, user_id, result)
    return result


def _deliver_registered_workspace(project_path: str, task_id: str, *, user_id: int) -> dict:
    """Adopt exactly this checkpoint onto its pinned target, never old candidate.

    The cooperative checkout lease covers dirty/ref revalidation and git's own
    fast-forward transaction. A crash after Git succeeds is detected by ancestry
    on recovery, without replaying a merge or requiring a magic acknowledgement.
    """
    ic = _control()
    row = state.get_workspace(str(ic._repo_root(project_path)), str(task_id), user_id=user_id)
    receipt = _receipt(row)
    if receipt.get('taskOutcome') == 'completed':
        held = _publication_hold(row, receipt)
        if held is not None:
            return held
    if receipt.get('taskOutcome') != 'completed' or receipt.get('state') in _FINAL_STATES | {'failed'}:
        return receipt
    if row['state'] != 'merged':
        if row['state'] in {'quarantined', 'failed', 'discarded'}:
            return _save(row, receipt, state='blocked', phase='integration', reason=row.get('error') or row['state'])
        return receipt
    root = Path(row['project_root'])
    captured = _checkpoint_identity(row)
    checkpoint = ic.task_publication_checkpoint(row)
    from lib.project_mod.workspace_lease import WorkspaceBusyError, workspace_write_lease
    try:
        with workspace_write_lease(str(root), timeout=0.0), ic._repo_lock(str(root)):
            row = state.get_workspace(str(root), str(task_id), user_id=user_id)
            receipt = _receipt(row)
            if receipt.get('taskOutcome') == 'completed':
                held = _publication_hold(row, receipt)
                if held is not None:
                    return held
            if receipt.get('taskOutcome') != 'completed' or receipt.get('state') in _FINAL_STATES | {'failed'}:
                return receipt
            if _checkpoint_identity(row) != captured:
                return _save(row, receipt, state='blocked', phase='adoption', reason='checkpoint_changed_during_validation')
            branch = ic._git(root, ['symbolic-ref', '-q', 'HEAD']).stdout.strip()
            if not receipt.get('targetRef') or branch != receipt['targetRef']:
                return _save(row, receipt, state='blocked', phase='adoption', reason='target_branch_changed')
            head = ic._rev(root, 'HEAD')
            dirty = ic._porcelain(root)
            if dirty['total'] or dirty.get('timedOut'):
                return _save(row, receipt, state='blocked', phase='adoption', reason='canonical_dirty', headSha=head)
            if ic._git(root, ['merge-base', '--is-ancestor', checkpoint, head]).returncode == 0:
                return _save(row, receipt, state='delivered', phase='adoption', reason='', headSha=head, targetSha=head)
            if _canonical_in_use(root, receipt.get('conversationId', ''), user_id):
                return _save(row, receipt, state='blocked', phase='adoption', reason='workspace_busy', headSha=head)
            if receipt.get('reason', '').startswith('merge_conflict:') and receipt.get('headSha') == head:
                return receipt
            conversation_id = receipt.get('conversationId', '')
        # Validation consumes only immutable commits. Neither cooperative
        # canonical writers nor terminal task revocation wait for these gates.
        target, conflict = ic._merge_checkpoint(root, head, checkpoint, str(task_id))
        from lib.git_checkpoint_policy import GatePolicyError, select_gate_commands, require_unchanged_gates
        try:
            selected_policy = select_gate_commands(root)
            acceptance = {}
            passed, detail = (False, '') if conflict else ic._gate_commands(
                root, head, target, selected_policy.integration, evidence_out=acceptance)
        except GatePolicyError as error:
            acceptance = {}
            passed, detail = False, str(error)
        with workspace_write_lease(str(root), timeout=0.0), ic._repo_lock(str(root)):
            row = state.get_workspace(str(root), str(task_id), user_id=user_id)
            receipt = _receipt(row)
            if receipt.get('taskOutcome') == 'completed':
                held = _publication_hold(row, receipt)
                if held is not None:
                    return held
            if receipt.get('taskOutcome') != 'completed' or receipt.get('state') in _FINAL_STATES | {'failed'}:
                return receipt
            if _checkpoint_identity(row) != captured:
                return _save(row, receipt, state='blocked', phase='adoption', reason='checkpoint_changed_during_validation')
            if receipt.get('targetRef') != branch or receipt.get('conversationId', '') != conversation_id:
                return _save(row, receipt, state='blocked', phase='adoption', reason='target_branch_changed')
            latest_dirty = ic._porcelain(root)
            if (ic._rev(root, 'HEAD') != head or latest_dirty['total']
                    or latest_dirty.get('timedOut')
                    or ic._git(root, ['symbolic-ref', '-q', 'HEAD']).stdout.strip() != branch):
                return _save(row, receipt, state='blocked', reason='canonical_changed_during_validation')
            from lib.project_mod.delivery_acceptance import persist_gate_record
            persist_gate_record(row, acceptance, checkpoint=row['checkpoint_sha'])
            if _canonical_in_use(root, conversation_id, user_id):
                return _save(row, receipt, state='blocked', phase='adoption', reason='workspace_busy', headSha=head)
            if conflict:
                return _save(row, receipt, state='blocked', phase='adoption', reason='merge_conflict: ' + conflict[:700], headSha=head)
            if not passed:
                return _save(row, receipt, state='failed', phase='adoption', reason='Gate failed: ' + detail[:700], headSha=head)
            # Only fresh validation may persist publication intent.
            receipt = _save(row, receipt, state='pending', phase='adoption', targetSha=target, headSha=head, reason='')
            # A durable intent ACK is not fresh publication authority.
            row = state.get_workspace(str(root), str(task_id), user_id=user_id)
            held = _publication_hold(row, _receipt(row))
            if held is not None:
                return held
            try:
                require_unchanged_gates(root, selected_policy)
            except GatePolicyError as error:
                return _save(row, receipt, state='blocked', phase='adoption', reason=str(error))
            cp = ic._git(root, ['merge', '--ff-only', '--no-edit', '--no-overwrite-ignore', target])
            actual = ic._rev(root, 'HEAD')
            if cp.returncode != 0 or actual != target:
                return _save(row, receipt, state='blocked', reason='adoption_failed: ' + (cp.stderr or cp.stdout)[:700])
            return _save(row, receipt, state='delivered', phase='adoption', reason='', headSha=actual, targetSha=target)
    except WorkspaceBusyError:
        with ic._repo_lock(str(root)):
            row = state.get_workspace(str(root), str(task_id), user_id=user_id)
            receipt = _receipt(row)
            if receipt.get('state') == 'delivered' and receipt.get('taskOutcome') == 'completed':
                held = _publication_hold(row, receipt)
                if held is not None:
                    return held
            if receipt.get('taskOutcome') != 'completed' or receipt.get('state') in _FINAL_STATES | {'failed'}:
                return receipt
            return _save(row, receipt, state='blocked', phase='adoption', reason='workspace_busy')


def _recover_working_registration(row: dict) -> dict:
    """Recover intent even when Project Brain enrollment never succeeded.

    Worker registration happens after runtime admission. A live task remains
    untouched; an absent task is reconciled against owner-scoped durable verdict
    evidence. Absent here is not dead: an execution shard runs durable attempts
    outside this process, so a durable attempt still pending or running keeps the
    receipt working (its own settlement records the outcome), as Goal recovery
    waits for it. A completed durable attempt settles as completed: its Turn
    settlement commits before its task result exists, so a pass in between
    must not read that absent result as a failure. Any other terminal attempt
    has the same window: until its task result is saved, the outcome is read
    from its committed Turn (``_turn_outcome``), so a restart's pause stays a
    resumable pause. Unknown execution is preservation debt, never publication consent.
    Storage failures escape so the working receipt remains retryable.
    """
    from lib.storage import get_storage_client
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    from lib.task_replay.task_replay import TASK_REPLAY_TERMINAL_STATUSES
    from lib.tasks_pkg.workspace_delivery import RESTART_INTERRUPTED, workspace_outcome

    task_id = str(row['task_id'])
    if _receipt(row).get('taskOutcome') == RESTART_INTERRUPTED:
        # Restart-paused: the resumed attempt of this task settles it.
        return _receipt(row)
    # A project Worker's checkout is keyed by its assignment's work id. The
    # receipt names the attempt it awaits; a receipt from before generations
    # falls back to the attempt that last recorded itself in the checkout.
    executor_id = str(_generation(_receipt(row))
                      or (row.get('origin') or {}).get('executorTaskId') or task_id)
    live = chat_task_runtime.get(executor_id)
    # Even a terminal live carrier may still be persisting its verdict. Its
    # normal settlement owns retries; do not race an absent durable row into
    # a permanent publication revocation.
    if live is not None:
        return _receipt(row)
    attempt = {}
    if executor_id.startswith('conversation-attempt:'):
        from lib.turn_lifecycle import LifecycleNotFound, get_attempt
        try:
            attempt = get_attempt(executor_id.removeprefix('conversation-attempt:'),
                                  user_id=int(row['user_id']))
        except LifecycleNotFound:
            attempt = {}
        if attempt.get('status') in {'pending', 'running'}:
            return _receipt(row)
        if attempt.get('status') == 'completed':
            # The attempt commits its Turn settlement before its task result and
            # its delivery intent; that settlement is the canonical verdict.
            return _settle_recovered(row, executor_id, 'completed')
    task = get_storage_client().query('task_results.replay_get', {
        'key': executor_id, 'user_id': int(row['user_id']),
        'include_terminal_payload': False, 'include_metadata': True,
    })
    task = dict(task or {})
    metadata = task.get('metadata')
    if isinstance(metadata, dict):
        for key in ('finishReason', 'streamState', 'aborted', '_abort_reason'):
            if key not in task and key in metadata:
                task[key] = metadata[key]
    if attempt.get('status') and task.get('status') not in TASK_REPLAY_TERMINAL_STATUSES:
        outcome = _turn_outcome(attempt, user_id=int(row['user_id']))
        if outcome:
            return _settle_recovered(row, executor_id, outcome)
    return _settle_recovered(row, executor_id, workspace_outcome(task))


def _turn_outcome(attempt: dict, *, user_id: int) -> str:
    """The workspace outcome a terminal attempt's committed Turn settlement records.

    Mirrors ``workspace_outcome`` of the task result the attempt saves next: a
    restart pauses, a person's Stop and a dispatch-authority stop cancel, and
    every other end fails. Empty when the Turn already belongs to a later attempt.
    """
    from lib.turn_lifecycle import LifecycleNotFound, get_turn
    from lib.turn_verdict import DISPATCH_AUTHORITY_ABORT_REASONS
    from lib.tasks_pkg.workspace_delivery import RESTART_INTERRUPTED

    try:
        turn = get_turn(attempt['conversationId'], attempt['turnId'], user_id=user_id,
                        include_projection=False)
    except LifecycleNotFound:
        return ''
    if turn.get('currentAttemptId') != attempt['attemptId']:
        return ''
    cause = (turn.get('settlement') or {}).get('cause')
    if attempt['status'] == 'interrupted':
        return RESTART_INTERRUPTED if cause == 'server_restart' else 'cancelled'
    if attempt['status'] == 'failed' and cause in DISPATCH_AUTHORITY_ABORT_REASONS:
        return 'cancelled'
    return 'failed'


def _settle_recovered(row: dict, executor_id: str, outcome: str) -> dict:
    logger.info('[WorkspaceDelivery] working recovery settles work=%s attempt=%s outcome=%s',
                row['task_id'], executor_id, outcome)
    return settle_task_workspace(
        row['workspace_path'], str(row['task_id']), user_id=int(row['user_id']),
        outcome=outcome, executor_task_id=executor_id) or _receipt(row)


def request_workspace_delivery_scan(*, recovery: bool = False) -> None:
    """Make the worker's next pass due; ``recovery`` also rechecks retained sources.

    A hint only: the pass rereads durable receipts and grants no authority.
    """
    global _SCAN_REQUESTED, _RECOVERY_REQUESTED
    with _SCAN_LOCK:
        _SCAN_REQUESTED = True
        _RECOVERY_REQUESTED = _RECOVERY_REQUESTED or recovery


def canonical_branch_moved() -> None:
    """A publication moved a branch: recheck held deliveries now and wake the worker.

    The event that lifts a conflict another landing cleared. A hint only: each
    held row rechecks its own inputs (``task_delta_delivery._hold_observation``)
    and stays held unless they changed. Moves made outside this process keep
    the worker's existing recovery polling.
    """
    request_workspace_delivery_scan()
    control = sys.modules.get('lib.integration_control')
    if control is not None:
        control._wake_existing_worker()


def resume_due_workspace_deliveries(*, lanes: bool = False) -> bool:
    """Worker tick: continue an open pass, or start one only when it is due.

    A pass is due on request (startup or worker-error recovery, a committed
    delivery-state command) and while the last pass returned rows: a held
    receipt whose cause clears without a commit keeps its per-tick retry.
    Otherwise nothing is read, however long the delivery history. ``lanes``
    is the receiver loop's mode (see ``resume_pending_workspace_deliveries``).
    """
    global _SCAN_REQUESTED, _RECOVERY_REQUESTED
    if _RECOVERY_CURSOR:
        return resume_pending_workspace_deliveries(lanes=lanes)
    with _SCAN_LOCK:
        requested, recovery = _SCAN_REQUESTED, _RECOVERY_REQUESTED
        _SCAN_REQUESTED = _RECOVERY_REQUESTED = False
    if not (requested or _ACTION_OUTSTANDING):
        return False
    return resume_pending_workspace_deliveries(retained=recovery, lanes=lanes)


def resume_pending_workspace_deliveries(*, retained: bool = False, lanes: bool = False) -> bool:
    """Act on one page of rows whose receipt asks the worker to act.

    Page rows are complete workspace rows, so acknowledged history costs no
    client read or filesystem probe. ``retained`` applies to a pass starting
    here: a retained checkout can vanish without any commit. By default the
    caller processes the page and learns whether a receipt changed. With
    ``lanes`` (the receiver loop) the rows go to their projects' lanes and the
    call returns at once: a lane's receipt writes are delivery-state commits,
    which make the next pass due and wake the loop.
    """
    global _RECOVERY_CURSOR, _RECOVERY_RETAINED, _ACTION_OUTSTANDING
    if not _RECOVERY_CURSOR:
        _RECOVERY_RETAINED, _ACTION_OUTSTANDING = retained, False
        _PASS_TIPS.clear()
        if retained:
            # A recovery pass decides every row afresh, remembered refusals included.
            from lib.project_dispatch.publication import forget_assignment_decision
            forget_assignment_decision()
    page = state.delivery_action_page(_RECOVERY_CURSOR, 64, retained=_RECOVERY_RETAINED)
    _RECOVERY_CURSOR = int(page.get('nextAfterId') or 0)
    _ACTION_OUTSTANDING = _ACTION_OUTSTANDING or bool(page['rows'])
    if lanes:
        _queue_on_project_lanes(page['rows'])
        return bool(page.get('hasMore'))
    changed = False
    for row in page['rows']:
        if _retained_under_earlier_rule(row):
            _reconsider_retained_source(row)
        else:
            changed = _resume_row(row) or changed
    return changed or bool(page.get('hasMore'))


def _held_by_its_assignment(row: dict, receipt: dict) -> bool:
    """Whether only a commit of the row's assignment can change what a pass would do.

    A publication hold, and a delivered source whose reclaim waits on
    publication, both stop at the same refusal for a checkpoint with a delta;
    ``awaits_assignment`` remembers that refusal for this exact row. A review or
    publish then releases the hold and rewrites the row.
    """
    if receipt.get('state') == 'blocked':
        if not str(receipt.get('reason') or '').startswith('project_publication_'):
            return False
    elif receipt.get('state') != 'delivered':
        return False
    from lib.project_dispatch.publication import awaits_assignment
    if not awaits_assignment(row):
        return False
    from lib.project_mod.task_delta_delivery import checkpoint_contained, remembered_no_delta
    if remembered_no_delta(row):
        return False
    # Another assignment or git_land may have landed this checkpoint since the
    # refusal: then it settles as delivered, which no review has to allow.
    return receipt.get('state') != 'blocked' or not checkpoint_contained(
        row, tip=_pass_tip(row['project_root']))


# Canonical root -> its HEAD, read once per receiver pass by held rows asking
# whether their checkpoint has landed; cleared when a pass starts.
_PASS_TIPS: dict[str, str] = {}


def _pass_tip(root: str) -> str:
    tip = _PASS_TIPS.get(root)
    if tip is None:
        tip = _PASS_TIPS[root] = _control()._rev(root, 'HEAD') if Path(root).is_dir() else ''
    return tip


def _resume_row(row: dict) -> bool:
    """Act on one row whose receipt asks the worker to act; True if it changed."""
    try:
        before = _receipt(row)
        if _held_by_its_assignment(row, before):
            return False
        if before.get('state') == 'delivered':
            _checkpoint_delivered_workspace(row)
            _reclaim_completed_source(row)
            return False
        if before.get('state') == 'working':
            return before != _recover_working_registration(row)
        if before.get('state') not in {'pending', 'blocked'}:
            retry = before.get('retry') or {}
            if (before.get('state') != 'failed'
                    or retry.get('condition') != 'validation_inputs_changed'):
                return False
        if before.get('phase') == 'checkpoint' or row['state'] in {'running', 'checkpointed'}:
            after = _settle_registered(row, before)
        else:
            after = deliver_registered_workspace(row['project_root'], row['task_id'], user_id=int(row['user_id']))
        if after.get('state') == 'delivered':
            latest = state.get_workspace(row['project_root'], row['task_id'], user_id=int(row['user_id']))
            _checkpoint_delivered_workspace(latest)
        return before != after
    except Exception as exc:
        # A page contains independent owners. Keep this row's durable debt
        # and let the same paged worker retry it without starving siblings.
        logger.warning('Workspace recovery pending task=%s: %s',
                       row.get('task_id', '?'), exc)
        return False


class _ProjectLane:
    """One project's receiver lane: queued rows and the threads running them.

    Pending delivery rows overlap: each runs on its own lane worker, because
    the repository lock still orders their delta-sized publication and the
    receipt CAS rejects a superseded generation. ``backlog`` holds delivered
    sources retained under an earlier reclamation rule. Reconsidering one
    walks and removes a whole checkout, so the driver takes the next backlog
    row only while no delivery row waits or runs: a delivery waits behind at
    most the one reconsideration already running.
    """

    __slots__ = ('pending', 'backlog', 'inflight', 'driver')

    def __init__(self) -> None:
        # Row ID -> newest page snapshot; insertion order is the lane's order.
        self.pending: dict[int, dict] = {}
        self.backlog: dict[int, dict] = {}
        # Row ID -> its thread; a None value covers the window between the
        # driver's claim and the thread's start.
        self.inflight: dict[int, threading.Thread | None] = {}
        self.driver: threading.Thread | None = None


def _start_lane_driver_locked(root: str, lane: _ProjectLane) -> None:
    thread = threading.Thread(
        target=_drain_project_lane, args=(root, lane),
        name=f'tofu-delivery-lane:{Path(root).name}', daemon=True)
    lane.driver = thread
    thread.start()


def _queue_on_project_lanes(rows: list[dict]) -> None:
    """Queue rows on their project's lane and start each idle lane's driver.

    Lanes are keyed by canonical project root. Pending delivery rows overlap:
    each runs on its own lane worker while the repository lock orders the
    publication. A queued row keeps its place and takes the newer snapshot; a
    row in flight is not queued again (its own receipt write makes the next
    pass due, which reads it afresh). Lane threads are daemons, like the loop:
    a capture never holds up exit.
    """
    with _LANES_LOCK:
        for row in rows:
            root = str(row['project_root'])
            lane = _LANES.get(root)
            if lane is None:
                lane = _LANES[root] = _ProjectLane()
            if row['id'] in lane.inflight:
                continue
            if _retained_under_earlier_rule(row):
                if row['id'] not in lane.pending:
                    lane.backlog[row['id']] = row
            else:
                lane.backlog.pop(row['id'], None)
                lane.pending[row['id']] = row
            if lane.driver is None and (lane.pending or (lane.backlog and not lane.inflight)):
                _start_lane_driver_locked(root, lane)


def is_delivery_lane_thread() -> bool:
    """Whether the calling thread is one of this receiver's project lanes."""
    return getattr(_LANE_THREAD, 'active', False)


def _start_delivery_row(root: str, lane: _ProjectLane, row_id: int, row: dict) -> None:
    def run() -> None:
        _LANE_THREAD.active = True
        try:
            _resume_row(row)
        finally:
            _row_finished(root, lane, row_id)

    thread = threading.Thread(
        target=run,
        name='tofu-delivery-row:{}:{}'.format(
            Path(root).name, str(row.get('task_id') or '')[:16]),
        daemon=True)
    with _LANES_LOCK:
        lane.inflight[row_id] = thread
    thread.start()


def _row_finished(root: str, lane: _ProjectLane, row_id: int) -> None:
    with _LANES_LOCK:
        lane.inflight.pop(row_id, None)
        if _LANES.get(root) is not lane:
            return
        if lane.driver is None and (lane.pending or (lane.backlog and not lane.inflight)):
            _start_lane_driver_locked(root, lane)
        elif not lane.pending and not lane.backlog and not lane.inflight:
            del _LANES[root]


def _drain_project_lane(root: str, lane: _ProjectLane) -> None:
    """Start every pending row; reconsider backlog only while none runs."""
    _LANE_THREAD.active = True
    try:
        while True:
            with _LANES_LOCK:
                if lane.pending:
                    row_id, row = next(iter(lane.pending.items()))
                    del lane.pending[row_id]
                    lane.inflight[row_id] = None
                    backlog_row = None
                elif lane.backlog and not lane.inflight:
                    row_id, row = next(iter(lane.backlog.items()))
                    del lane.backlog[row_id]
                    backlog_row = row
                else:
                    lane.driver = None
                    if (not lane.pending and not lane.backlog and not lane.inflight
                            and _LANES.get(root) is lane):
                        del _LANES[root]
                    return
            if backlog_row is not None:
                _reconsider_retained_source(backlog_row)
                continue
            try:
                _start_delivery_row(root, lane, row_id, row)
            except BaseException:
                with _LANES_LOCK:
                    lane.inflight.pop(row_id, None)
                raise
    except BaseException:
        # _resume_row keeps each row's debt; only interpreter-level exits reach
        # here. A later dispatch restarts the driver for any rows still queued.
        with _LANES_LOCK:
            lane.driver = None
            if (not lane.pending and not lane.backlog and not lane.inflight
                    and _LANES.get(root) is lane):
                del _LANES[root]
        raise


def _reconsider_retained_source(row: dict) -> None:
    try:
        _reclaim_completed_source(row, reconsider=True)
    except Exception as error:
        logger.warning('[WorkspaceDelivery] retained source of %s not reconsidered: %s',
                       row.get('task_id'), error)


def stop_project_lanes(timeout: float) -> bool:
    """Drop queued lane rows and join the running ones within ``timeout``.

    Dropped rows keep their durable receipts; the next receiver's recovery
    pass reads them again. True when no lane thread is still running.
    """
    with _LANES_LOCK:
        threads = []
        for lane in _LANES.values():
            if lane.driver is not None:
                threads.append(lane.driver)
            threads.extend(thread for thread in lane.inflight.values() if thread is not None)
        for root, lane in list(_LANES.items()):
            lane.pending.clear()
            lane.backlog.clear()
            if lane.driver is None and not lane.inflight:
                del _LANES[root]
    deadline = time.monotonic() + max(0.0, float(timeout))
    for thread in threads:
        if thread is not threading.current_thread():
            thread.join(max(0.0, deadline - time.monotonic()))
    return not any(thread.is_alive() for thread in threads)
