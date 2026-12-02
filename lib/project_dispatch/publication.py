"""Project publication adapter over the existing workspace delivery owner.

Entry points: workspace_origin pins private admission before registration;
publication_reason checks live repository authority and immutable delta scope;
delivery_view projects origin.delivery without inventing execution state;
delivery_workspace names the registered workspace it reads;
delivery_final says whether that receipt is final for its work id.
Repository validation owns source/grant/result and exact attempt/task identity.
No scheduler, durable ledger, tool authority or execution is created here.
"""
from __future__ import annotations

from collections.abc import Mapping
from copy import deepcopy
import errno
import functools
from pathlib import Path
import subprocess
import threading

from . import _rust_bridge, admission
from .repository import (
    DispatchContention, DispatchGrantRevoked, ProjectDispatchError, PublicationAwaitsReview,
    PublicationClosed, PublicationResultChanged)

from lib.log import get_logger

logger = get_logger(__name__)

_ASSIGNMENT_DECIDED: dict[tuple, tuple[bytes, str, Exception]] = {}


def _row_key(row: Mapping) -> tuple:
    return (row.get('user_id'), str(row.get('project_root') or ''), str(row.get('task_id') or ''))


def _fingerprint(row: Mapping) -> bytes:
    return bytes.fromhex(_rust_bridge.call('pd_pub_fingerprint', {'row': dict(row)}, sanitize=True))


def _identity_changed(row: Mapping, binding) -> bool:
    """The row no longer names its grant's owner, task and project (Rust)."""
    return bool(_rust_bridge.call('pd_pub_identity_changed', {
        'row': dict(row), 'binding': dict(binding) if isinstance(binding, Mapping) else None,
    }, sanitize=True))


def awaits_assignment(row: Mapping) -> bool:
    """Whether this exact row's publication was last refused by its assignment alone.

    Its identity (owner, task, and the project its root resolves to now) is
    checked again: a moved alias changes the verdict without changing the row.
    """
    remembered = _ASSIGNMENT_DECIDED.get(_row_key(row))
    return (remembered is not None and remembered[0] == _fingerprint(row)
            and not _identity_changed(row, (row.get('origin') or {}).get(admission.KEY)))


def forget_assignment_decision(row: Mapping | None = None) -> None:
    """Decide ``row`` (every row when None) afresh: its assignment may have changed."""
    if row is None:
        _ASSIGNMENT_DECIDED.clear()
    else:
        _ASSIGNMENT_DECIDED.pop(_row_key(row), None)

# The fail-closed cause this process last logged, by workspace task. An entry
# lives only while that row's latest check fails closed, so it is bounded by the
# rows currently held for a hidden cause.
_LOGGED_HOLD_CAUSES: dict[str, tuple[str, str]] = {}
_LOGGED_HOLD_CAUSES_LOCK = threading.Lock()


def workspace_origin(task) -> dict:
    """Copy the admitted carrier into the FIRST registration, never backfill it."""
    config = (task or {}).get('config') or {}
    return {admission.KEY: deepcopy(config[admission.KEY])} if admission.KEY in config else {}


def _resolved(path) -> Path:
    return Path(path).expanduser().resolve()


def memoized_resolver():
    """A resolver for one page build: each distinct path resolves once."""
    return functools.cache(_resolved)


def _same_project(left, right, resolve=_resolved) -> bool:
    return bool(left and right) and resolve(left) == resolve(right)


def _path_allowed(path: str, scopes, root: Path, *, project_grant: bool = False) -> bool:
    """The descriptor-I/O policy also fences external checkpoint mutations.

    A project grant writes with ordinary tools in its isolated worktree, so its
    checkpoint may change a nested source package named like a root runtime tree
    or a tracked tree named like build output (``docs/report/build/``).
    """
    from .scope import relative_path_allowed
    return relative_path_allowed(path, scopes, project_grant=project_grant)


def publication_reason(row: Mapping, receipt: Mapping) -> str:
    """Return missing authority as a reason for existing `blocked`, not a state.

    Absent carriers preserve generic task delivery. Present malformed carriers,
    repository/read failures and unverifiable checkpoint scope fail closed.
    Called again inside canonical repository admission after unlocked gates.
    """
    reason, hidden_cause = _publication_verdict(row, receipt)
    _note_hold_cause(row, receipt, reason, hidden_cause)
    return reason


def _publication_verdict(row: Mapping, receipt: Mapping, *,
                         afresh: bool = False) -> tuple[str, Exception | None]:
    """The reason, and the failure behind a fail-closed one that the reason hides.

    ``afresh`` ignores a remembered assignment refusal: the caller saw the
    assignment commit that may lift it.
    """
    origin = row.get('origin') or {}
    if admission.KEY not in origin:
        return '', None
    binding = origin[admission.KEY]
    fingerprint = _fingerprint(row)
    try:
        if _identity_changed(row, binding):
            return 'project_publication_identity_changed', None
        # Only the assignment read is remembered; identity is decided above every time.
        remembered = None if afresh else _ASSIGNMENT_DECIDED.get(_row_key(row))
        if remembered is not None and remembered[0] == fingerprint:
            return remembered[1], remembered[2]
        _ASSIGNMENT_DECIDED.pop(_row_key(row), None)
        assignment = admission.repository_for(binding).validate_publication(binding, row['task_id'])
    except PublicationResultChanged:
        return 'project_publication_result_changed', None
    except PublicationClosed as closed:
        cause = PublicationClosed(closed.cause, binding.get('assignmentId'))
        _ASSIGNMENT_DECIDED[_row_key(row)] = (fingerprint, CLOSED, cause)
        return CLOSED, cause
    except (DispatchGrantRevoked, PublicationAwaitsReview) as decided:
        cause = type(decided)(*decided.args)
        _ASSIGNMENT_DECIDED[_row_key(row)] = (fingerprint, 'project_publication_authority_missing', cause)
        return 'project_publication_authority_missing', cause
    except Exception as failure:
        logger.debug('publication authority check failed for task %s', row.get('task_id'), exc_info=True)
        return _authority_failure_reason(failure), failure

    checked = _rust_bridge.call('pd_pub_check_assignment_and_pairs', {
        'row': dict(row), 'receipt': dict(receipt), 'binding': dict(binding),
        'assignment': dict(assignment) if isinstance(assignment, Mapping) else None,
    }, sanitize=True)
    if not checked['ok']:
        return checked['reason'], None
    pairs, write_paths, project_grant = checked['pairs'], checked['write_paths'], checked['project_grant']
    try:
        from lib import integration_control as ic
        root = Path(row['project_root']).resolve()
        for before, after in pairs:
            paths = ic._git(root, ['diff', '--no-renames', '--name-only', '-z',
                                   before, after], check=True).stdout.split('\0')
            refused = next((path for path in paths if path and not _path_allowed(
                path, write_paths, root, project_grant=project_grant)), None)
            if refused is not None:
                return ('project_publication_write_scope_exceeded',
                        PermissionError(f'refused path {refused!r}'))
    except Exception as failure:
        logger.debug('publication checkpoint scope check failed for task %s', row.get('task_id'),
                     exc_info=True)
        return _checkpoint_failure_reason(failure), failure
    return '', None


# The assignment can never publish this result (``PublicationClosed``): the
# delivery owner settles the receipt as ``closed`` instead of holding it.
CLOSED = 'project_publication_closed'


def closed_cause(row: Mapping, receipt: Mapping, *, afresh: bool = True) -> str:
    """``cancelled``, ``rejected`` or ``reworked`` when ``row``'s assignment can never publish, else ''.

    ``afresh=False`` reuses the verdict this process just remembered for the row.
    """
    reason, cause = _publication_verdict(row, receipt, afresh=afresh)
    return cause.cause if reason == CLOSED else ''


# A check the receiver repeats on every pass: an authority or Git read that did
# not answer now. delivery_view shows its hold as delivery in progress.
CHECK_UNAVAILABLE = 'project_publication_check_unavailable'
# A Tofu defect stopped the check; the reason appends the exception's type.
CHECK_DEFECT = 'project_publication_check_defect'
# Storage answers that refuse the authority itself rather than fail to read it.
_AUTHORITY_REFUSAL_CODES = frozenset({'database_not_found', 'database_forbidden'})
# The spawn failures delivery retries (delivery._transient_git_spawn_error).
_TRANSIENT_SPAWN_ERRNOS = frozenset({errno.EAGAIN, errno.EINTR, errno.ENOMEM})


def _defect(failure: Exception) -> str:
    code = getattr(failure, 'code', None)
    named = type(failure).__name__ + (f' {code}' if isinstance(code, str) and code else '')
    return f'{CHECK_DEFECT}: {named}'


def _authority_failure_reason(failure: Exception) -> str:
    """Name what kept the live authority check from deciding.

    The repository's refusals, and storage answering that the assignment or
    owner is not there, are authority verdicts. Contention and a busy,
    unavailable or over-deadline authority are reads that the receiver's next
    pass repeats. Anything else is a defect, never missing authority.
    """
    from lib.agent_core.storage_errors import StorageError, is_transient_storage_error
    if isinstance(failure, DispatchContention):
        return CHECK_UNAVAILABLE
    if isinstance(failure, (PermissionError, ProjectDispatchError)):
        return 'project_publication_authority_missing'
    if is_transient_storage_error(failure):
        return CHECK_UNAVAILABLE
    if isinstance(failure, StorageError) and failure.code in _AUTHORITY_REFUSAL_CODES:
        return 'project_publication_authority_missing'
    return _defect(failure)


def _checkpoint_failure_reason(failure: Exception) -> str:
    """Name what kept the checkpoint diff from deciding the write scope.

    ``integration_control._git`` chains its timeout or spawn error to the
    ``IntegrationError`` it raises: the next pass repeats that read. Git's own
    refusal, such as a missing object, leaves the checkpoint unavailable.
    """
    from lib import integration_control as ic
    cause = failure.__cause__
    if isinstance(cause, subprocess.TimeoutExpired) or (
            isinstance(cause, OSError) and cause.errno in _TRANSIENT_SPAWN_ERRNOS):
        return CHECK_UNAVAILABLE
    # IntegrationError is an alias of RuntimeError; its subclasses
    # (RecursionError, NotImplementedError) are defects, not Git answers.
    if type(failure) is ic.IntegrationError:
        return 'project_publication_checkpoint_unavailable'
    return _defect(failure)


class PublicationRefused(ProjectDispatchError):
    """The delivery cannot publish the requested checkpoint; nothing was recorded."""

    execution_started = False

    def __init__(self, reason: str, recovery: str):
        super().__init__('Publication cannot start: ' + reason)
        self.recovery = recovery


def require_publishable(workspace: Mapping, executor_task_id: str) -> None:
    """Refuse, before any review or pin is recorded, an accept that cannot publish."""
    _rust_bridge.call(
        'pd_pub_require_publishable',
        {'workspace': dict(workspace), 'executor_task_id': str(executor_task_id or '')},
        sanitize=True,
    )


def _note_hold_cause(row: Mapping, receipt: Mapping, reason: str, cause: Exception | None) -> None:
    """Name a fail-closed hold's hidden cause once per process and whenever it changes.

    The receiver rechecks every held receipt on each pass, so an unchanged cause
    logs nothing. A hold written by an earlier process, or a new cause under the
    same reason, still logs once. Delivered receipts only gate cleanup and log nothing.
    """
    task_id = str(row.get('task_id') or '')
    with _LOGGED_HOLD_CAUSES_LOCK:
        if cause is None or receipt.get('state') == 'delivered':
            _LOGGED_HOLD_CAUSES.pop(task_id, None)
            return
        logged = (reason, f'{type(cause).__name__}: {str(cause)[:500]}')
        if _LOGGED_HOLD_CAUSES.get(task_id) == logged and receipt.get('reason') == reason:
            return
        _LOGGED_HOLD_CAUSES[task_id] = logged
    if reason.startswith(CHECK_DEFECT):
        logger.error('[ProjectPublication] %s task=%s: %s', reason, task_id, logged[1], exc_info=cause)
    else:
        logger.warning('[ProjectPublication] %s task=%s: %s', reason, task_id, logged[1])


def _uncommitted_delivery(acknowledgement) -> tuple[str, str]:
    """Project a working-tree publication that no commit on the branch holds yet."""
    return tuple(_rust_bridge.call('pd_pub_uncommitted_delivery', {'acknowledgement': acknowledgement}))


def delivery_workspace(assignment: Mapping, attempt: Mapping | None, *,
                       resolve=_resolved) -> tuple[str, str] | None:
    """``(project_root, task_id)`` of the association's registered workspace, or ``None``.

    ``resolve`` maps a path to its resolved ``Path``; a page build passes one
    that resolves each distinct path once.
    """
    execution = assignment.get('execution') or {}
    if not isinstance(attempt, Mapping) or not attempt.get('taskId'):
        return None
    request = assignment['request']
    if (attempt.get('attemptId') != execution.get('attemptId')
            or attempt.get('turnId') != execution.get('turnId')
            or attempt.get('conversationId') != request['recipientId']):
        return None
    # The checkout is registered under the association's work id; each physical
    # attempt of the assignment runs as its own task inside it.
    return str(resolve(request['projectPath'])), execution.get('taskId') or attempt['taskId']


def _associated_receipt(assignment: Mapping, attempt: Mapping | None, workspace_get, *,
                        resolve=_resolved):
    """``(task_id, row, receipt)`` of the exact associated workspace, or ``None`` (Rust)."""
    workspace = delivery_workspace(assignment, attempt, resolve=resolve)
    if workspace is None:
        return None
    project_root, task_id = workspace
    request, grant = assignment['request'], assignment['grant']
    row = workspace_get(project_root, task_id, user_id=grant['owner'])
    if not isinstance(row, Mapping):
        return None
    row_p = str(resolve(row['project_root'])) if row.get('project_root') else ''
    req_p = str(resolve(request['projectPath'])) if request.get('projectPath') else ''
    b_proj = ((row.get('origin') or {}).get(admission.KEY) or {}).get('projectPath')
    bind_p = str(resolve(b_proj)) if b_proj else ''
    receipt = _rust_bridge.call('pd_pub_associated_receipt_match', {
        'assignment': dict(assignment), 'row': dict(row), 'task_id': task_id,
        'row_proj_resolved': row_p, 'req_proj_resolved': req_p,
        'binding_proj_resolved': bind_p, 'admission_key': admission.KEY,
    }, sanitize=True)
    return (task_id, row, receipt) if receipt else None


def delivery_final(assignment: Mapping, attempt: Mapping | None, workspace_get) -> bool:
    """Whether the association's receipt is ``delivered``, final for its work id.

    A delivered receipt (``no_changes`` too) never reopens for a later attempt,
    and its checkout may already be reclaimed. Unknown evidence is not final.
    """
    found = _associated_receipt(assignment, attempt, workspace_get)
    return found is not None and found[2].get('state') == 'delivered'


# Receipts that settle without delivering (continuation.HELD_DELIVERY).
HELD_RECEIPTS = frozenset({'blocked', 'failed', 'preserved'})


def _final_assignment_cause(assignment: Mapping) -> str:
    """What ``PublicationClosed`` would name, read from the assignment row alone."""
    return _rust_bridge.call('pd_pub_final_assignment_cause', {'assignment': dict(assignment)}, sanitize=True)


def _held_conflict(task_id: str, status: str, checkpoint: str, receipt: Mapping) -> dict | None:
    """The exact files of a real conflict hold and the rework that resolves it."""
    return _rust_bridge.call(
        'pd_pub_held_conflict',
        {
            'task_id': task_id,
            'status': status,
            'checkpoint': checkpoint,
            'receipt': dict(receipt),
        },
        sanitize=True,
    )


def delivery_view(assignment: Mapping, attempt: Mapping | None, workspace_get, *,
                  resolve=_resolved, diagnostic=False) -> dict | None:
    """Read the exact associated workspace receipt, never infer from candidate."""
    try:
        found = _associated_receipt(assignment, attempt, workspace_get, resolve=resolve)
        if found is None:
            return None
        task_id, row, receipt = found
        origin = row.get('origin') or {}
        status = str(receipt.get('state') or 'unknown')
        reason = str(receipt.get('reason') or '')
        canonical_delivered = False
        if status == 'delivered':
            from lib.project_mod.delivery import canonical_delivery
            canonical_delivered = bool(canonical_delivery(origin))
        clear_auth_hold = bool(
            not diagnostic
            and status == 'blocked'
            and reason == 'project_publication_authority_missing'
            and assignment.get('publication')
            and not _publication_verdict(row, receipt, afresh=True)[0]
        )
        return _rust_bridge.call(
            'pd_pub_project_delivery_view',
            {
                'task_id': task_id,
                'row': dict(row),
                'receipt': dict(receipt),
                'assignment': dict(assignment),
                'diagnostic': bool(diagnostic),
                'canonical_delivered': canonical_delivered,
                'clear_auth_hold': clear_auth_hold,
            },
            sanitize=True,
        )
    except Exception as diagnostic_error:
        logger.debug('delivery_view failure handled: %s', type(diagnostic_error).__name__)
        return None
