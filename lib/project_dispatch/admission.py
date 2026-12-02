"""Trusted project dispatch admission; no new loop, budget or task lifecycle.

The project repository owns explicit human grants and conserved physical-attempt
receipts. ExecutionBudget remains the admission/settlement owner. Project and
Coordinator grants carry no spend ceiling: occurrences are recorded and missing
receipts stay lower bounds. Earlier finite grants keep their recorded ceilings.
"""
from __future__ import annotations
from contextlib import contextmanager
from contextvars import ContextVar
from copy import deepcopy
from dataclasses import dataclass, field
from collections.abc import Mapping
from pathlib import Path
import time

from lib.conversations.session_model import (
    REASONING_FIELDS, apply_session_policy, session_model)
from lib.identity import PrincipalContext
from lib.llm.llm_errors import AbortedError, ToolAdmissionRefused
from lib.log import get_logger
from lib.tools.execution_timing import timing_phase
from . import _rust_bridge

KEY = '_projectDispatchAdmission'
# A Coordinator follow-up's witness: the settled attempt whose association it continues.
FOLLOW_UP_KEY = '_projectDispatchFollowUp'
WORKSPACE_TASK_KEY = '_projectDispatchWorkspaceTaskId'
ROOT_TASK_KEY = '_projectDispatchRootTask'
ROLE_KEY = '_projectDispatchRole'
logger = get_logger(__name__)


class _LiveDispatchRoot:
    """Process-local reference to the bound Worker task; copies share, never clone, it."""
    __slots__ = ('task',)

    def __init__(self, task):
        self.task = task

    def __copy__(self):
        return self

    def __deepcopy__(self, memo):
        return self


def share_dispatch_root(parent, carrier):
    """Let a sub-agent carrier borrow its parent's live dispatch authority.

    The carrier holds no grant of its own: every admission revalidates the live
    root task, so the Worker's revocation, Stop or settlement fences it too.
    """
    if parent is None or not is_dispatch_task(parent):
        return
    carrier[ROOT_TASK_KEY] = _LiveDispatchRoot(dispatch_root(parent))


class DispatchTaskInterrupted(AbortedError):
    """The refusal of a call whose task is already stopped: it names that stop, never a lost grant.

    ``abort_reason`` is the stop's own first cause (``server_shutdown`` for a
    restart's quiesce, empty for a person's Stop); the executor reads it to
    decide whether the cut-off call is repeatable or cancelled. Workers that
    recovery continued after the 2026-11-13 restart read "task identity is no
    longer authorized" in their last tool result as a revoked grant and ended
    their Turns.
    """

    def __init__(self, abort_reason):
        from lib.turn_verdict import RESTART_ABORT_REASONS, stopped_tool_result
        self.abort_reason = str(abort_reason or '')
        message = stopped_tool_result(self.abort_reason)
        # A lead's hold says so in its own guidance (HOLD_CONTINUE_GUIDANCE).
        if self.abort_reason in RESTART_ABORT_REASONS:
            message += ' The project dispatch grant is unchanged.'
        super().__init__(message)


class DispatchIdentityMismatch(AbortedError):
    """One named identity fact of the task (``mismatch``) differs from its accepted grant."""

    def __init__(self, mismatch, detail):
        self.mismatch = mismatch
        super().__init__(f'Project dispatch task identity is no longer authorized: {detail}')


def dispatch_root(task):
    """The bound physical task whose grant admits ``task`` (itself for a root)."""
    from lib.project_mod.foreground_command_slots import CommandTaskView
    if isinstance(task, CommandTaskView):
        # A run_command runner sees its task through a per-command view; the
        # view is that task, so the call's admission covers it.
        task = task.viewed_task
    holder = task.get(ROOT_TASK_KEY)
    if holder is None:
        return task
    if task.get('aborted'):
        raise DispatchTaskInterrupted(task.get('_abort_reason'))
    root = holder.task if isinstance(holder, _LiveDispatchRoot) else None
    if (not isinstance(root, dict) or ROOT_TASK_KEY in root
            or task.get('_principalContext') != root.get('_principalContext')
            or task.get('convId') != root.get('convId')
            or task.get('_executionBudget') is not root.get('_executionBudget')):
        raise AbortedError('Project dispatch sub-agent no longer shares its Worker authority')
    return root


def authority_stop_reason(error):
    """``dispatch_grant_revoked`` when a revocation caused ``error``, else ``dispatch_authority_lost``."""
    from lib.turn_verdict import DISPATCH_AUTHORITY_LOST, DISPATCH_GRANT_REVOKED
    from .repository import DispatchGrantRevoked
    seen = set()
    while error is not None and id(error) not in seen:
        if isinstance(error, DispatchGrantRevoked):
            return DISPATCH_GRANT_REVOKED
        seen.add(id(error))
        error = error.__cause__ if error.__cause__ is not None else (
            None if error.__suppress_context__ else error.__context__)
    return DISPATCH_AUTHORITY_LOST


def stop_on_authority_failure(task, error):
    """Halt the task before any further provider/tool call, naming the dispatch cause.

    The first cause wins: a task already stopped by a person, a fence or an
    earlier authority failure keeps its own reason.
    """
    event = task.get('abort_event')
    if task.get('aborted') or (event is not None and event.is_set()):
        return
    reason = authority_stop_reason(error)
    task['_abort_reason'] = reason
    task['_abortReasonDetail'] = f'Authority check refused: {error}'
    task['_abort_timestamp'] = time.time()
    task['aborted'] = True
    if event is not None:
        event.set()
    logger.warning('[ProjectDispatch] authority stopped task=%s reason=%s: %s',
                   str(task.get('id') or '?'), reason, error)


def repository_for(binding):
    from .repository import ProjectDispatchRepository
    return ProjectDispatchRepository(binding['owner'], binding['projectPath'])


def wait_for_dispatch(task, operation, *, label, cancellable=True, effect_free=False,
                      stopping=None):
    """``wait_for_persistence`` that re-runs one dispatch read or ledger write through contention.

    A lost head CAS or a torn snapshot proves only that another writer
    committed: the operation reads and validates the live grant again and
    proceeds, or meets a real verdict. It is bounded by the persistence-wait
    liveness contract (ACK, owner Stop, server shutdown), never by a count or
    timeout of its own; its existing backoff lets a burst of writers drain.
    """
    from lib.tasks_pkg.persistence_wait import wait_for_persistence
    from .repository import transient_dispatch_failure
    return wait_for_persistence(task, operation, label=label, cancellable=cancellable,
                                effect_free=effect_free, transient=transient_dispatch_failure,
                                stopping=stopping)


def reread_on_contention(task, operation, *, label, cancellable=True, effect_free=False):
    """Run ``operation`` once; only a transient dispatch failure re-runs it in ``wait_for_dispatch``.

    For call sites without a persistence fence of their own: an uncontended call
    keeps its existing Stop handling, and only a lost CAS, a torn snapshot or a
    transient storage failure enters the wait.
    """
    from .repository import transient_dispatch_failure
    try:
        return operation()
    except Exception as error:
        if not transient_dispatch_failure(error):
            raise
    return wait_for_dispatch(task, operation, label=label, cancellable=cancellable, effect_free=effect_free)


def principal_for(binding):
    return PrincipalContext.system(subject_id='project-dispatch:' + binding['assignmentId'],
        owner_user_id=binding['owner'], tenant_id=binding['tenant'], scopes={'chat'})


def profile_for(assignment):
    if assignment['request'].get('profile') is not None:
        from .scope import profile_for as checked_profile
        return checked_profile(assignment)
    return {'mode': 'consult', 'tools': [], 'readPaths': [], 'writePaths': [], 'maxToolCalls': 0}


def asks_human(profile):
    """Only a Coordinator continuation whose issued policy froze ask_human may ask."""
    return _rust_bridge.call('pd_adm_asks_human', {'profile': profile})


def requires_isolated_workspace(task):
    """File grants retain reviewed candidates regardless of direct preference.

    This selects storage policy only; task/account/IO admission still validates
    the bound physical executor. Ordinary tasks never read dispatch storage.
    The mode is the grant's immutable profile, so a task whose ``bind_account``
    validated this carrier reads it from its role.
    """
    if not is_dispatch_task(task):
        return False
    binding = (task.get('config') or {}).get(KEY)
    if not isinstance(binding, dict):
        raise AbortedError('Project dispatch lost its accepted grant carrier')
    role = task.get(ROLE_KEY)
    if role is not None and role['binding'] == binding and 'mode' in role:
        return role['mode'] in ('files', 'project')
    assignment = repository_for(binding).validate(binding)
    return profile_for(assignment)['mode'] in ('files', 'project')


class DispatchAdmission:
    """One live validation of a bound dispatch root, shared by every gate of one admission.

    ``admit_dispatch`` makes it. A tool batch hands it to the calls it admitted
    and ``admitted_call`` to one call's nested gates; a gate passes it back to
    ``validated_dispatch``, which rechecks the task's in-memory carrier, identity
    and account against its row and reads no storage. It is never stored on a
    task or reused by a later admission: the tool intent (the effect fence),
    model intents, descriptor I/O and every new admission validate live.
    """
    __slots__ = ('root', 'binding', 'assignment', '_workspace')

    def __init__(self, root, binding, assignment):
        self.root = root
        self.binding = deepcopy(binding)
        self.assignment = assignment
        self._workspace = None

    def covers(self, task):
        """Whether this admission validated ``task``'s own root and its unchanged carrier."""
        return (dispatch_root(task) is self.root
                and (self.root.get('config') or {}).get(KEY) == self.binding)

    def registered_workspace(self, task):
        """The root's registered workspace row, resolved at most once per admission."""
        if self._workspace is None:
            self._workspace = owned_workspace(task, self.binding)
        return self._workspace


_CALL_ADMISSION = ContextVar('project_dispatch_call_admission', default=None)


@contextmanager
def admitted_call(admission):
    """Make ``admission`` the one every dispatch gate nested in this call decides from."""
    token = _CALL_ADMISSION.set(admission)
    try:
        yield admission
    finally:
        _CALL_ADMISSION.reset(token)


def call_admission(task):
    """The admission of the call executing now, when it validated ``task``'s own root."""
    admission = _CALL_ADMISSION.get()
    if admission is None or not isinstance(task, dict) or not is_dispatch_task(task):
        return None
    try:
        return admission if admission.covers(task) else None
    except AbortedError:
        # A sub-agent that no longer shares its Worker validates live and fails there.
        return None


def owned_workspace(task, binding=None):
    """Neither config, cwd nor a cached receipt can transfer a worktree."""
    task = dispatch_root(task)
    binding = binding or (task.get('config') or {}).get(KEY)
    if not isinstance(binding, dict):
        raise ToolAdmissionRefused('File execution has no accepted project binding')
    from lib.integration_state_repository import find_workspace
    from lib.tasks_pkg.workspace_delivery import execution_repositories, workspace_work_id
    # The grant keeps the conversation's project key. Integration registers the
    # physical root; compare it with the captured binding so retargeted aliases
    # cannot adopt another checkout. The checkout is keyed by the assignment's
    # work id that bind_account stamped from the validated association.
    project_root = str(Path(binding['projectPath']).expanduser().resolve())
    work_id = workspace_work_id(task)
    with timing_phase('dispatch_authority'):
        row = find_workspace(project_root, work_id, user_id=binding['owner'])
    cfg = task.get('config') or {}
    if not _rust_bridge.call(
        'pd_adm_check_owned_workspace',
        {
            'row': row if isinstance(row, dict) else None,
            'owner': binding['owner'],
            'work_id': work_id,
            'project_root': project_root,
            'cfg_project_path': cfg.get('projectPath'),
            'exec_repos': list(execution_repositories(task)),
        },
        sanitize=True,
    ):
        raise ToolAdmissionRefused('File execution requires its registered owned isolated worktree')
    return row


class WorkerWorkspaceUnavailable(ValueError):
    """The project root cannot host the isolated Git checkout every worker needs."""
    execution_started = False

    def __init__(self, message: str, *, code: str = 'unsupported_root', details: dict | None = None):
        super().__init__(message)
        self.code, self.details = code, details
        self.recovery = _rust_bridge.call('pd_adm_workspace_unavailable_recovery', {'code': code})


def require_isolated_worker_root(project_path, *, cancel=None, progress=None):
    """Refuse delegation before any worker conversation or grant exists.

    Preparing the root can take as long as a large folder's volume needs;
    ``progress`` observes each advance and ``cancel`` is the caller's Stop.
    """
    from lib.tasks_pkg.workspace_delivery import isolated_workspace_refusal
    refusal = isolated_workspace_refusal(project_path, cancel=cancel, progress=progress)
    if refusal is not None:
        raise WorkerWorkspaceUnavailable(refusal.message(), code=refusal.code,
                                         details=refusal.details)
    # The Worker about to start takes a prepared checkout instead of a whole tree.
    from lib.project_mod import task_spares
    task_spares.ensure(Path(project_path).expanduser().resolve())



# Model-view selections of the human request a Coordinator continuation resumes.
# Never capability authority: the grant fixes tools and permissions.
REQUEST_SELECTION_FIELDS = ('chatMode', 'memoryEnabled', 'thinkingEnabled', 'defaultThinkingDepth')
REQUEST_ROUTE_FIELDS = ('modelRef', 'preferredProviderId', 'routing', 'preset', 'provider_id', 'providerId')


def request_selection(binding, assignment, *, model, composer_route):
    """Selections a Coordinator continuation keeps from its accepted human request."""
    from lib.context_experiment_flags import normalize_context_experiment_flags
    request = assignment['request']
    accepted = repository_for(binding).accepted_attempt_config(request['delegation']['attemptId'])
    return _rust_bridge.call(
        'pd_adm_request_selection',
        {
            'accepted': accepted,
            'normalized_flags': normalize_context_experiment_flags(accepted),
            'model': model,
            'composer_route': composer_route,
        },
        sanitize=True,
    )


def execution_limits(assignment):
    """Absent request dimensions are unbounded; earlier records keep their values."""
    return _rust_bridge.call('pd_adm_execution_limits', {'assignment': assignment})


def unbounded_dispatch(assignment):
    """Project/Coordinator grants issued without ceilings record usage, never refuse it."""
    return _rust_bridge.call('pd_adm_unbounded_dispatch', {'assignment': assignment})


@dataclass(frozen=True)
class TrustedDispatch:
    """Internal keyword-only authority; a public config cannot instantiate it.

    ``follows`` pins a Coordinator follow-up: the exact settled association
    (``execution``) its new Turn continues from, and the predecessor attempt
    (``source``) its accepted config carries as the account's witness.

    One instance serves one command. The command validates the grant live
    before its first effect (``capture``, before the Turn exists) and again
    where it binds the association after creating the Turn; the principal, the
    grant's birth time and the work id it reads in between come from that
    command's latest live validation, never from another command's.
    """
    binding: dict
    follows: dict | None = None
    _validation: list = field(default_factory=list, init=False, compare=False, repr=False)

    @classmethod
    def admitted(cls, binding, assignment):
        """The dispatch of a caller that has just validated ``binding`` as ``validate`` does."""
        trusted = cls(binding)
        trusted._validation.append(assignment)
        return trusted

    def checked(self):
        assignment = repository_for(self.binding).validate(self.binding)
        self._validation[:] = [assignment]
        return assignment

    def validated(self):
        """The row of this command's latest live validation, validating now if it has none."""
        return self._validation[0] if self._validation else self.checked()

    @property
    def principal(self):
        self.validated()
        return principal_for(self.binding)

    def capture(self, config, owner, principal, recipient):
        assignment = self.validated()
        if (owner != self.binding['owner'] or recipient != self.binding['recipientId']
                or principal != principal_for(self.binding)):
            raise PermissionError('Project dispatch identity does not match its authorization')
        from lib.conversation_sync.execution_identity import public_execution_fields
        config = public_execution_fields(config)

        profile = profile_for(assignment)
        config = _rust_bridge.call('pd_adm_build_capture_config', {
            'base_config': config, 'binding': self.binding, 'assignment': assignment,
            'profile': profile, 'task_id': self.task_id,
            'execution_limits': execution_limits(assignment),
            'asks_human': bool(asks_human(profile)),
            'admission_key': KEY, 'workspace_task_key': WORKSPACE_TASK_KEY,
        }, sanitize=True)
        coordinator = profile['mode'] == 'coordinator'
        if coordinator or profile['mode'] == 'project':
            coord_id = None if coordinator else assignment['request'].get('coordinatorId')
            composer_route = apply_session_policy(recipient, config, owner=owner,
                                                  use_composer_model=coordinator,
                                                  coordinator_id=coord_id)
            if coordinator:
                selection = request_selection(self.binding, assignment, model=config['model'],
                                              composer_route=composer_route)
                config = {**selection, **config}
        return _rust_bridge.call('pd_adm_finalize_capture_config', {
            'config': config, 'mode': profile['mode'],
            'follows_source': self.follows['source'] if self.follows is not None else None,
            'follow_up_key': FOLLOW_UP_KEY,
        }, sanitize=True)

    def bind_execution(self, turn_id, attempt_id):
        execution = self.validated()['execution'] or {}
        if execution.get('turnId') == turn_id and execution.get('attemptId') == attempt_id:
            return self.validated()
        # One assignment owns its checkout across all of its resumed attempts.
        # The repository validates live once more: the Turn exists now.
        assignment = repository_for(self.binding).bind_execution(
            self.binding['assignmentId'], turn_id, attempt_id, task_id=self.task_id,
            admission=self.binding)
        self._validation[:] = [assignment]
        return assignment

    def continue_execution(self, turn_id, attempt_id):
        assignment = self.validated()
        execution = assignment['execution']
        if execution is None:
            return self.bind_execution(turn_id, attempt_id)
        if execution['attemptId'] == attempt_id and execution['turnId'] == turn_id:
            return assignment
        # A continuation advances from the live association.
        execution = self.checked()['execution']
        if execution['attemptId'] == attempt_id and execution['turnId'] == turn_id:
            return self.validated()
        # A follow-up advances only from the association its Coordinator read.
        previous = execution if self.follows is None else self.follows['execution']
        return repository_for(self.binding).continue_execution(
            self.binding['assignmentId'], previous, turn_id, attempt_id)

    @property
    def repository(self):
        return repository_for(self.binding)

    @property
    def task_id(self):
        # The work id is fixed at birth and kept by every continuation.
        execution = self.validated().get('execution') or {}
        if execution.get('taskId'):
            return execution['taskId']
        if execution:
            predecessor = self.repository.get_attempt(execution['attemptId'])
            if predecessor and predecessor.get('taskId'):
                return predecessor['taskId']
        return 'project-worker:' + self.binding['assignmentId']


# A dispatch birth's command id is ``project-dispatch:<assignment>``; storage
# names its output Turn's presentation after it (service._dispatch).
DISPATCH_OUTPUT_PRESENTATION = ('project-dispatch:', ':output')


def turn_dispatch(conversation_id, turn, accepted_config, *, user_id):
    """The grant a new Attempt of ``turn`` runs under, or ``None`` for an ordinary Turn.

    A dispatched Attempt carries its grant in its accepted config. An Attempt
    that ran unbound (a browser Continue accepted before the UI path bound
    Worker Turns) does not, yet its Turn is still the assignment's bound output
    Turn: the birth's presentation locates the assignment, and only an
    association naming this exact Turn of this recipient conversation lends its
    grant. A locator never grants authority; callers still validate the grant.
    """
    carried = accepted_config.get(KEY) if isinstance(accepted_config, Mapping) else None
    if isinstance(carried, Mapping):
        return TrustedDispatch(deepcopy(dict(carried)))
    presentation = turn.get('presentationId') if isinstance(turn, Mapping) else None
    assignment_id = _rust_bridge.call('pd_adm_parse_presentation', {
        'presentation': presentation if isinstance(presentation, str) else None,
    })
    if assignment_id is None:
        return None
    from lib.conversations.project_identity import normalize_project_path
    from lib.conversations.repository import ConversationRepository
    from .repository import ProjectDispatchRepository
    snapshot = ConversationRepository().get(conversation_id, user_id=user_id, include_messages=False)
    metadata = getattr(snapshot, 'metadata', snapshot)
    settings = metadata.get('settings') if isinstance(metadata, Mapping) else None
    project = ((settings.get('canonicalProjectPath') or settings.get('projectPath'))
               if isinstance(settings, Mapping) else None)
    if not isinstance(project, str) or not project.strip():
        return None
    repository = ProjectDispatchRepository(user_id, normalize_project_path(project.strip()))
    # Absence means an ordinary Turn; every read failure still propagates.
    assignment = next((row for row in repository.list() if row['id'] == assignment_id), None)
    execution = (assignment or {}).get('execution') or {}
    if (assignment is None or assignment['request']['recipientId'] != conversation_id
            or execution.get('turnId') != turn.get('turnId')):
        return None
    return TrustedDispatch(repository.admission(assignment_id))


def continue_recovered_execution(config, turn_id, attempt_id):
    """Bind or advance the association for an attempt started by recovery.

    Accepted-attempt recovery can see a Turn whose delegation committed it but
    has not yet bound it. Perform the same idempotent bind/continuation from its
    accepted config's server-captured carrier before dispatch. Other configs are
    untouched.
    """
    if KEY not in config:
        return None
    if not isinstance(config[KEY], dict):
        raise PermissionError('Malformed project dispatch authorization')
    return TrustedDispatch(config[KEY]).continue_execution(turn_id, attempt_id)


def restore_dispatch_identity(config, *, task=None):
    principal, attended, _ = _restored_identity(config, task=task)
    return principal, attended


def _restored_identity(config, *, task=None, admission=None):
    """The restored identity plus the assignment row its one live validation returned."""
    binding = config.get(KEY)
    if not isinstance(binding, dict):
        raise PermissionError('Malformed project dispatch authorization')
    assignment = (repository_for(binding).validate(binding) if admission is None
                  else admission.assignment)
    verdict = _rust_bridge.call(
        'pd_adm_validate_restored_config',
        {
            'config': config,
            'binding': binding,
            'assignment': assignment,
            'model_admitted': bool(_model_admitted(config, assignment)),
            'has_task': task is not None,
            'reasoning_fields': list(REASONING_FIELDS),
        },
        sanitize=True,
    )
    if not verdict['ok']:
        raise PermissionError(verdict['error'])
    if verdict['needOwnedWorkspace']:
        if admission is None:
            owned_workspace(task, binding)
        else:
            admission.registered_workspace(task)
    return principal_for(binding), False, assignment


def _model_admitted(config, assignment):
    """The carrier runs its grant's model or one its owner chose for this session.

    An owner's session choice (lib/conversations/session_model.py) is captured
    when an attempt is accepted, so at acceptance the carrier names the
    session's current choice. The owner may choose again while that attempt
    runs; its bound execution's durable accepted config still names the model
    it was accepted with, so the running call keeps its authority. Evidence
    comes only from durable owner and storage records, never from the carrier
    itself, so a carrier rewritten to any other model loses its authority.
    Storage is read only when the model differs from the grant's.
    """
    model = config.get('model')
    if model == assignment['request']['model']:
        return True
    # Only the grants capture() applies a session choice to may run one.
    if (not isinstance(model, str) or not model
            or profile_for(assignment)['mode'] not in ('project', 'coordinator')):
        return False
    binding = config[KEY]
    if model == session_model(binding['recipientId'], owner=binding['owner']):
        return True
    attempt = (assignment.get('execution') or {}).get('attemptId')
    if not attempt:
        return False
    accepted = repository_for(binding).accepted_attempt_config(attempt)
    return isinstance(accepted, Mapping) and accepted.get('model') == model


def is_file_dispatch_task(task, *, admission=None):
    """Only descriptor-confined file grants use the fixed first-party handler."""
    if not is_dispatch_task(task):
        return False
    _, assignment = validated_dispatch(task, admission=admission)
    return profile_for(assignment)['mode'] == 'files'


def is_dispatch_task(task):
    payload = task.get('_principalContext') or {}
    return _rust_bridge.call(
        'pd_adm_is_dispatch_task',
        {
            'has_key_in_config': KEY in (task.get('config') or {}),
            'has_binding_on_task': '_projectDispatchBinding' in task,
            'principal_payload': payload if isinstance(payload, dict) else None,
        },
        sanitize=True,
    )


def validate_task(task, *, require_account=True, admission=None):
    """Re-establish the bound authority; a failure also stops the task with its cause."""
    validated = validated_dispatch(task, require_account=require_account, admission=admission)
    return None if validated is None else validated[0]


def validated_dispatch(task, *, require_account=True, admission=None):
    """``validate_task`` that also returns the assignment row its single validation read.

    The row serves only the caller's current admission (its immutable request and
    execution association); it is never retained, so every later admission
    validates live authority again. ``admission`` is the ``DispatchAdmission``
    this same admission already made: deciding from it rechecks the task's
    in-memory carrier, identity and account and reads no storage. Without one,
    or for a task or carrier it did not validate, the grant is validated live.
    """
    if not is_dispatch_task(task):
        return None
    try:
        if admission is not None and admission.covers(task):
            return _validated_binding(task, require_account=require_account, admission=admission)
        with timing_phase('dispatch_authority'):
            return wait_for_dispatch(task,
                lambda: _validated_binding(task, require_account=require_account),
                label='project dispatch authority', effect_free=True)
    except AbortedError as error:
        stop_on_authority_failure(task, error)
        raise


def admit_dispatch(task):
    """One live validation of ``task``'s grant, shared by every gate of this admission.

    Returns the ``DispatchAdmission`` (``None`` for a task without dispatch
    authority); a failure stops the task with its cause, as ``validated_dispatch``.
    """
    validated = validated_dispatch(task)
    if validated is None:
        return None
    binding, assignment = validated
    return DispatchAdmission(dispatch_root(task), binding, assignment)


def _validated_binding(task, *, require_account, admission=None):
    """``(binding, assignment)`` of one validation.

    ``admission`` (one that covers ``task``) supplies the row, registered
    workspace and bound-executor verdict; every in-memory fence below still runs.
    """
    config = task.get('config') or {}
    if not is_dispatch_task(task):
        return None
    root = dispatch_root(task)
    if root is not task:
        return _validated_binding(root, require_account=require_account, admission=admission)
    if task.get('aborted'):
        raise DispatchTaskInterrupted(task.get('_abort_reason'))
    if KEY not in config:
        raise AbortedError('Project dispatch lost its accepted grant carrier')
    try:
        # The validated row is current evidence: its association is immutable once
        # bound, and binding precedes executor birth, so a reread cannot differ.
        principal, attended, assignment = _restored_identity(config, task=task, admission=admission)
    except Exception as error:
        raise AbortedError(f'Project dispatch authority is no longer available: {error}') from error
    # A stop (restart quiesce, owner Stop, fence) can also land while the identity
    # is restored from storage (the 2026-11-13 04:28 calls); it keeps its own cause.
    if task.get('aborted'):
        raise DispatchTaskInterrupted(task.get('_abort_reason'))
    attempt = None
    check_attempt = bool(require_account and admission is None and assignment['execution'] is not None)
    if check_attempt:
        execution = assignment['execution']
        repository = repository_for(config[KEY])
        if repository.attempt_get is None:
            from lib.turn_lifecycle import get_attempt
            attempt = get_attempt(execution['attemptId'], user_id=config[KEY]['owner'])
        else:
            attempt = repository.attempt_get(execution['attemptId'], user_id=config[KEY]['owner'])
    verdict = _rust_bridge.call(
        'pd_adm_validate_task_binding',
        {
            'task_fields': {
                'id': task.get('id'),
                '_turnId': task.get('_turnId'),
                '_attemptId': task.get('_attemptId'),
                '_principalContext': task.get('_principalContext'),
                '_attended': task.get('_attended'),
                'convId': task.get('convId'),
                '_parentTaskId': task.get('_parentTaskId'),
            },
            'principal_payload': principal.to_payload(),
            'attended': bool(attended),
            'binding': config[KEY],
            'assignment': assignment,
            'attempt': attempt if isinstance(attempt, dict) else None,
            'check_attempt': check_attempt,
        },
        sanitize=True,
    )
    if not verdict['ok']:
        if verdict['errorKind'] == 'mismatch':
            raise DispatchIdentityMismatch(verdict['mismatchKind'], verdict['message'])
        raise AbortedError(verdict['message'])
    if require_account and (task.get('_executionBudget') is None
            or id(task['_executionBudget']) != task.get('_projectDispatchAccountId')):
        raise AbortedError('Project dispatch requires its bound conserved execution account')
    return config[KEY], assignment


def granted_coordinator_scope(task):
    """``(bound, scope)``: the Coordinator scope the grant ``bind_account`` validated fixed.

    ``bound`` is False for a task that never bound its account. The scope (None
    for a Worker, consultation or file grant) comes from request and grant
    fields no mutation can change, so it reads no storage; live authority stays
    with the admissions that fence effects (model dispatch intents, tool
    admission). A carrier that no longer matches the bound grant is lost
    authority and stops the task.
    """
    role = task.get(ROLE_KEY)
    if role is None:
        return False, None
    if (task.get('config') or {}).get(KEY) != role['binding']:
        error = AbortedError('Project dispatch lost its accepted grant carrier')
        stop_on_authority_failure(task, error)
        raise error
    return True, (None if role['coordinatorScope'] is None else dict(role['coordinatorScope']))


def _granted_role(binding, assignment):
    from .scope import coordinator_grant_scope
    return {'binding': deepcopy(binding), 'coordinatorScope': coordinator_grant_scope(assignment),
            'mode': profile_for(assignment)['mode']}


def bind_account(task):
    validated = validated_dispatch(task, require_account=False)
    if validated is None:
        return
    binding, validated_row = validated

    task['_projectDispatchBinding'] = deepcopy(binding)
    task[ROLE_KEY] = _granted_role(binding, validated_row)
    from lib.agent_core.execution_budget import _ensure_execution_budget
    budget = _ensure_execution_budget(task)

    from .accounting import holder_consumption
    assigned = wait_for_dispatch(task,
        lambda: repository_for(binding).read(binding['assignmentId']),
        label='project dispatch account', effect_free=True)
    # The checkout and the occurrence ledger belong to the assignment. Each
    # physical attempt is its own durable-worker task, so every attempt borrows
    # the association's work id: it keys the checkout registration and is the
    # ledger's root, and a resumed attempt continues both.
    from lib.tasks_pkg.workspace_delivery import WORKSPACE_WORK_ID_KEY
    work_id = repository_for(binding).workspace_task_id(assigned)
    task[WORKSPACE_WORK_ID_KEY] = work_id

    # A Coordinator follow-up starts a new Turn, so storage issues it no
    # _resumeSource; its accepted witness names the settled predecessor instead.
    config = task.get('config') or {}
    follow_up = config.get(FOLLOW_UP_KEY) if not config.get('_resumeSource') else None
    resume = config.get('_resumeSource') or follow_up or {}
    account_nonce = _rust_bridge.call('pd_adm_select_account_nonce', {
        'assigned': assigned, 'is_resume': bool(resume),
    }, sanitize=True)
    if account_nonce is None:
        import uuid
        account_nonce = uuid.uuid4().hex
    shared_id = assigned['request'].get('delegation', {}).get('policy', {}).get('requestBudgetId')
    limited = not unbounded_dispatch(assigned)
    # Every successor Attempt of the bound Turn continues the assignment's one
    # account, whatever settled its predecessor. task_start supplies the
    # authority-issued _resumeSource through restore_accepted_attempt_config.
    execution = assigned.get('execution') or {}
    continued = bool(resume.get('attemptId')) and resume.get('attemptId') != execution.get('attemptId')
    if continued:
        from lib.turn_lifecycle import LIVE_ATTEMPT_STATUSES
        predecessor = repository_for(binding).get_attempt(resume['attemptId'])
        try:
            _rust_bridge.call(
                'pd_adm_check_continued_predecessor',
                {
                    'predecessor': dict(predecessor) if isinstance(predecessor, Mapping) else None,
                    'resume': resume,
                    'execution': execution,
                    'recipient_id': assigned['request']['recipientId'],
                    'is_follow_up': bool(follow_up),
                    'live_statuses': list(LIVE_ATTEMPT_STATUSES),
                },
                sanitize=True,
            )
        except ValueError as err:
            raise AbortedError(str(err)) from None
        task['_interruptedToolEffects'] = settle_interrupted_tools(task, binding, work_id, assigned,
                                                                   fold=not limited)

    def observe_reservation(event):
        def record(row):
            row['toolReservations']['count'] = _rust_bridge.call('pd_adm_advance_reservation', {
                'counter': row['toolReservations'], 'work_id': work_id,
                'account_nonce': account_nonce, 'reservation_ordinal': event['reservation_ordinal'],
            })
        wait_for_dispatch(task,
            lambda: repository_for(binding).mutate(binding['assignmentId'], record),
            label='project dispatch tool reservation')

    reservations = 0
    if shared_id:
        def register_counter(row):
            row['toolReservations'] = _rust_bridge.call('pd_adm_check_reservation_counter', {
                'stored': row.get('toolReservations'), 'work_id': work_id,
                'account_nonce': account_nonce, 'continued': bool(continued),
            })
        registered = wait_for_dispatch(task,
            lambda: repository_for(binding).mutate(binding['assignmentId'], register_counter),
            label='project dispatch reservation account')
        reservations = registered['toolReservations']['count']
    def observe(event):

        event = {**event, 'root_task_id': work_id, 'account_nonce': account_nonce}
        repository = repository_for(binding)
        # One live validation per model dispatch, before its intent, so a refused
        # dispatch records nothing. The intent CAS refuses a revoked or revised
        # grant; after it, the same admission rechecks the in-memory carrier,
        # identity and account (no storage), so a Stop or identity loss during
        # the intent's wait is still refused before the provider sees the request.
        decided = admit_dispatch(task) if event['phase'] == 'dispatch_intent' else None
        def record(assignment):
            from .accounting import _retained
            res = _rust_bridge.call(
                'pd_adm_record_model_occurrence',
                {
                    'assignment': assignment,
                    'event': event,
                    'binding_revision': binding['revision'],
                    'limited': bool(limited),
                    'retained': int(_retained()),
                },
            )
            if not res['ok']:
                if res['errorKind'] == 'revoked':
                    from .repository import DispatchGrantRevoked
                    raise DispatchGrantRevoked(res['message'])
                if res['errorKind'] == 'aborted':
                    raise AbortedError(res['message'])
                raise ValueError(res['message'])
            assignment.clear()
            assignment.update(res['assignment'])
            return assignment
        try:
            wait_for_dispatch(task,
                lambda: repository.mutate(binding['assignmentId'], record),
                label='project dispatch model occurrence',
                cancellable=event['phase'] == 'dispatch_intent')
        except AbortedError:
            raise
        except Exception as error:
            stop_on_authority_failure(task, error)
            from .repository import DispatchGrantRevoked
            message = (str(error) if isinstance(error, DispatchGrantRevoked)
                       else 'Project dispatch usage could not be durably acknowledged')
            raise AbortedError(message) from error
        if decided is not None:
            validated_dispatch(task, admission=decided)
    # ExecutionBudget serializes observer admission/settlement. Only locally
    # live occurrences from this exact account may overlap; an intent whose
    # settlement failed remains durable and blocks further effects.
    active_tools = set()
    # Ordinals whose intent this observer went on to write (a write that raised
    # may still have committed). Until its settlement commits, an ordinal stays
    # here, so a retained settlement is written again.
    written_intents = set()

    def observe_tool(event):
        from .repository import DispatchGrantRevoked
        if event['phase'] == 'intent':
            # The call's own admission decided this effect; recheck the live task only.
            validate_task(task, admission=call_admission(task))
            written_intents.add(event['tool_ordinal'])
        elif event['phase'] == 'not_entered' and event['tool_ordinal'] not in written_intents:
            # Refused before its intent was written: nothing to settle. Touching
            # storage here let a restart that also stops storage turn a call that
            # never started into an unsettled one (drill admission-cut, window A).
            return
        selected = {key: event[key] for key in ('tool_ordinal', 'task_id',
                    'tool_call_id', 'tool_name', 'phase')}
        selected.update(root_task_id=work_id, account_nonce=account_nonce)
        def record(row):
            from .accounting import _retained
            from .repository import CONTRACT
            from .scope import granted_tools
            profile = profile_for(row)
            res = _rust_bridge.call(
                'pd_adm_record_tool_occurrence',
                {
                    'row': row,
                    'selected': selected,
                    'binding_revision': binding['revision'],
                    'account_nonce': account_nonce,
                    'granted_tools': list(granted_tools(profile, assignment=row)) if selected['phase'] == 'intent' else [],
                    'active_tools': list(active_tools),
                    'limited': bool(limited),
                    'terminal_tool_phases': list(CONTRACT['terminalToolPhases']),
                    'retained': int(_retained()),
                },
            )
            if not res['ok']:
                kind = res['errorKind']
                if kind == 'revoked':
                    raise DispatchGrantRevoked(res['message'])
                if kind == 'unconfirmed':
                    raise UnconfirmedToolEffect(res['blocking'])
                raise AbortedError(res['message'])
            row.clear()
            row.update(res['row'])
            return row
        try:
            wait_for_dispatch(task,
                lambda: repository_for(binding).mutate(binding['assignmentId'], record),
                label='project dispatch tool occurrence',
                cancellable=event['phase'] == 'intent')
        except UnconfirmedToolEffect as refused:
            raise AbortedError(unconfirmed_effect_message(
                refused.row, _producing_turn(task, binding, refused.row),
                repeatable_exempt=not limited)) from None
        except DispatchGrantRevoked as error:
            stop_on_authority_failure(task, error)
            raise AbortedError(f'Project dispatch authority is no longer available: {error}') from error
        finally:
            if event['phase'] != 'intent':
                active_tools.discard(event['tool_ordinal'])
        if event['phase'] != 'intent':
            written_intents.discard(event['tool_ordinal'])
        if event['phase'] == 'intent':
            # The effect fence: one live validation once the intent is durable.
            validate_task(task)
            active_tools.add(event['tool_ordinal'])
    # A finite grant's ledger is its conserved call budget, so it keeps every call.
    # A repeatable call elsewhere opens no intent but keeps the intent's live
    # validation: authority withdrawn inside a batch still stops a read.
    budget.bind_model_attempt_observer(observe, tool_observer=observe_tool,
        tool_reservation_observer=observe_reservation if shared_id else None,
        observe_repeatable_tools=limited,
        repeatable_tool_admission=None if limited else (lambda _actor: validate_task(task)))
    if continued:
        tokens, _, complete = holder_consumption(assigned)
        wm = _rust_bridge.call('pd_adm_continuation_watermarks', {'assigned': assigned})
        ordinal, tool_ordinal = wm['ordinal'], wm['tool_ordinal']
        if tokens or ordinal or tool_ordinal or reservations or not complete:
            budget.restore_model_account(
                root_task_id=task['id'], consumed_tokens=tokens,
                last_attempt_ordinal=ordinal, usage_complete=complete)
            budget.restore_tool_account(root_task_id=task['id'], last_tool_ordinal=tool_ordinal,
                                        last_reservation_ordinal=reservations)
    task['_projectDispatchAccountId'] = id(budget)


class UnconfirmedToolEffect(AbortedError):
    """An earlier occurrence's durable intent fences this effect; ``row`` is that intent."""

    def __init__(self, row):
        self.row = deepcopy(row)
        super().__init__(unconfirmed_effect_message(self.row, None, repeatable_exempt=False))


def unconfirmed_effect_message(row, turn_id, *, repeatable_exempt):
    """The fence refusal: the exact occurrence and how to settle it."""
    return _rust_bridge.call(
        'pd_adm_unconfirmed_effect_message',
        {'row': row, 'turn_id': turn_id, 'repeatable_exempt': bool(repeatable_exempt)},
    )


def _producing_turn(task, binding, row):
    """The Turn whose attempt admitted ``row``, or ``None`` when it cannot be read."""
    if row['task_id'] == task.get('id'):
        return task.get('_turnId')
    prefix = 'conversation-attempt:'
    if not row['task_id'].startswith(prefix):
        return None
    try:
        attempt = repository_for(binding).get_attempt(row['task_id'][len(prefix):])
    except Exception:
        logger.debug('[ProjectDispatch] producing Turn of %s unavailable', row['task_id'], exc_info=True)
        return None
    return attempt.get('turnId') if isinstance(attempt, Mapping) else None


def settle_interrupted_tools(task, binding, work_id, assigned, *, fold):
    """Settle the earlier attempts' open tool intents as interrupted, effect unknown."""
    from .accounting import _retained
    from .repository import CONTRACT
    if not any(item['phase'] == 'intent' for item in assigned.get('toolAttempts', [])):
        return []
    settled = []

    def settle(row):
        settled.clear()
        res = _rust_bridge.call(
            'pd_adm_settle_interrupted_tools',
            {
                'row': row,
                'work_id': work_id,
                'fold': bool(fold),
                'terminal_tool_phases': list(CONTRACT['terminalToolPhases']),
                'retained': int(_retained()),
            },
        )
        row.clear()
        row.update(res['row'])
        settled.extend(res['settled'])
        return row
    wait_for_dispatch(task,
        lambda: repository_for(binding).mutate(binding['assignmentId'], settle),
        label='project dispatch interrupted tool settlement')
    if settled:
        logger.warning('[ProjectDispatch] continuation settled interrupted tool intents assignment=%s '
                       'task=%s calls=%s', binding['assignmentId'], task.get('id'),
                       ','.join('%s#%d' % (item['tool_name'], item['tool_ordinal']) for item in settled))
    return list(settled)


def acknowledge_tool_effect(task, operation_id):
    """Record the Worker's acknowledgement of one unknown effect in its own ledger."""
    if not is_dispatch_task(task):
        return None
    binding = validate_task(task)
    repository = repository_for(binding)
    initial = reread_on_contention(task, lambda: repository.read(binding['assignmentId']),
                                   label='project dispatch tool ledger', effect_free=True)
    probe = _rust_bridge.call(
        'pd_adm_acknowledge_tool_effect', {'row': initial, 'operation_id': operation_id}
    )
    if not probe['found']:
        return None
    if not probe['mutated']:
        return probe['item']
    acknowledged = []

    def acknowledge(row):
        acknowledged.clear()
        res = _rust_bridge.call(
            'pd_adm_acknowledge_tool_effect', {'row': row, 'operation_id': operation_id}
        )
        if res['found']:
            row.clear()
            row.update(res['row'])
            acknowledged.append(res['item'])
        return row
    wait_for_dispatch(task,
        lambda: repository.mutate(binding['assignmentId'], acknowledge),
        label='project dispatch tool acknowledgement')
    if acknowledged:
        logger.warning('[ProjectDispatch] unknown tool effect acknowledged assignment=%s call=%s#%d',
                       binding['assignmentId'], acknowledged[0]['tool_name'],
                       acknowledged[0]['tool_ordinal'])
    return acknowledged[0] if acknowledged else None
