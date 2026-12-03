"""Task-to-workspace lifecycle adapter; integration_control owns Git delivery.

Entry points: bind_worker_workspace before the runner, capture_workspace_evidence
before terminal tool state is released, and settle_task_workspaces at settlement.
Ordinary canonical roots execute directly by default; workspace_policy makes
isolation opt-in independent of Git publication. Dispatched file grants still
require isolated candidates. Existing owner/task registrations always retain
their binding and settlement authority. File/cwd
receipts are diagnostic, never proof of workspace ownership; no sibling inventory
infers ownership.
Runtime metadata caches the existing integration origin, not a second schema or
store. File/cwd arguments under the canonical root route to the bound checkout;
literal cross-checkout shell writes are refused, not rewritten. Opaque programs
remain cooperative: this adapter is not an all-tool filesystem sandbox.
"""
from __future__ import annotations

from collections.abc import Callable
from dataclasses import dataclass
import os
from pathlib import Path
import time

from lib.git_runtime import GIT_METADATA_CWD, GIT_STALL_SECONDS, beyond_git_ceiling, git_executable
from lib.git_checkpoint_policy import FORBIDDEN_CHECKPOINT_ROOTS, git_policy_environment
from lib.log import get_logger

from lib.observability import observe_task_completion
from lib.tasks_pkg import _core_rust_bridge as _bridge
logger = get_logger(__name__)
_MAX_EVIDENCE = 200
_SCHEMA = 'tofu.workspace-delivery/v1'


class WorkspaceBindingError(RuntimeError):
    """The requested execution root could not be safely bound."""

    def __init__(self, message: str, *, user_hint: str | None = None):
        super().__init__(message)
        # Bilingual recovery rendered verbatim by the task-start failure lane.
        self.user_hint = user_hint


@dataclass(frozen=True)
class IsolationRefusal:
    """Why a dispatched worker cannot own an isolated checkout, and the human remedy.

    ``code`` names the cause (managed_repository's codes, or this module's own
    root checks); ``details`` carries its structured facts, if any.
    """
    reason: str
    remedy: str
    remedy_zh: str
    code: str = 'unsupported_root'
    details: dict | None = None

    def message(self) -> str:
        return f'{self.reason} {self.remedy}'

    def hint(self) -> str:
        return f'解决办法 / How to fix:\n• {self.remedy_zh}\n\n• {self.remedy}'


class _AdmissionStop:
    """Cooperative Stop as admission observes it; supervised Git polls ``is_set``."""

    def __init__(self, task: dict):
        self._task = task

    def is_set(self) -> bool:
        event = self._task.get('abort_event')
        return bool(self._task.get('aborted') or (event is not None and event.is_set()))


def _check_workspace_cancelled(task: dict) -> None:
    """Keep cooperative Stop distinct from a failed workspace binding."""
    if _AdmissionStop(task).is_set():
        from lib.llm.llm_errors import AbortedError
        raise AbortedError('Task cancelled during workspace admission')


def _outcome_pair(task: dict) -> dict:
    from lib.turn_verdict import derive_task_verdict
    verdict = derive_task_verdict(task)
    return _bridge.call('lifecycle_and_delivery.workspace_task_outcome', {
        'status': str(task.get('status') or ''),
        'aborted': bool(task.get('aborted')),
        'finish_reason': str(task.get('finishReason') or ''),
        'verdict_status': getattr(verdict.status, 'value', str(verdict.status or '')),
        'verdict_cause': str(verdict.cause or ''),
        'verdict_evidence': getattr(verdict.evidence, 'value', str(verdict.evidence or '')),
    })


def task_outcome(task: dict) -> str:
    """Only the canonical completed verdict can authorize publication."""
    return str(_outcome_pair(task)['task_outcome'])


RESTART_INTERRUPTED = 'interrupted'


def workspace_outcome(task: dict) -> str:
    """The workspace delivery outcome of one attempt, read from its abort cause."""
    return str(_outcome_pair(task)['workspace_outcome'])


def _local_path(value) -> str:
    if not isinstance(value, str) or not value or value.startswith('remote:'):
        return ''
    return os.path.realpath(os.path.expanduser(value))


def _checkout_git(git_dir: str, arguments: list[str], cancel=None):
    """Read explicit metadata without starting the child on the project mount.

    Its duration follows the volume holding ``git_dir``, not the work, so no
    wall-clock deadline applies: only a whole shared stall window in which no
    Git thread ran, or ``cancel`` (admission Stop), ends it early.
    """
    from lib.project_mod.activity_supervised_process import (
        ProcessCancelled, ProcessStalled, run_activity_supervised)
    try:
        return run_activity_supervised(
            [git_executable(), '-c', 'core.fsmonitor=false',
             f'--git-dir={git_dir}', *arguments], cwd=GIT_METADATA_CWD,
            env=git_policy_environment(), stall_seconds=GIT_STALL_SECONDS,
            cancellation=cancel)
    except ProcessCancelled as error:
        from lib.llm.llm_errors import AbortedError
        raise AbortedError('Task cancelled during workspace admission') from error
    except ProcessStalled as error:
        raise WorkspaceBindingError(
            f'Git workspace metadata inspection made no progress and was stopped: {error}',
            user_hint=f'Git 工作区元数据读取在 {GIT_STALL_SECONDS:g} 秒内没有任何进展（项目文件系统无响应），'
                      '已停止。请检查项目文件系统是否可访问，然后重试。\n'
                      f'Git workspace metadata reads made no progress for {GIT_STALL_SECONDS:g}s '
                      '(the project filesystem stopped responding). Check that it is accessible, '
                      'then retry.') from error
    except (OSError, RuntimeError) as error:
        raise WorkspaceBindingError(f'Cannot read Git workspace metadata: {error}') from error


def _checkout(path: str, *, cancel=None) -> tuple[str, str] | None:
    """Validate the nearest checkout using its metadata, including deleted files.

    As with Git, none lies beyond a ``GIT_CEILING_DIRECTORIES`` entry.
    """
    from lib.project_mod.workspace_lease import _checkout_binding, WorkspaceBusyError

    if not path:
        return None
    try:
        binding = _checkout_binding(path)
    except (OSError, UnicodeError, WorkspaceBusyError) as error:
        raise WorkspaceBindingError(f'Cannot identify workspace repository: {error}') from error
    if binding is None:
        return None
    root, expected_common, git_dir = binding[:3]
    candidate = Path(_local_path(path))
    if candidate.is_relative_to(git_dir) or candidate.is_relative_to(expected_common):
        raise WorkspaceBindingError('Git metadata cannot be used as an execution workspace')
    if beyond_git_ceiling(candidate if candidate.is_dir() else candidate.parent, root):
        return None
    result = _checkout_git(
        git_dir, ['rev-parse', '--is-bare-repository', '--git-common-dir'], cancel)
    parsed = _bridge.call('runtime_and_workspace.workspace_parse_checkout_output', {
        'phase': 'rev_parse',
        'root': root,
        'returncode': result.returncode,
        'stdout': result.stdout or '',
        'stderr': result.stderr or '',
    })
    common = _local_path(os.path.join(GIT_METADATA_CWD, parsed['raw_common_dir']))
    _bridge.call('runtime_and_workspace.workspace_parse_checkout_output', {
        'phase': 'verify_common',
        'is_bare': parsed['is_bare'],
        'common': common,
        'expected_common': str(expected_common),
    })
    # Git parses includes and worktree configuration. Forcing --work-tree would
    # silently replace core.worktree and even turn a bare repository into one.
    configured = _checkout_git(git_dir, ['config', '--path', '--get', 'core.worktree'], cancel)
    parsed_config = _bridge.call('runtime_and_workspace.workspace_parse_checkout_output', {
        'phase': 'core_worktree',
        'returncode': configured.returncode,
        'stdout': configured.stdout or '',
        'stderr': configured.stderr or '',
    })
    if parsed_config['configured_worktree'] is not None:
        root = _local_path(os.path.join(git_dir, parsed_config['configured_worktree']))
        if not Path(root).is_dir():
            raise WorkspaceBindingError('Configured Git workspace is unavailable')
    return root, str(Path(common).parent)


def _has_commit(root: str, *, cancel=None) -> bool:
    from lib.project_mod.workspace_lease import _checkout_binding

    binding = _checkout_binding(root)
    if binding is None:
        return False
    result = _checkout_git(
        binding[2], ['rev-parse', '--verify', '--quiet', 'HEAD^{commit}'], cancel)
    return result.returncode == 0


# Primary repositories with their own committed history, verified isolatable in
# this process, keyed by real root: the (device, inode) of the ``.git`` they
# were verified with. Tofu never changes such a repository, so only a replaced
# ``.git`` can change the verdict; managed and plain folders always prepare.
_ISOLATABLE_USER_REPOSITORIES: dict[str, tuple[int, int]] = {}


def _git_dir_identity(root: str) -> tuple[int, int] | None:
    try:
        status = os.stat(os.path.join(root, '.git'))
    except OSError:
        return None
    return status.st_dev, status.st_ino


def _rust_isolation_refusal(code: str, project_path: str, detail_arg: str = '') -> IsolationRefusal:
    payload = _bridge.call('execution_and_rounds.build_isolation_refusal', {
        'code': code,
        'project_path': str(project_path),
        'detail_arg': str(detail_arg),
    })
    return IsolationRefusal(
        payload['reason'],
        payload['remedy'],
        payload['remedy_zh'],
        code=payload['code'],
    )


def isolated_workspace_refusal(project_path: str, *, cancel=None, progress=None,
                               refresh: bool = True) -> IsolationRefusal | None:
    """Prepare this root for isolated workers, or explain what Tofu cannot fix."""
    local = _local_path(project_path)
    if not local or not os.path.isdir(local):
        return _rust_isolation_refusal('folder_missing', project_path)
    identity = _git_dir_identity(local)
    if identity is not None and _ISOLATABLE_USER_REPOSITORIES.get(local) == identity:
        return None
    from lib.project_mod.managed_repository import (
        ManagedRepositoryUnavailable, PreparationCancelled, prepare_managed_repository,
    )
    try:
        preparation = prepare_managed_repository(local, refresh=refresh, progress=progress,
                                                 cancel=cancel)
    except ManagedRepositoryUnavailable as error:
        return IsolationRefusal(error.reason, error.remedy, error.remedy_zh,
                                code=error.code, details=error.details)
    except PreparationCancelled as error:
        from lib.llm.llm_errors import AbortedError
        raise AbortedError('Task cancelled during workspace admission') from error
    try:
        source = _checkout(local, cancel=cancel)
    except WorkspaceBindingError as error:
        return _rust_isolation_refusal('unsupported_git_layout', project_path, str(error))
    has_commit = (source is not None and source[0] == source[1]
                  and local == source[0]
                  and _has_commit(source[0], cancel=cancel))
    refusal = _bridge.call('runtime_and_workspace.workspace_select_isolated_refusal', {
        'project_path': str(project_path),
        'local': local,
        'source': list(source) if source is not None else None,
        'has_commit': has_commit,
    })
    if refusal is not None:
        return IsolationRefusal(
            refusal['reason'], refusal['remedy'], refusal['remedy_zh'],
            code=refusal['code'])
    from lib.project_mod.managed_repository import delivery_commits
    if (preparation.state == 'user_repository' and identity is not None
            and delivery_commits(source[0]) is not None):
        _ISOLATABLE_USER_REPOSITORIES[local] = identity
    return None


def _admission_progress(task: dict):
    """Each observed advance of root preparation or workspace admission is this
    Worker's liveness until its first round (``tasks_pkg.liveness``)."""
    def advanced():
        task['_dispatch_heartbeat'] = time.time()
    return advanced


def _refuse_unisolatable_dispatch_root(task: dict) -> None:
    """Prepare a file/project worker's root, or fail before its first model request."""
    from lib.project_dispatch.admission import KEY, requires_isolated_workspace
    if not requires_isolated_workspace(task):
        return
    refusal = isolated_workspace_refusal(task['config'][KEY]['projectPath'],
                                         cancel=_AdmissionStop(task),
                                         progress=_admission_progress(task), refresh=False)
    if refusal is not None:
        raise WorkspaceBindingError(refusal.message(), user_hint=refusal.hint())


def _read_only(path: str, task: dict) -> bool:
    path = _local_path(path)
    if not path:
        return False
    from lib.project_mod.config import build_root_policy, readonly_in_roots
    config = task.get('config') or {}
    primary = config.get('projectPath')
    if not primary:
        return False
    # Explicit writable descendants override readonly parents, exactly as at
    # write admission. Extra readonly fences stay conservative before binding.
    extras = list(config.get('projectPaths') or [])
    policy = build_root_policy(primary, extras, config.get('readOnlyPaths'))
    fences = build_root_policy(primary, list(dict.fromkeys([
        *extras, *(config.get('readOnlyPaths') or [])])), config.get('readOnlyPaths'))
    # Unregistered readonly ancestors are fences, not inferred writable roots.
    if readonly_in_roots(path, policy['roots'].values()):
        return True
    if not any(Path(path).is_relative_to(os.path.realpath(state['path']))
               for state in policy['roots'].values()):
        return readonly_in_roots(path, fences['roots'].values())
    return False


def _roots(task: dict, project_path: str = '', project_paths=None) -> list[str]:
    config = task.get('config') or {}
    values = [project_path or config.get('projectPath'),
              *(project_paths if project_paths is not None
                else config.get('projectPaths') or [])]
    return list(dict.fromkeys(p for value in values
                              if (p := _local_path(value)) and not _read_only(p, task)))


def _owner(task: dict) -> int:
    from lib.tasks_pkg.manager import task_user_id
    return int(task_user_id(task))


WORKSPACE_WORK_ID_KEY = '_workspaceWorkId'


def workspace_work_id(task: dict) -> str:
    """The integration work id that keys this task's checkout registration.

    Normally the physical task id. A project-dispatch Worker's checkout belongs
    to its assignment: admission stamps the assignment's work id on every
    physical attempt, so a resumed attempt continues the same checkout,
    checkpoints and delivery receipt instead of creating another.
    """
    return str(task.get(WORKSPACE_WORK_ID_KEY) or task['id'])


def _emit_workspace_preparing(task: dict) -> None:
    """Present expensive isolation only when it is actually about to happen."""
    if task.get('_workspacePreparing'):
        return
    task['_workspacePreparing'] = True
    try:
        from lib.agent_core.events import Phase, emit_phase
        emit_phase(
            task, Phase.WORKING,
            detail='Preparing the task workspace; capturing project input and creating an isolated checkout…',
            detailKey='stream.phase.workspacePreparing')
    except Exception as error:
        logger.debug('[WorkspaceDelivery] preparation phase emit failed: %s', error)


def _start_storage(task: dict, operation, *, start: bool, label: str,
                   effect_free: bool = False):
    """At task start a transient storage refusal waits instead of failing it.

    The persistence-wait contract retains the exact replay-safe operation until
    ACK, owner Stop or server shutdown (2026-11-06 18:03: a start failed on
    ``database_timeout`` while the authority was congested). Terminal and
    refresh bindings keep their existing failure handling.
    """
    if not start:
        return operation()
    from lib.tasks_pkg.persistence_wait import wait_for_persistence
    from lib.llm.llm_errors import AbortedError
    try:
        return wait_for_persistence(task, operation, label=label, effect_free=effect_free)
    except AbortedError:
        # The workspace cancellation vocabulary is the task's Stop, not the
        # storage wait's.
        _check_workspace_cancelled(task)
        raise


def _binding(path: str, task: dict, source: tuple[str, str] | None, *,
             create=False, cancel=None) -> dict | None:
    """Bind ``path``; ``source`` is the ``_checkout(path)`` identity its caller just read."""
    import functools
    from lib.integration_state_repository import find_workspace
    from lib.observability import measure_task_startup

    forbidden_root = False
    if source:
        relative = Path(_local_path(path)).relative_to(source[0])
        forbidden_root = bool(relative.parts
                              and relative.parts[0] in FORBIDDEN_CHECKPOINT_ROOTS)
    path_is_readonly = bool(source) and not forbidden_root and _read_only(path, task)
    gate = _bridge.call('runtime_and_workspace.workspace_validate_binding', {
        'phase': 'pre_lookup',
        'in_forbidden_root': forbidden_root,
        'has_source': source is not None,
        'path_is_readonly': path_is_readonly,
        'canonical_is_readonly': (bool(source) and not forbidden_root
                                  and not path_is_readonly
                                  and _read_only(source[1], task)),
    })
    if gate['skip']:
        return None
    # create_workspace registers its clean task-created checkout before tools
    # receive it. Otherwise only explicit existing registration is authority;
    # a linked cwd, even with task-stamped writes, cannot claim a dirty peer.
    work_id = workspace_work_id(task)
    lookup = functools.partial(find_workspace, source[1], work_id, user_id=_owner(task))
    with measure_task_startup('workspace_lookup'):
        registered = _start_storage(task, lookup, start=create, label='workspace lookup',
                                    effect_free=True)
    if registered is None:
        gate = _bridge.call('runtime_and_workspace.workspace_validate_binding', {
            'phase': 'unregistered',
            'source_toplevel': source[0],
            'source_canonical': source[1],
            'create': create,
        })
        if not gate['should_create']:
            return None
        from lib.project_mod.workspace_policy import resolve_workspace_mode
        from lib.project_dispatch.admission import requires_isolated_workspace
        try:
            with measure_task_startup('workspace_mode'):
                mode = resolve_workspace_mode(source[1], cancel=cancel)
            # Dispatch file grants require an owned candidate and explicit
            # publication. This is an additional restriction, never authority;
            # consult roots are readonly and do not reach workspace creation.
            if requires_isolated_workspace(task):
                mode = 'isolated'
        except Exception as exc:
            _check_workspace_cancelled(task)
            raise WorkspaceBindingError(
                'Workspace mode admission failed: ' + str(exc)[:500]) from exc
        _check_workspace_cancelled(task)
        task.setdefault('_workspaceExecutionModes', {})[source[1]] = mode
        if mode == 'direct':
            return None
        from lib.integration_control import create_task_workspace
        _emit_workspace_preparing(task)
        create_task_workspace(source[1], work_id, user_id=_owner(task),
            conversation_id=str(task.get('convId') or ''),
            title=str(task.get('lastUserQuery') or '')[:500], task=task,
            progress=_admission_progress(task))
        with measure_task_startup('workspace_lookup'):
            registered = _start_storage(task, lookup, start=create, label='workspace lookup',
                                        effect_free=True)
        if registered is None:
            raise WorkspaceBindingError('New workspace registration was not acknowledged')
    workspace = _local_path(registered.get('workspace_path'))
    if _read_only(workspace, task):
        raise WorkspaceBindingError('Registered workspace is readonly; writable execution refused')
    restored = (_restore_missing_checkout(source[1], work_id, task)
                if create and registered.get('managed') and not os.path.lexists(workspace)
                else None)
    actual = _checkout(workspace, cancel=cancel)
    _bridge.call('runtime_and_workspace.workspace_validate_binding', {
        'phase': 'actual',
        'workspace': workspace,
        'source_toplevel': source[0],
        'source_canonical': source[1],
        'actual': list(actual) if actual is not None else None,
        'workspace_is_readonly': False,
    })
    # Every binding, not only creation: a retried start or a later policy
    # refresh must still find the canonical folder's shared data in place.
    from lib.project_mod.managed_repository import link_shared_paths
    with measure_task_startup('workspace_link'):
        link_shared_paths(source[1], workspace)
    # Pass the canonical root: even a disappearing registration must not fall
    # through integration's linked-checkout adoption path.
    from lib.integration_control import bind_task_workspace
    try:
        # Idempotent: an existing registration and delivery receipt are reused.
        # A start binding names this attempt: a receipt an earlier attempt of
        # the work id left reopens as this attempt's generation.
        with measure_task_startup('workspace_bind'):
            result = _start_storage(task, functools.partial(
                bind_task_workspace, source[1], work_id, user_id=_owner(task),
                conversation_id=str(task.get('convId') or ''),
                title=str(task.get('lastUserQuery') or '')[:500], cancel=cancel,
                executor_task_id=str(task['id']) if create else ''),
                start=create, label='workspace binding')
    except Exception:
        # A Stop that retired a blocked binding read is a cancellation.
        _check_workspace_cancelled(task)
        raise
    merged = _bridge.call('lifecycle_and_delivery.workspace_merge_binding_row', {
        'result': result,
        'durable_runtime': (registered.get('origin') or {}).get('_workspaceDelivery') or {},
        'cached_repositories': (task.get('_workspaceDelivery') or {}).get('repositories') or [],
        'restored': bool(restored),
        'local_workspace_path': _local_path(result.get('workspacePath')) if isinstance(result, dict) else '',
        'local_canonical_root': _local_path(result.get('canonicalRoot')) if isinstance(result, dict) else '',
        'expected_workspace': workspace,
        'expected_canonical': actual[1],
    }, sanitize=True)
    if not merged['ok']:
        raise WorkspaceBindingError(merged['error'])
    row = merged['row']
    if restored:
        _announce_restored_checkout(task, row['workspacePath'], restored)
    return row


def _restore_missing_checkout(canonical: str, work_id: str, task: dict) -> dict | None:
    """Rebuild a registered managed checkout that disappeared; integration owns the Git work."""
    from lib.integration_control import restore_task_workspace
    try:
        return restore_task_workspace(canonical, work_id, user_id=_owner(task), task=task,
                                      progress=_admission_progress(task))
    except Exception as error:
        _check_workspace_cancelled(task)
        from lib.llm.llm_errors import AbortedError
        if isinstance(error, AbortedError):
            raise
        raise WorkspaceBindingError(
            f'Registered workspace is missing and could not be restored from Git: {error}'[:1000]
        ) from error


def _announce_restored_checkout(task: dict, workspace: str, restored: dict) -> None:
    """Tell the resumed model that its checkout was rebuilt, and from which commit."""
    prepared = task.get('_workspaceRuntimePrepared')
    if prepared and workspace in prepared:
        prepared.remove(workspace)
    text = _bridge.call('runtime_and_workspace.announce_restored_checkout_text', {
        'workspace': workspace,
        'restored': restored,
    })
    from lib.project_mod.integration_radar import queue_transient_advisory
    queue_transient_advisory(task, f'workspace-restored:{restored["sourceSha"]}', text)


def _persist(task: dict, row: dict) -> None:
    from lib.integration_state_repository import set_workspace_meta
    # executorTaskId names the physical attempt now executing in the checkout;
    # delivery recovery reads its verdict, never the assignment's work id.
    set_workspace_meta(
        user_id=_owner(task), project_root=row['canonicalRoot'],
        task_id=workspace_work_id(task),
        patch={'_workspaceDelivery': row, 'executorTaskId': str(task['id'])}, now=time.time())


def _remember(task: dict, rows: list[dict], *, errors=None) -> dict:
    payload = {'schema': _SCHEMA, 'repositories': rows}
    if errors:
        payload['errors'] = errors[:20]
    task['_workspaceDelivery'] = payload
    return payload


def bind_worker_workspace(task: dict) -> dict | None:
    """Bind every configured local root before tools can observe task config.

    Canonical writable Git roots execute directly unless isolation is selected.
    Existing registration remains the only ownership proof for linked roots.
    Any binding/persistence failure escapes to the worker's terminal error lane.
    Config changes are applied atomically after all roots and origins validate.
    """
    if task.get('_transientRuntime') or not task.get('id'):
        return None
    _check_workspace_cancelled(task)

    from lib.tasks_pkg.coordinator_policy import coordinator_scope
    if coordinator_scope(task):
        # Planning/dispatch needs no checkout or filesystem execution workspace.
        return None
    config = task.get('config') or {}
    from lib.conversation_sync.workspace import provision_workspace
    from lib.observability import measure_task_startup
    identity = {'task_id': task['id'], 'conversation_id': task.get('convId'),
                'turn_id': task.get('_turnId'), 'attempt_id': task.get('_attemptId'),
                'user_id': task.get('_userId')}
    with measure_task_startup('workspace_provision', identity=identity):
        managed = provision_workspace(task)
    configured_scopes = [_local_path(value) for value in [config.get('projectPath'), *(config.get('projectPaths') or [])] if _local_path(value)]
    mappings = []
    rows = {}

    from lib.project_mod.config import build_root_policy, register_root_policy
    original_policy = build_root_policy(config['projectPath'],
        config.get('projectPaths'), config.get('readOnlyPaths')) if config.get('projectPath') else None
    with measure_task_startup('workspace_roots', identity=identity):
        writable_roots = [] if managed else _roots(task)
    if writable_roots:
        # Consult roots are readonly and never reach this check or workspace creation.
        with measure_task_startup('workspace_preflight', identity=identity):
            _refuse_unisolatable_dispatch_root(task)
    stop = _AdmissionStop(task)
    for path in writable_roots:

        _check_workspace_cancelled(task)
        with measure_task_startup('workspace_identity', identity=identity):
            info = _checkout(path, cancel=stop)
        task.setdefault(_ADMITTED_CHECKOUT_ROOTS, {})[path] = info[0] if info else ''
        if info is None:
            continue
        with measure_task_startup('workspace_root_binding', identity=identity):
            row = _binding(path, task, info, create=True, cancel=stop)
        if row is None:
            continue
        previous = rows.get(row['canonicalRoot'])
        if previous and previous['workspacePath'] != row['workspacePath']:
            raise WorkspaceBindingError('Ambiguous workspaces for one task/project')
        row['status'] = 'bound'
        rows[row['canonicalRoot']] = row
        mappings.append((info[0], row['workspacePath'], row['canonicalRoot']))
    if not rows:
        _check_workspace_cancelled(task)
        if original_policy:
            task['_workspaceRootPolicy'] = original_policy
            register_root_policy(str(task['id']), original_policy)
        return None

    with measure_task_startup('workspace_persist', identity=identity):
        for row in rows.values():
            _start_storage(task, lambda row=row: _persist(task, row), start=True, label='workspace persist')
    raw_paths = [
        *(p for p in (config.get('projectPath'),) if isinstance(p, str)),
        *(p for p in (config.get('projectPaths') or ()) if isinstance(p, str)),
        *(p for p in (config.get('readOnlyPaths') or ()) if isinstance(p, str)),
        *((original_policy['primaryPath'], *(st['path'] for st in original_policy['roots'].values()))
          if original_policy else ()),
    ]
    runtime_roots = [
        candidate for row in rows.values()
        for name in sorted(FORBIDDEN_CHECKPOINT_ROOTS)
        if Path(candidate := _local_path(str(Path(row['canonicalRoot']) / name))).is_dir()
        and any(Path(candidate).is_relative_to(scope) for scope in configured_scopes)
    ]
    rewritten = _bridge.call('lifecycle_and_delivery.workspace_rewrite_bound_config', {
        'config': {k: config[k] for k in ('projectPath', 'projectPaths', 'readOnlyPaths',
                                          'canonicalProjectPath', 'canonicalProjectPaths') if k in config},
        'rows': list(rows.values()),
        'mappings': [list(m) for m in mappings],
        'resolved_paths': {p: _local_path(p) for p in raw_paths if isinstance(p, str)},
        'runtime_roots': runtime_roots,
        'original_policy': original_policy,
        'forbidden_roots': sorted(FORBIDDEN_CHECKPOINT_ROOTS),
        'max_evidence': _MAX_EVIDENCE,
    }, sanitize=True)
    updated = {**config, **rewritten['updated_config']}
    _check_workspace_cancelled(task)
    task['config'] = updated
    if original_policy:
        policy = rewritten['policy']
        from lib.project_mod.config import _make_root_state
        for add in rewritten['runtime_additions']:
            policy['roots'][add['label']] = _make_root_state(
                add['path'], access='ro' if _read_only(add['path'], task) else 'rw')
        task['_workspaceRootPolicy'] = policy
        register_root_policy(str(task['id']), policy)
    return _remember(task, list(rows.values()))


_ADMITTED_CHECKOUT_ROOTS = '_admittedCheckoutRoots'


def admitted_checkout_root(task: dict, path: str) -> str | None:
    """The checkout top level worker admission identified for ``path``.

    ``''`` when admission found no checkout there, ``None`` when it did not
    inspect ``path``. Binding reads each writable root's checkout identity once;
    later consumers of the same attempt reuse it instead of asking Git again.
    """
    return (task.get(_ADMITTED_CHECKOUT_ROOTS) or {}).get(_local_path(path))


def execution_repositories(task: dict) -> list:
    """Root delivery owns rows; a delegated child may borrow only their view."""
    return ((task.get('_workspaceDelivery') or {}).get('repositories') or
            (task.get('_workspaceExecution') or {}).get('repositories') or [])


def execution_root_key(task: dict) -> str:
    """Every physical task owns its policy, including deliberate empty roots."""
    return str(task.get('id') or task.get('convId') or '')


def ensure_execution_roots(task: dict) -> dict | None:
    """Rehydrate task-owned labels/access/additions; the LRU is not authority."""
    config = task.get('config') or {}
    if config.get('projectPath') and str(task.get('convId') or ''):
        # A lane command may have changed this conversation's binding since the
        # last tool call. The restore is stat-cheap and only rereads on change.
        from lib.tasks_pkg.workspace_binding import restore_task_binding
        restore_task_binding(task, config)
    policy = task.get('_workspaceRootPolicy')
    if (not execution_repositories(task) and policy is None
            and not (task.get('config') or {}).get('projectPath')):
        # Empty selection is positive authority, not a miss in a shared cache.
        # Never clear another conversation's roots or borrow its prior binding.
        policy = {'primaryPath': '', 'roots': {}}
        task['_workspaceRootPolicy'] = policy
    from lib.project_mod.config import build_root_policy, register_root_policy
    if policy is None:
        config = task.get('config') or {}
        if not config.get('projectPath'):
            raise WorkspaceBindingError('Bound execution view lacks a root policy')
        policy = build_root_policy(config['projectPath'], config.get('projectPaths'),
                                   config.get('readOnlyPaths'))
        task['_workspaceRootPolicy'] = policy
    register_root_policy(execution_root_key(task), policy)
    return policy


def execution_root_snapshot(task: dict) -> list[dict]:
    """Project task-owned root identities and mappings without acquiring state."""
    config = task.get('config') or {}
    policy = task.get('_workspaceRootPolicy')
    if policy is None:
        if not config.get('projectPath'):
            return []
        from lib.project_mod.config import build_root_policy
        policy = build_root_policy(config['projectPath'], config.get('projectPaths'),
                                   config.get('readOnlyPaths'))
    return _bridge.call('runtime_and_workspace.execution_root_snapshot', {
        'policy': policy,
        'repositories': execution_repositories(task),
    })


def route_project_tool_args(task: dict, name: str, arguments: dict) -> dict:
    """Map explicit canonical paths to the task's acknowledged input checkout."""
    rows = execution_repositories(task)
    if not rows:
        binding = task.get('_workspaceBinding') or {}
        if binding.get('canonical') and binding.get('root'):
            rows = [{'canonicalRoot': binding['canonical'],
                     'workspacePath': binding['root']}]
    if not rows:
        return arguments
    config = task.get('config') or {}
    primary = config.get('canonicalProjectPath')
    runtime_roots = config.get('workspaceRuntimeRoots') or []
    raw_paths = []
    if 'path' in arguments:
        raw_paths.append(arguments['path'])
    for key in ('reads', 'edits', 'searches'):
        if isinstance(arguments.get(key), list):
            for item in arguments[key]:
                if isinstance(item, dict) and 'path' in item:
                    raw_paths.append(item['path'])
    if not raw_paths:
        return dict(arguments)
    resolved_paths = {}
    runtime_relative_paths = {}
    namespaced = False
    for value in raw_paths:
        if not isinstance(value, str):
            continue
        value = value[7:] if value.startswith('file://') else value
        if value.startswith(('/', '~')):
            resolved_paths[value] = _local_path(value)
        elif primary and ':' not in value:
            candidate = _local_path(os.path.join(primary, value))
            if any(Path(candidate).is_relative_to(root) for root in runtime_roots):
                runtime_relative_paths[value] = candidate
        elif ':' in value:
            namespaced = True
    roots = {}
    if namespaced:
        policy = ensure_execution_roots(task)
        roots = policy['roots'] if policy is not None else {}
    mapped = iter(_bridge.call('runtime_and_workspace.workspace_route_project_tool_args', {
        'mode': 'paths',
        'values': raw_paths,
        'rows': rows,
        'forbidden_roots': sorted(FORBIDDEN_CHECKPOINT_ROOTS),
        'roots': roots,
        'resolved_paths': resolved_paths,
        'runtime_relative_paths': runtime_relative_paths,
    }))
    result = dict(arguments)
    if 'path' in result:
        result['path'] = next(mapped)
    for key in ('reads', 'edits', 'searches'):
        if isinstance(result.get(key), list):
            result[key] = [dict(item, path=next(mapped)) if
                isinstance(item, dict) and 'path' in item else item for item in result[key]]
    return result


@observe_task_completion('workspace_evidence')
def capture_workspace_evidence(task: dict, project_path: str = '', project_paths=None) -> dict:
    """Capture bounded plain data synchronously; never retain tool transcripts."""
    roots = _roots(task, project_path, project_paths)
    # The presentation list can include timestamp-fallback / continued-turn
    # facts. Exact taskId journal stamps retain diagnostics, not ownership.
    from lib.project_mod.modifications import get_task_modification_paths
    previous = task.get('_workspaceDeliveryEvidence') or {}
    files = [dict(fact) for fact in (previous.get('files') or [])[:_MAX_EVIDENCE]]
    for root in roots:
        if len(files) >= _MAX_EVIDENCE:
            break
        files.extend(get_task_modification_paths(
            root, task.get('id'), conv_id=task.get('convId'),
            limit=_MAX_EVIDENCE - len(files),
            exclude=((fact['path'], fact['rootPath']) for fact in files)))
    evidence = {'roots': roots or previous.get('roots') or [], 'files': files}
    task['_workspaceDeliveryEvidence'] = evidence
    return evidence


def settle_task_workspaces(task: dict, project_path: str = '', project_paths=None,
                           *, evidence: dict | None = None) -> dict | None:
    """Settle selected workspaces only; failed/cancelled never authorize release.

    Integration owns idempotency, terminal intent and restart recovery. Failures
    here become explicit receipt data, not a successful-delivery assertion.
    """
    def settle_workspace(*args, **kwargs):
        from lib.integration_control import settle_task_workspace
        return settle_task_workspace(*args, **kwargs)

    return _settle_task_workspaces(
        task, project_path, project_paths, evidence=evidence,
        settle_workspace=settle_workspace,
        acknowledgement_key='_workspaceDeliveryAcknowledgedOutcome')


def save_worker_workspaces(task: dict, *, capture=None) -> list[dict]:
    """Save the work in progress of every checkout bound to this task, at round settlement.

    Integration saves only checkouts on a local volume, whose durability is Git's,
    and never writes their HEAD or index. A fenced stale executor saves nothing:
    the recovered attempt may already be working in the checkout.
    """
    if task.get('_transientRuntime') or task.get('_workspaceDeliveryOwnershipRejected'):
        return []
    rows = (task.get('_workspaceDelivery') or {}).get('repositories') or []
    if not rows:
        return []
    from lib.integration_control import save_workspace_wip
    saved = []
    for row in rows:
        try:
            commit = save_workspace_wip(row['canonicalRoot'], workspace_work_id(task),
                                        user_id=_owner(task), capture=capture)
        except Exception as error:
            saved.append({'checkout': row.get('workspacePath', ''), 'error': str(error)[:300]})
            continue
        if commit:
            saved.append({'checkout': row['workspacePath'], 'wip': commit})
    return saved


def record_task_workspace_intents(task: dict, project_path: str = '', *,
                                  checkouts: dict | None = None) -> dict | None:
    """Persist boot handoff before work.finish, without capturing old checkouts.

    ``checkouts`` is one recovery pass's memo of resolved checkout identities
    (path -> ``_checkout`` result): boot visits many work items of the same
    project, and each identity costs an ancestor walk and two Git children on
    the project volume. A failed resolution is not remembered.
    """
    def record_intent(*args, **kwargs):
        from lib.integration_control import record_task_workspace_intent
        return record_task_workspace_intent(*args, **kwargs)

    return _settle_task_workspaces(
        task, project_path, settle_workspace=record_intent,
        acknowledgement_key='_workspaceDeliveryIntentAcknowledgedOutcome',
        checkouts=checkouts)


def _settle_task_workspaces(task: dict, project_path: str = '', project_paths=None,
                            *, evidence: dict | None = None,
                            settle_workspace: Callable[..., dict | None],
                            acknowledgement_key: str,
                            checkouts: dict | None = None) -> dict | None:
    """Share registration, outcome, receipt and failure handling across receivers."""
    if (task.get('_transientRuntime') or not task.get('id')
            or task.get('_workspaceDeliveryOwnershipRejected')):
        return None
    if task.get('_workspaceBinding') and not execution_repositories(task):
        # A conversation's lane is landed explicitly with git_land, never by
        # task completion's managed-workspace delivery. Its canonical root is
        # read-only and its lane has no task-workspace registration.
        return None
    outcome = workspace_outcome(task)
    if task.get(acknowledgement_key) == outcome:
        return task.get('_workspaceDelivery')
    # Intent admission needs roots and explicit owner/task registrations.
    # Diagnostics are captured by the round commit owner before tool release;
    # restarting must not reload project journals once per orphaned task.
    if evidence:
        candidate_roots = evidence['roots']
    else:
        candidate_roots = (_roots(task, project_path, project_paths)
                           or (task.get('_workspaceDeliveryEvidence') or {}).get('roots')
                           or [])
    roots = [path for path in candidate_roots if not _read_only(path, task)]
    if not roots:
        return None
    previous = task.get('_workspaceDelivery') or {}
    known = {row['canonicalRoot']: dict(row) for row in previous.get('repositories') or []}
    errors = []
    # Registration, not file writes or successful cwd visits, selects the
    # task's checkout. Shell-created unregistered worktrees remain untouched.
    settled = set()
    for path in roots:
        try:
            if checkouts is None:
                info = _checkout(path)
            elif path in checkouts:
                info = checkouts[path]
            else:
                info = checkouts[path] = _checkout(path)
            if not info or info[1] in settled:
                continue

            settled.add(info[1])  # never retry a rejected path via canonical fallback
            row = _binding(path, task, info)
            if row is None:
                continue
            root = row['canonicalRoot']
            settled.add(root)
            # Retain the identity even if the checkpoint/storage operation fails.
            known[root] = row
            row.update(status='pending', outcome=outcome)
            result = settle_workspace(
                row['canonicalRoot'], workspace_work_id(task), user_id=_owner(task), outcome=outcome,
                executor_task_id=str(task['id']))
            normalized = _bridge.call('runtime_and_workspace.normalize_settlement_receipt', {
                'row': row,
                'result': result,
            })
            row.clear()
            row.update(normalized)
            _persist(task, row)
        except Exception as exc:
            errors.append({'path': path, 'status': 'error', 'detail': str(exc)[:500]})
            logger.warning('[WorkspaceDelivery] task=%s path=%s: %s', task['id'], path, exc)
    if not errors:
        task[acknowledgement_key] = outcome
    if not known and not errors:
        # Supersede an earlier attempt's errors: the acknowledged outcome makes
        # every later retry return this receipt instead of settling again.
        task.pop('_workspaceDelivery', None)
        return None
    return _remember(task, list(known.values()), errors=errors)


def persist_terminal_workspace_intent(task: dict) -> bool:
    """Required completion receiver: false keeps the existing eviction fence.

    Run after executor ownership is acknowledged and before heavy evidence is
    released. Integration records durable terminal intent and returns; the
    integration worker's receiver lanes capture, merge and publish it and retry
    delivery debt, so completion never waits for a merge. Maintenance uses the
    ordinary terminal-persistence lane, rather than creating another queue or store.
    """
    try:
        receipt = settle_task_workspaces(task)
        if receipt and receipt.get('errors'):
            raise WorkspaceBindingError('Workspace terminal intent remains unacknowledged')
    except Exception as exc:
        task['_workspaceDeliveryIntentPending'] = True
        task['_terminalPersistencePending'] = True
        task['_terminalPersistenceRetryReady'] = True
        logger.warning('[WorkspaceDelivery] terminal intent pending task=%s: %s',
                       task.get('id', '?'), exc)
        return False
    task.pop('_workspaceDeliveryIntentPending', None)
    return True


def work_result_summary(task: dict) -> str:
    """Truthful compact addendum; execution completion is not delivery."""
    return _bridge.call('runtime_and_workspace.work_result_summary', {
        'receipt': task.get('_workspaceDelivery') or {},
    })


def canonical_work_path(task: dict, project_path: str) -> str:
    return _bridge.call('runtime_and_workspace.canonical_work_path', {
        'local_path': _local_path(project_path),
        'project_path': project_path,
        'repositories': (task.get('_workspaceDelivery') or {}).get('repositories') or [],
    })


def checkpoint_roots_without_workspaces(paths: list[str], receipt: dict | None) -> list[str]:
    """Route confirmed working-tree delivery to the existing opt-in checkpoint."""
    if not receipt:
        return paths
    if receipt.get('errors') or receipt.get('status') == 'error':
        return []
    rows = receipt.get('repositories') or []
    bindings = {root: row['canonicalRoot'] for row in rows
                for root in (row['canonicalRoot'], row['workspacePath'])}
    paths_info = []
    for path in paths:
        local = _local_path(path)
        fallback = None
        if local not in bindings:
            info = _checkout(local)
            fallback = info[1] if info else None
        paths_info.append({'path': path, 'local': local, 'checkoutCanonical': fallback})
    return _bridge.call('runtime_and_workspace.checkpoint_roots_without_workspaces_filter', {
        'paths_info': paths_info,
        'receipt': receipt,
    })


def workspace_target_refusal(task: dict, path: str) -> str:
    """A symlink/cwd receipt cannot authorize a canonical or peer write."""
    rows = execution_repositories(task)
    if not rows and not task.get('_workspaceBinding'):
        return ''
    from lib.project_mod.config import readonly_in_roots, _scoped_root_policy
    view = _scoped_root_policy(execution_root_key(task))
    roots = view[2] if view is not None else ensure_execution_roots(task)['roots']
    resolved = _local_path(path)
    if readonly_in_roots(resolved, roots.values()):
        return 'workspace-isolation: target is a READ-ONLY root; no write was performed'
    if not rows:
        return ''
    runtime_roots = (task.get('config') or {}).get('workspaceRuntimeRoots') or []
    if any(Path(resolved).is_relative_to(root) for root in runtime_roots):
        return ''
    info = _checkout(resolved)
    return str(_bridge.call('lifecycle_and_delivery.workspace_target_refusal_check', {
        'resolved': resolved, 'runtime_roots': runtime_roots,
        'checkout_info': list(info) if info else None, 'rows': rows,
    }, sanitize=True))


def command_workspace_refusal(task: dict, command: str, cwd: str) -> str:
    """Refuse observable shell writes outside this task's owned checkout.

    Git that is not proven read-only is judged where it works, as the Git
    target resolver (``git_command_scopes``) resolves it for every judge:
    through cd and its options, pushd, subshells, literal loops, ``env -C``,
    ``git -C``/``--git-dir``/``--work-tree`` and ``GIT_DIR``. A target the
    shell chooses only when the command runs is refused there. Other writes
    are judged by their literal targets after literal cd/pushd and after
    substituting the shell variables this command binds to plain literal
    values (``D=/path; touch "$D/x"``, chained and exported ones included);
    a shell's ``-c`` program is judged as a command where it starts.

    This is a static admission check on command text, not a shell/interpreter
    sandbox and not a filesystem boundary: every process still runs with the
    server user's full write access. A target computed at run time (command
    substitution, ``read``, a variable the command does not bind), a directory
    changed by anything other than the shell's own ``cd``/``pushd`` (for
    example ``env -C`` for a non-Git command), and a program that writes by
    itself (a Python script, a script file, an opaque build tool) are not
    seen. A real write boundary requires an operating-system mechanism (a
    read-only bind mount or Landlock rule over canonical and peer checkouts,
    or a separate runner UID with ACLs); this guard does not provide one.
    """
    rows = execution_repositories(task)
    if not rows and not task.get('_workspaceBinding'):
        return ''
    from lib.project_mod.command_analysis import (
        _command_checkout_mutation, command_segment_literal_targets, _split_pipeline,
        _shell_words, _shell_bindings_after, _substitute_shell_bindings,
        git_command_words, unwrap_process_wrappers, _ENV_ASSIGNMENT_GUARD_RE,
        peeled_command,
    )
    from lib.project_mod.command_heredoc import shell_input_source
    from lib.project_mod.git_command_scope import git_command_scopes, shell_cwd_change
    def forbidden(path):
        return bool(workspace_target_refusal(task, path))
    def refusal(path):
        return str(_bridge.call('runtime_and_workspace.workspace_fold_command_refusal', {
            'mode': 'refusal',
            'local_path': _local_path(path),
        }))
    def judge(source, start, inherited=None):
        for scope in git_command_scopes(source, start, environment=os.environ, strict=False):
            if scope.classification == 'readonly':
                continue
            if scope.target_unresolved:
                raise WorkspaceBindingError(
                    'the shell chooses where Git works only when the command runs; '
                    'name the directory literally')
            refused = next((path for path in (*scope.paths, *scope.execution_cwds)
                            if forbidden(path)), None)
            if refused is not None:
                return refusal(refused)
        active = _local_path(start)
        bindings = dict(inherited or {})
        for segment in _split_pipeline(source):
            resolved = _substitute_shell_bindings(segment, bindings)
            bindings = _shell_bindings_after(segment, bindings)
            words = [word.text for word in _shell_words(resolved)]
            change = shell_cwd_change(peeled_command(resolved))
            if change is not None:
                target = change.target
                if target is None and words[:1] == ['cd'] and len(words) == 2:
                    target = os.path.expanduser(words[1])  # `cd ~/x`, a literal home path
                if target is not None:
                    active = _local_path(os.path.join(active, target))
                continue
            while words and _ENV_ASSIGNMENT_GUARD_RE.match(words[0]):
                words = words[1:]
            words = git_command_words(words) or unwrap_process_wrappers(words)
            if not words:
                continue
            script = shell_input_source(words)
            if script is not None and script[0] == 'command' and script[1]:
                nested = judge(script[1], active, bindings)
                if nested:
                    return nested
            if (os.path.basename(words[0]) != 'git'
                    and _command_checkout_mutation(resolved, active) and forbidden(active)):
                return refusal(active)
            # Snapshot completeness is not admission evidence: opaque builds can
            # still redirect into a known foreign checkout. Preserve source-aware
            # literal targets (including quoted dollar signs) and expansion parents.
            for target in command_segment_literal_targets(resolved):
                path = os.path.join(active, os.path.expanduser(target))
                if forbidden(path):
                    return refusal(path)
        return ''
    try:
        return judge(command or '', cwd)
    except WorkspaceBindingError as error:
        # An unidentifiable target is refused before the command starts: a
        # known no-effect refusal, never an unknown effect.
        return str(_bridge.call('runtime_and_workspace.workspace_fold_command_refusal', {
            'mode': 'binding_error',
            'error': str(error),
        }))


def rebind_project_tool_arguments(task: dict, arguments: dict) -> dict:
    """Use the acknowledged execution view and its frozen namespace authority."""
    ensure_execution_roots(task)
    return route_project_tool_args(task, '', arguments)


def _prepare_repository_runtime(task: dict, row: dict, inherited: bool, prior_setup: bool) -> bool:
    """Distinguish refused lease entry from failures after setup may write."""
    from contextlib import ExitStack
    from lib.project_mod.workspace_lease import (
        WorkspaceBusyError, WorkspaceLeaseCancelled, workspace_runtime_setup_lease,
    )
    from lib.project_mod.tool_admission import Cancellation, admission_timeout, cancellation
    from lib.project_mod.run_command import CommandAdmissionCancelled, CommandAdmissionRefusal
    from lib.project_mod.workspace_runtime import prepare_workspace_runtime
    from lib.project_mod.abs_path_guard import task_is_remote

    with ExitStack() as stack:
        try:
            stack.enter_context(workspace_runtime_setup_lease(
                row['workspacePath'], timeout=admission_timeout(),
                cancel_event=cancellation() or Cancellation(task)))
        except WorkspaceLeaseCancelled as error:
            if prior_setup:
                from lib.tasks_pkg.tool_runtime import ToolCancelled
                raise ToolCancelled('Workspace dependency preparation cancelled after earlier setup') from error
            raise CommandAdmissionCancelled(
                'Workspace dependency admission cancelled. Command was not started.') from error
        except WorkspaceBusyError as error:
            if prior_setup:
                raise
            raise CommandAdmissionRefusal(
                f'Error [workspace-busy]: {error}. Command was not started; '
                'retry after the conflicting lease finishes.') from error
        # Do not catch preparation/persistence failures as admission refusals:
        # dependency files may already exist when those operations fail.
        if row.get('runtimePrepared'):
            return False
        paths = prepare_workspace_runtime(row['canonicalRoot'], row['workspacePath'],
                                          restricted=task_is_remote(task))
        task.setdefault('_workspaceRuntimePrepared', []).append(row['workspacePath'])
        if paths and not inherited:
            row['runtimePaths'] = paths
            row['runtimePrepared'] = True
            _persist(task, row)
        return True


def prepare_worker_command_runtime(task: dict, command: str = '') -> None:
    """Load ignored dependencies without excluding unrelated source file edits."""
    from lib.project_mod.command_analysis import command_requires_workspace_runtime
    if not command_requires_workspace_runtime(command):
        return
    owned_rows = (task.get('_workspaceDelivery') or {}).get('repositories') or []
    rows = execution_repositories(task)
    config = task.get('config') or {}
    is_child = False
    source = selected = None
    if not rows:
        from lib.tasks_pkg.invocation import is_child_invocation
        is_child = is_child_invocation(task)
        if is_child and config.get('canonicalProjectPath'):
            source = _checkout(config['canonicalProjectPath'])
            selected = _checkout(config.get('projectPath') or '')
    plan = _bridge.call('runtime_and_workspace.workspace_filter_worker_runtime_rows', {
        'owned_rows': owned_rows,
        'execution_rows': rows,
        'is_child': is_child,
        'source_checkout': list(source) if source else None,
        'selected_checkout': list(selected) if selected else None,
        'prepared_paths': task.get('_workspaceRuntimePrepared') or [],
    })
    inherited = bool(plan['inherited'])
    prior_setup = False
    for row in plan['rows']:
        prior_setup = _prepare_repository_runtime(task, row, inherited, prior_setup) or prior_setup



def record_worker_verification(task: dict, arguments: dict, project_path: str, metadata: dict) -> None:
    """Keep one bounded, successful declared verifier per owned worktree."""
    parsed = _bridge.call('runtime_and_workspace.parse_verifier_command', {
        'command': arguments.get('command') or '',
        'cwd': arguments.get('working_dir') or project_path,
        'metadata': metadata if isinstance(metadata, dict) else {},
    })
    if not parsed:
        return
    rows = (task.get('_workspaceDelivery') or {}).get('repositories') or []
    if not rows:
        return
    resolved_cwd = _local_path(os.path.join(project_path, parsed['cwd']))
    matched = _bridge.call('runtime_and_workspace.build_worker_verification_entry', {
        'argv': parsed['argv'],
        'resolved_cwd': resolved_cwd,
        'repositories': rows,
        'task_id': str(task['id']),
        'owner_user_id': _owner(task),
    })
    if not matched or matched.get('unchanged'):
        return
    row = rows[matched['index']]
    row['verification'] = matched['verification']
    _persist(task, row)
