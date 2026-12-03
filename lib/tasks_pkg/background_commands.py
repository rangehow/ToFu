"""Process-local control registry for explicit background commands.

Conversation completions use the existing durable queue + inbox handoff lane.
An idle conversation gets one collective wake only after every command for it
on this host has published its durable result: the registry answers for this
process, durable records for commands another server process owns. The
receiving conversation is fixed at launch by
``lib.tasks_pkg.conversation_delivery``: a child invocation runs under its
parent's conversation id, but its commands publish nowhere.
Headless and child commands retain queryable results until completed-history
eviction or process exit; running entries are never evicted. Controls are
scoped to their owner. A root task without a saved conversation reads its own
finished commands at its next round boundary (``take_run_completions``): the
registry entry is that lane's authority, each result is presented once, and
one the launching task already read with ``poll`` is not presented again.
A failed publication stays ``failed`` and retries with backoff. It settles as
``undeliverable`` (one WARNING, no restart record) only once the authority
confirms its owner conversation absent and no live flow can still create it
(docs/STORAGE_OPERATIONS.md).

Durability (POSIX): every background command also writes a record directory
under ``data/background_commands/<command_id>/`` — its output streams to
files (never a pipe that dies with the server) and a wrapper writes an
exit-code sentinel. After a restart the sweep below delivers finished
results, reattaches to still-running processes (queryable via ``poll``,
stoppable via ``kill``), and reports processes that died with the server.
The model never learns about the restart unless the command actually died.

Credential redaction survives the restart without persisting a secret: the
record keeps each selected vault entry's name and opaque write revision, and a
result rebuilt without the launching worker's in-memory values re-resolves
them only while every revision holds. Otherwise the retained output is
withheld behind a typed notice (docs/contracts/TOOL_EXECUTION_POLICY.md).
"""
from __future__ import annotations

import contextvars
import os
import shutil
import threading
import time
import uuid
from typing import Any, NamedTuple

from lib.json_store import locked_path, read_json, write_json_atomic
from lib.log import get_logger
from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tools.resource_policy import tool_result_cache_capacity

logger = get_logger(__name__)
# Mirrors the await_agents hard cap so both wait primitives share one contract.
WAIT_BACKGROUND_COMMAND_MAX_S = 60.0
REATTACH_POLL_S = 2.0
REATTACH_MAX_S = 24 * 3600.0
_registry: dict[str, dict[str, Any]] = {}
_lock = threading.Lock()
_recovery_in_progress = False
_recovery_scan_failed = False
_recovery_incomplete_conversations: set[tuple[int, str]] = set()
# Delivery statuses after which nothing further is published for a result.
_SETTLED_DELIVERY = frozenset({'queued', 'not_applicable', 'undeliverable'})
# A launching flow may create its conversation after its task returns (Feishu
# persists the exchange afterwards). Fixed deadline, never hardware-derived.
OWNER_CREATION_GRACE_S = 600.0


def _registry_row(command_id: str, entry: dict, *,
                  output: bool = False) -> dict[str, Any]:
    """One plain registry row for the Rust planner; task objects never cross.

    ``output`` includes the command text and retained result. Queries that only
    decide ownership/status omit them so a completion check never serializes a
    large sibling result.
    """
    state = entry['state']
    task = entry.get('task') or {}
    selected = {
        'started_at': state.get('started_at'),
        'finished_at': state.get('finished_at'),
        'delivery_status': state.get('delivery_status'),
        'run_result_seen': state.get('run_result_seen'),
        'delivery_retry_at': state.get('delivery_retry_at'),
        'delivery_inflight': state.get('delivery_inflight'),
    }
    if output:
        selected['command'] = state.get('command')
        selected['result'] = state.get('result')
        selected['error'] = state.get('error')
    return {
        'command_id': command_id,
        'user_id': entry.get('user_id'),
        'conv_id': entry.get('conv_id'),
        'origin_conv_id': entry.get('origin_conv_id'),
        'launch_task_id': entry.get('launch_task_id', ''),
        'task_object_id': (str(task.get('id') or '')
                           if isinstance(task, dict) else ''),
        'done': entry['done'].is_set(),
        'state': selected,
    }


def _registry_rows(*, output: bool = False) -> list[dict[str, Any]]:
    """Plain registry snapshot for the Rust registry planner (call with ``_lock``)."""
    return [_registry_row(command_id, entry, output=output)
            for command_id, entry in _registry.items()]


def _plan_registry(query: str, **payload: Any) -> Any:
    """One pure registry query; the Rust owner decides selection and ordering."""
    return _bridge.call('runtime_and_workspace.bg_query_registry_snapshot',
                        {'query': query, **payload})



def freeze_completion_envelope(*, command_id: str, conv_id: str, user_id: int,
                               message: dict, config: dict) -> dict[str, Any]:
    """Freeze the complete request before enqueue, across maintenance/restart.

    The existing command registry owns memory lifetime; its existing POSIX
    record directory owns restart lifetime. The envelope is committed before
    queue publication, so a lost ACK can only replay identical bytes.
    """
    import os
    import tempfile
    from lib.message_queue import freeze_queue_payload
    from lib.storage.protocol import MAX_FRAME_BYTES

    proposed = {'message': freeze_queue_payload(message),
                'config': freeze_queue_payload(config)}
    with _lock:
        entry = _registry.get(command_id)
        encoded = entry.get('completion_envelope') if entry is not None else None
        record_dir = os.path.join(_records_root(), command_id)
        persistent = (_posix_durable() and os.path.basename(command_id) == command_id
                      and os.path.isdir(record_dir))
        path = os.path.join(record_dir, 'delivery.json')
        if encoded is None and persistent:
            try:
                with open(path, encoding='utf-8') as stream:
                    encoded = stream.read(MAX_FRAME_BYTES + 1)
            except FileNotFoundError:
                pass  # No publication attempt has frozen this record yet.
        planned = _bridge.call('runtime_and_workspace.bg_freeze_completion_envelope', {
            'command_id': command_id,
            'conv_id': conv_id,
            'user_id': user_id,
            'message': proposed['message'],
            'config': proposed['config'],
            'existing_encoded': encoded,
            'has_entry': entry is not None,
            'entry_conv_id': None if entry is None else entry.get('conv_id'),
            'entry_user_id': None if entry is None else entry.get('user_id'),
            'max_frame_bytes': MAX_FRAME_BYTES,
        })
        encoded = planned['encoded']
        if planned['needs_persist'] and persistent:
            temporary = None
            try:
                with tempfile.NamedTemporaryFile(mode='w', encoding='utf-8',
                        dir=record_dir, prefix='.delivery-', delete=False) as stream:
                    temporary = stream.name
                    stream.write(encoded)
                    stream.flush()
                    os.fsync(stream.fileno())
                os.replace(temporary, path)
                temporary = None
                directory_fd = os.open(record_dir, os.O_RDONLY)
                try:
                    os.fsync(directory_fd)
                finally:
                    os.close(directory_fd)
            finally:
                if temporary is not None:
                    os.unlink(temporary)
        if entry is not None:
            entry['completion_envelope'] = encoded
        return planned['frozen']


def release_completion_envelope(*, command_id: str, conv_id: str, user_id: int) -> None:
    """Release frozen retry bytes only after queue acknowledgement, owner-fenced."""
    with _lock:
        entry = _registry.get(command_id)
        if (entry is not None and entry.get('conv_id') == conv_id
                and entry.get('user_id') == user_id):
            entry.pop('completion_envelope', None)


def conversation_results_complete(*, conv_id: str, user_id: int) -> bool:
    """True when every known command for this owner/conversation has settled.

    Settled means published, or confirmed undeliverable: an absent owner can
    never publish, so it must not hold a restored conversation's wake hostage.

    A finished process is still pending until its durable receipt commits.
    Startup scans all records before allowing a completion wake, so a result
    encountered early in that scan cannot race a still-running sibling.

    The registry holds only this process's commands, while the API host and
    the resident execution host each launch their own. A durable record lives
    from launch until settlement, so one this registry does not own is another
    process's unsettled command.
    """
    with _lock:
        if (_recovery_in_progress or _recovery_scan_failed
                or (user_id, conv_id) in _recovery_incomplete_conversations):
            return False
        entries = _registry_rows()
        owned = frozenset(_registry)
        complete = bool(_plan_registry(
            'conversation_results_complete', entries=entries, conv_id=conv_id,
            user_id=user_id, recovery_blocked=False))
    return complete and not _unowned_record_holds(
        conv_id=conv_id, user_id=user_id, owned=owned)


def _unowned_record_holds(*, conv_id: str, user_id: int, owned: frozenset[str]) -> bool:
    """Whether a record no entry here owns still holds this conversation's command."""
    if not _posix_durable():
        return False
    root = _records_root()
    try:
        names = os.listdir(root)
    except FileNotFoundError:
        return False
    for name in names:
        if name in owned:
            continue
        record = _read_record(os.path.join(root, name))
        # A directory without published metadata names no owner yet; the
        # recovery sweep owns reporting an unreadable record.
        if record is None or record.get('conv_id') != conv_id:
            continue
        try:
            if int(record.get('user_id')) == int(user_id):
                return True
        except (TypeError, ValueError):
            continue
    return False


def conversation_has_known_commands(*, conv_id: str, user_id: int) -> bool:
    with _lock:
        return bool(_plan_registry(
            'conversation_has_known_commands', entries=_registry_rows(),
            conv_id=conv_id, user_id=user_id,
            in_incomplete=(user_id, conv_id) in _recovery_incomplete_conversations))


def task_has_running_commands(*, task_id: str, user_id: int) -> bool:
    """Fence workspace capture/reclamation until its supervised children exit."""
    with _lock:
        return bool(_plan_registry(
            'task_has_running_commands', entries=_registry_rows(),
            task_id=task_id, user_id=user_id,
            recovery_blocked=bool(_recovery_in_progress or _recovery_scan_failed)))


def recovery_needs_retry() -> bool:
    with _lock:
        return _recovery_scan_failed or bool(_recovery_incomplete_conversations)


def wake_completed_background_batch(conv_id: str, user_id: int | None) -> None:
    if not conv_id or user_id is None:
        return
    try:
        from lib.message_queue import dispatch_completed_background_batch
        dispatch_completed_background_batch(conv_id, user_id=int(user_id))
    except Exception as exc:
        logger.warning('[BackgroundCommand] batch wake deferred conv=%s: %s',
                       conv_id, exc)


class BackgroundCommandTask(dict):
    """Only execution identity/policy crosses the detached lifetime boundary.

    Parent Stop and PID/interrupt state must not leak into an explicitly
    independent command. Neither transcript nor tool-round objects are retained.
    """

    def __init__(self, parent: dict[str, Any]):
        super().__init__({key: parent[key] for key in (
            'id', 'convId', '_userId', '_unattended', '_via_agent_run',
            '_compat_openai', '_compat_anthropic', '_api_key_id',
        ) if key in parent})
        self['_background_isolated'] = True
        self['_background_detached'] = True
        self['aborted'] = False

        from copy import deepcopy
        from lib.tasks_pkg.workspace_delivery import (
            execution_repositories, ensure_execution_roots)
        repositories = execution_repositories(parent)
        if repositories:
            self['_workspaceExecution'] = {'repositories': deepcopy(repositories)}
        parent_policy = ensure_execution_roots(parent)
        if parent_policy is not None:
            self['_workspaceRootPolicy'] = deepcopy(parent_policy)
            config = parent.get('config') or {}
            self['config'] = {key: deepcopy(config[key]) for key in (
                'projectPath', 'projectPaths', 'readOnlyPaths', 'canonicalProjectPath')
                if key in config}

def background_command_result(command: str, command_id: str, *,
                              task: dict[str, Any]) -> str:
    from lib.tools.background_guidance import background_command_guidance

    from lib.tasks_pkg.conversation_delivery import (
        completion_delivery, has_no_saved_conversation, storage_free_runtime)

    guidance = background_command_guidance(
        authority_catalog=task.get('_executable_tool_catalog'),
        delivery=completion_delivery(task),
        outlives_run=storage_free_runtime(task),
        ends_with_response=has_no_saved_conversation(task),
    )
    return str(_bridge.call('runtime_and_workspace.bg_build_result_envelope', {
        'mode': 'moved',
        'command': command,
        'command_id': command_id,
        'guidance': guidance,
    }))


def start_background_command(*, task: dict[str, Any], command: str,
                             execute: Any, config: dict | None = None,
                             credentials: Any = None, tool_call_id: str = '',
                             cwd: str = '') -> str:
    """Register controls before starting exactly one detached worker.

    ``execute`` is called as ``execute(bg_task, exec_ctx)`` where exec_ctx
    carries ``command_id``, ``wrapped_command`` (POSIX durable wrapper, or
    None on platforms without it), ``note_spawn(pid, pgid)``, and
    ``build_result(aborted=..., runner_result=...)``, where ``runner_result``
    is the runner's own result for the wrapper. Callers must supply an execution closure
    that does not retain foreground presentation/task objects. A failed
    thread start releases its registry entry and durable record.
    ``credentials`` are the vault entry names the command requests; the
    record keeps their names and revisions, never their values.
    ``tool_call_id`` and ``cwd`` name the launch in its ``started`` log line,
    which carries the command's identity, never its text (docs/LOGGING.md).
    """
    from lib.tasks_pkg.conversation_delivery import completion_conversation_id
    from lib.tasks_pkg.handlers._background_command import _delivery_config

    command_id = f'bg_{uuid.uuid4().hex[:12]}'
    bg_task = BackgroundCommandTask(task)
    # Decided once, at launch: a child invocation's convId names its parent's
    # conversation, which must never receive or be woken by this result.
    delivery_task = {'convId': completion_conversation_id(task),
                     '_userId': bg_task.get('_userId')}
    delivery_config = _delivery_config(config)
    done = threading.Event()
    started_at = time.time()
    if _posix_durable():
        from lib.message_queue import freeze_queue_payload
        frozen_config = freeze_queue_payload(delivery_config)
        revisions = _credential_revisions(command_id, credentials)
    else:
        frozen_config = {}
        revisions = None
    initialized = _bridge.call('runtime_and_workspace.bg_init_command_record', {
        'mode': 'start',
        'command_id': command_id,
        'command': command,
        'task_id': str(task.get('id') or ''),
        'conv_id': delivery_task['convId'],
        'origin_conv_id': str(task.get('convId') or ''),
        'user_id': task.get('_userId'),
        'started_at': started_at,
        'delivery_config': frozen_config,
        'credentials': revisions,
    })
    state: dict[str, Any] = initialized['state']
    paths, record = _create_record(command_id, initialized.get('record'))

    def _note_spawn(pid: Any, pgid: Any) -> None:
        if record is None or not pid:
            return
        try:
            record.update({
                'pid': int(pid),
                'pgid': int(pgid) if pgid else None,
                'pid_starttime': _pid_starttime(int(pid)),
            })
            _write_record(paths, record)
        except (OSError, TypeError, ValueError) as exc:
            logger.debug('[BackgroundCommand:%s] spawn note failed: %s',
                         command_id, exc)

    exec_ctx = {
        'command_id': command_id,
        'wrapped_command': (_wrap_for_record(command, paths)
                            if paths is not None else None),
        'note_spawn': _note_spawn,
        'build_result': (lambda aborted=False, runner_result='':
                         _result_from_record(record, paths, aborted=aborted,
                                             runner_result=runner_result,
                                             redaction=_injected_redaction(record))),
    }
    # The execution context carries command restrictions/credentials. It is
    # owned only by the worker, not retained in the completed registry entry.
    copied_context = contextvars.copy_context()
    entry = {'done': done, 'state': state, 'task': bg_task,
             'launch_task_id': str(task.get('id') or ''),
             'user_id': task.get('_userId'), 'conv_id': delivery_task['convId'],
             'origin_conv_id': str(task.get('convId') or '')}

    def _worker() -> None:
        error = None
        try:
            result = execute(bg_task, exec_ctx)
        except BaseException as exc:
            logger.debug('background command worker failed: %s',
                         type(exc).__name__)
            failure = _bridge.call('runtime_and_workspace.bg_build_result_envelope', {
                'mode': 'worker_error',
                'command': command,
                'error_type': type(exc).__name__,
                'error_msg': str(exc),
            })
            error, result = failure['error'], failure['result']
        # Publish a complete result atomically before attempting delivery. No
        # exception/traceback (and thus parent frames) lives in the registry.
        with _lock:
            state.update(result=str(result or ''), error=error, finished=True,
                         finished_at=time.time())
            entry['task'] = None
            done.set()
        if delivery_task.get('convId') and delivery_task.get('_userId'):
            status = deliver_completion(
                task=delivery_task, config=delivery_config,
                command_id=command_id, command=command, result=state['result'])
            with _lock:
                state['delivery_status'] = status
        else:
            _note_unpublished(command_id, entry['launch_task_id'])
        # The durable record survives ONLY an unsettled result; a delivered,
        # undeliverable or headless (nowhere to deliver) result is settled.
        if paths is not None and state['delivery_status'] in _SETTLED_DELIVERY:
            _remove_record_dir(paths['dir'])
        if state['delivery_status'] == 'queued':
            wake_completed_background_batch(delivery_task['convId'], delivery_task['_userId'])
        with _lock:
            _prune_finished()
        logger.info('[BackgroundCommand:%s] finished', command_id)

    with _lock:
        _registry[command_id] = entry
    try:
        worker = threading.Thread(
            target=lambda: copied_context.run(_worker),
            name=f'bg-cmd-{command_id[3:]}', daemon=True)
        worker.start()
    except BaseException:
        with _lock:
            _registry.pop(command_id, None)
        if paths is not None:
            _remove_record_dir(paths['dir'])
        raise
    from lib.project_mod.command_log import command_log_fields
    logger.info('[BackgroundCommand:%s] started %s', command_id,
                command_log_fields(command, cwd=cwd, task=task, tool_call_id=tool_call_id))
    return command_id


def register_handed_off_command(*, command_id: str, task: dict[str, Any],
                                command: str, done: threading.Event) -> bool:
    """Adopt a live foreground subprocess before its tool call settles.

    The foreground worker still owns its pipes. This process-local control
    record makes poll and kill work while it drains; unlike an explicitly
    backgrounded command, its already-running shell has no restart record.
    """
    from lib.tasks_pkg.conversation_delivery import completion_conversation_id
    conv_id = completion_conversation_id(task)
    spawned_at = getattr(task, 'spawned_at', None)
    elapsed = max(0.0, time.monotonic() - spawned_at) if spawned_at else 0.0
    initialized = _bridge.call('runtime_and_workspace.bg_init_command_record', {
        'mode': 'handoff',
        'command_id': command_id,
        'command': command,
        'task_id': str(task.get('id') or ''),
        'conv_id': conv_id,
        'origin_conv_id': str(task.get('convId') or ''),
        'user_id': task.get('_userId'),
        'started_at': time.time() - elapsed,
    })
    with _lock:
        _registry[command_id] = {
            'done': done,
            'task': task,
            'launch_task_id': str(task.get('id') or ''),
            'user_id': task.get('_userId'),
            'conv_id': conv_id,
            'origin_conv_id': str(task.get('convId') or ''),
            'state': initialized['state'],
        }
    return True


def unregister_handed_off_command(*, command_id: str, task: dict[str, Any]) -> None:
    """Release an uncommitted handoff if Stop wins before detachment."""
    with _lock:
        entry = _registry.get(command_id)
        if entry is not None and entry['task'] is task and not entry['done'].is_set():
            del _registry[command_id]


def finish_handed_off_command(*, command_id: str, result: str,
                              error: str | None) -> None:
    with _lock:
        entry = _registry[command_id]
        entry['state'].update(result=result, error=error, finished=True,
                              finished_at=time.time())
        entry['task'] = None
        entry['done'].set()


def set_handed_off_delivery(command_id: str, status: str) -> None:
    with _lock:
        entry = _registry.get(command_id)
        if entry is not None:
            entry['state']['delivery_status'] = status
            _prune_finished()


def settle_unpublished_handoff(command_id: str) -> None:
    """Close a finished handoff that no conversation receives; its run reads it."""
    with _lock:
        entry = _registry.get(command_id)
        launch_task_id = '' if entry is None else entry.get('launch_task_id') or ''
        _prune_finished()
    _note_unpublished(command_id, launch_task_id)


def take_run_completions(*, task_id: str, user_id: Any) -> list[dict[str, Any]]:
    """Inbox items for this run's finished commands that no conversation receives.

    The launching root task calls this at its round boundary: each result is
    returned once and never after ``poll`` showed it to that task. A result
    finishing after the run returned stays readable with ``poll`` only.
    """
    from lib.tasks_pkg.handlers._background_command import run_completion_item
    with _lock:
        plan = _plan_registry('run_completions', entries=_registry_rows(output=True),
                              task_id=task_id, user_id=user_id)
        items = plan['items']
        for item in items:
            entry = _registry.get(item['command_id'])
            if entry is not None:
                entry['state']['run_result_seen'] = True
    return [run_completion_item(item['command_id'], item['command'], item['result'])
            for item in items]


def has_run_completions(*, task_id: str, user_id: Any,
                        excluding: frozenset[str] = frozenset()) -> bool:
    """Whether ``take_run_completions`` would return an item now (no consumption)."""
    with _lock:
        return bool(_plan_registry(
            'run_completions', entries=_registry_rows(), task_id=task_id,
            user_id=user_id, excluding=sorted(excluding))['has_any'])


def note_run_result_seen(command_id: str, *, task_id: str) -> None:
    """The launching task read this finished result with ``poll``; skip its injection."""
    with _lock:
        entry = _registry.get(command_id)
        if entry is None:
            return
        if _plan_registry('note_run_result_seen',
                          entry=_registry_row(command_id, entry), task_id=task_id):
            entry['state']['run_result_seen'] = True


def _prune_finished() -> None:
    """Bound only replayable completed history, with _lock held."""
    for cid in _plan_registry('prune_finished_ids', entries=_registry_rows(),
                              capacity=tool_result_cache_capacity()):
        _registry.pop(cid, None)


def _snapshot(command_id: str, entry: dict) -> dict[str, Any]:
    return _plan_registry('command_snapshot',
                          entry=_registry_row(command_id, entry, output=True),
                          now=time.time())


def check_background_command(command_id: str, *, user_id: Any = None,
                             wait_s: float = 0, task_id: str | None = None) -> dict | None:
    """Snapshot a command; with ``wait_s`` block until completion or the cap.

    An optional task_id restricts provenance to the original launching task,
    whose small identity survives release of the completed task object.
    Waiting is idempotent: a completed result can be re-read any number of
    times, so a caller whose wait hit the cap simply calls again.
    """
    try:
        requested = max(0.0, float(wait_s or 0))
    except (TypeError, ValueError):
        requested = 0.0
    deadline = time.monotonic() + min(requested, WAIT_BACKGROUND_COMMAND_MAX_S)
    while True:
        with _lock:
            entry = _registry.get(command_id)
            if entry is None or not _plan_registry(
                    'entry_control_match', entry=_registry_row(command_id, entry),
                    user_id=user_id, task_id=task_id):
                return None
            snapshot = _snapshot(command_id, entry)
            done = entry['done']
            remaining = deadline - time.monotonic()
        if snapshot['status'] == 'completed' or remaining <= 0:
            return snapshot
        done.wait(timeout=remaining)


def kill_background_command(command_id: str, *, user_id: Any = None, task_id: str | None = None) -> bool:
    """Signal only this owner's live command; never inherit or kill parent PID."""
    with _lock:
        entry = _registry.get(command_id)
        if (entry is None or entry['done'].is_set()
                or not _plan_registry(
                    'entry_control_match', entry=_registry_row(command_id, entry),
                    user_id=user_id, task_id=task_id)):
            return False
        entry['task']['aborted'] = True
    return True


def list_background_commands(*, user_id: Any = None,
                             task_id: str | None = None) -> list[dict[str, Any]]:
    """The owner's commands; an optional task_id keeps only that task's launches."""
    from lib.background_command_projection import bounded_completion_preview
    with _lock:
        result = _plan_registry(
            'list_commands', entries=_registry_rows(output=True), user_id=user_id,
            task_id=task_id, now=time.time())
    # The activity popover expands a running row to this text; sharing the
    # completion card's bound keeps both views of one command identical.
    for item in result:
        item['command'] = bounded_completion_preview({'command': item['command']})['command']
    return result


def task_effect_snapshot(*, task_id: str, user_id: Any) -> dict:
    """Observe this task's registered commands and registry recovery under one lock.

    Empty commands do not prove absence of effects when recovery is incomplete.
    Results, credentials and task objects never enter this control snapshot.
    """
    if not isinstance(task_id,str) or not task_id:
        raise ValueError('background effect snapshot requires a task identity')
    with _lock:
        return _plan_registry(
            'task_effect_snapshot', entries=_registry_rows(), task_id=task_id,
            user_id=user_id,
            recovery_pending=bool(_recovery_in_progress or _recovery_scan_failed))


def deliver_completion(*, task: dict[str, Any], config: dict | None,
                       command_id: str, command: str, result: str) -> str:
    """Publish one finished command's completion and return its delivery status.

    ``queued``: the durable receipt committed. ``failed``: retryable, because
    storage was unavailable, an ACK was lost, the owner read could not answer,
    or the absent owner may still be created. ``undeliverable``: the owner is
    confirmed absent and no live flow can create it; settled here exactly once.
    """
    from lib.background_command_delivery import CompletionOwnerAbsent
    from lib.tasks_pkg.handlers._background_command import _queue_completion
    try:
        published = _queue_completion(
            task=task, config=config, command_id=command_id,
            command=command, result=result)
    except CompletionOwnerAbsent as absence:
        if not _owner_absence_is_final(command_id):
            logger.info('[BackgroundCommand:%s] completion owner not present yet; '
                        'retrying while it can still be created: %s', command_id, absence)
            return 'failed'
        _settle_undeliverable(command_id, str(absence))
        return 'undeliverable'
    return 'queued' if published else 'failed'


def _owner_absence_is_final(command_id: str) -> bool:
    """Whether no live flow can still create this completion's owner conversation.

    A registered result waits until its launching task is no longer live and
    OWNER_CREATION_GRACE_S has passed since that was first observed: a flow may
    create its conversation only after its task returns. A record recovered
    after a restart is unregistered; its launcher and every creation flow it
    owned ended with the previous process.
    """
    with _lock:
        entry = _registry.get(command_id)
        if entry is None:
            return True
        launch_task_id = entry.get('launch_task_id') or ''
    if _launcher_live(launch_task_id):
        with _lock:
            live = _registry.get(command_id)
            if live is not None:
                live['state'].pop('owner_absent_since', None)
        return False
    now = time.monotonic()
    with _lock:
        entry = _registry.get(command_id)
        if entry is None:
            return True
        decision = _plan_registry(
            'owner_absence_final', entry_present=True, launcher_live=False,
            absent_since=entry['state'].get('owner_absent_since'),
            now_mono=now, grace_s=OWNER_CREATION_GRACE_S)
        if decision['store_absent_since']:
            entry['state']['owner_absent_since'] = decision['absent_since']
        return bool(decision['final'])


def _note_unpublished(command_id: str, launch_task_id: str) -> None:
    """Say once why nothing publishes this result; ``poll`` still reads it.

    ``launcher_running``: the launching task can still poll it.
    ``launcher_settled``: only a holder of the command ID (such as a parent
    the launcher reported it to) can read it before history eviction.
    """
    reason = _plan_registry(
        'unpublished_reason', launcher_live=_launcher_live(launch_task_id))
    logger.info('[BackgroundCommand:%s] completion not published: its launching '
                'task owns no conversation delivery; result retained for poll '
                '(reason=%s)', command_id, reason)


def _launcher_live(task_id: str) -> bool:
    if not task_id:
        return False
    from lib.task_replay.task_replay import TASK_REPLAY_TERMINAL_STATUSES
    from lib.tasks_pkg.manager import chat_task_runtime
    task = chat_task_runtime.get(task_id)
    return task is not None and task.get('status') not in TASK_REPLAY_TERMINAL_STATUSES


def _settle_undeliverable(command_id: str, reason: str) -> None:
    """Record the terminal status and its single WARNING; drop retry state."""
    with _lock:
        entry = _registry.get(command_id)
        if entry is not None:
            state = entry['state']
            if state.get('delivery_status') == 'undeliverable':
                return
            state['delivery_status'] = 'undeliverable'
            for key in ('delivery_retry_at', 'delivery_retry_attempts',
                        'owner_absent_since'):
                state.pop(key, None)
            entry.pop('completion_envelope', None)
    logger.warning('[BackgroundCommand:%s] completion undeliverable, settled '
                   'without further retry: %s', command_id, reason)


def retry_failed_background_deliveries() -> int:
    """Retry due receipts fairly, with one serial publisher and bounded work.

    Failed originals stay recoverable. Exponential backoff bounds serialization,
    storage calls and error logs; success releases the existing durable record,
    and so does settling a confirmed-absent owner as undeliverable.
    """
    now = time.monotonic()
    deadline = now + 1.0
    with _lock:
        failed = _plan_registry(
            'due_retry_deliveries', entries=_registry_rows(), now_mono=now)
    published_count = 0
    for command_id in failed:
        if time.monotonic() >= deadline:
            break
        with _lock:
            entry = _registry.get(command_id)
            if (entry is None or entry['state'].get('delivery_status') != 'failed'
                    or entry['state'].get('delivery_inflight')
                    or entry['state'].get('delivery_retry_at', 0.0) > time.monotonic()):
                continue
            state = entry['state']
            state['delivery_inflight'] = True
            conv_id, user_id = entry['conv_id'], entry['user_id']
            command, result = state.get('command') or '', state.get('result') or ''
        status = 'failed'
        try:
            status = deliver_completion(
                task={'convId': conv_id, '_userId': user_id}, config=None,
                command_id=command_id, command=command, result=result,
            )
        finally:
            with _lock:
                state.pop('delivery_inflight', None)
                state['delivery_status'] = status
                if status == 'failed':
                    backoff = _bridge.call('runtime_and_workspace.compute_delivery_retry_backoff', {
                        'prev_attempts': state.get('delivery_retry_attempts', 0),
                        'now_mono': time.monotonic(),
                    })
                    state['delivery_retry_attempts'] = backoff['attempts']
                    state['delivery_retry_at'] = backoff['retry_at']
                else:
                    state.pop('delivery_retry_at', None)
                    state.pop('delivery_retry_attempts', None)
        if status == 'failed':
            continue
        if _posix_durable():
            _remove_record_dir(os.path.join(_records_root(), command_id))
        if status != 'queued':
            continue
        wake_completed_background_batch(conv_id, user_id)
        published_count += 1
    with _lock:
        _prune_finished()
    return published_count


# ── Durable records (POSIX) ────────────────────────────────
# A record directory is the restart-surviving authority for one command:
# ``record.json`` (identity + pid), ``stdout.log`` / ``stderr.log`` (the
# command writes here directly — no pipe that dies with the server), and
# ``exit_code`` (sentinel written by the shell wrapper; its absence after
# the process is gone means "died before completion").

_RECORD_READ_CAP = 200_000


def _posix_durable() -> bool:
    return os.name == 'posix'


def _records_root() -> str:
    from lib.runtime.runtime_paths import data_root
    return os.path.join(data_root(), 'background_commands')


def _record_paths(rdir: str) -> dict[str, str]:
    return {
        'dir': rdir,
        'record': os.path.join(rdir, 'record.json'),
        'stdout': os.path.join(rdir, 'stdout.log'),
        'stderr': os.path.join(rdir, 'stderr.log'),
        'exit': os.path.join(rdir, 'exit_code'),
    }


def _create_record(command_id: str, record: dict | None):
    """Mint the record directory for a Rust-built record; (paths, record) or (None, None).

    The record's launch-time ``conv_id`` and frozen ``delivery_config`` were
    decided before the worker starts: a result recovered after a restart must
    wake the conversation with the launching turn's model and project, not with
    server defaults. This glue owns only the directory creation and atomic write.
    """
    if not _posix_durable() or record is None:
        return None, None
    rdir = os.path.join(_records_root(), command_id)
    paths = _record_paths(rdir)
    try:
        os.makedirs(rdir, exist_ok=False)
        _write_record(paths, record)
    except OSError as exc:
        logger.debug('[BackgroundCommand:%s] durable record unavailable: %s',
                     command_id, exc)
        return None, None
    return paths, record


def _credential_revisions(command_id: str, credentials: Any) -> dict[str, str] | None:
    from lib.credentials_vault import run_command_credential_revisions
    try:
        return run_command_credential_revisions(credentials)
    except Exception as exc:
        # The worker's own resolution reports the request; recovery withholds.
        logger.debug('[BackgroundCommand:%s] credential revisions unrecorded: %s',
                     command_id, type(exc).__name__)
        return None


class _RecordRedaction(NamedTuple):
    """How one record's retained output is scrubbed before it is read."""

    redactor: Any = None
    withheld: str = ''


def _recorded_redaction(record: dict) -> _RecordRedaction:
    """Redaction for a record read without its launching worker's values."""
    recorded = record.get('credentials')
    if recorded == {}:
        return _RecordRedaction()
    if not isinstance(recorded, dict):
        return _RecordRedaction(withheld=_bridge.call(
            'runtime_and_workspace.withheld_redaction_message',
            {'kind': 'unrecorded', 'detail': ''},
        ))
    from lib.credentials_vault import (
        RecordedCredentialUnavailable, resolve_recorded_run_command_env)
    from lib.project_mod.run_command import credential_redactor
    try:
        return _RecordRedaction(credential_redactor(
            resolve_recorded_run_command_env(recorded)))
    except RecordedCredentialUnavailable as unavailable:
        return _RecordRedaction(withheld=_bridge.call(
            'runtime_and_workspace.withheld_redaction_message',
            {'kind': 'unresolvable', 'detail': str(unavailable)},
        ))


def _injected_redaction(record: dict) -> _RecordRedaction:
    """The launching worker's exact injected values, else the record's."""
    from lib.project_mod.run_command import injected_credential_redactor
    redactor = injected_credential_redactor()
    return _recorded_redaction(record) if redactor is None else _RecordRedaction(redactor)


def _write_record(paths: dict, record: dict) -> None:
    # The other host reads this record to decide whether a conversation still
    # has an unsettled command; publish under the lock its read consults.
    with locked_path(paths['record']):
        write_json_atomic(paths['record'], record, fsync=False, indent=None)


def _read_record(rdir: str) -> dict | None:
    record = read_json(os.path.join(rdir, 'record.json'), default=None)
    if isinstance(record, dict) and record.get('command_id'):
        return record
    return None


def is_background_command_id(value: Any) -> bool:
    """Whether ``value`` has the shape minted for a handle: ``bg_`` and 12 lowercase hex."""
    return bool(_bridge.call('runtime_and_workspace.is_background_command_id', {
        'value': value if isinstance(value, str) else None,
    }))


def recorded_background_command(command_id: str, *, user_id: Any,
                                conv_id: str) -> dict[str, Any] | None:
    """This owner's record of a command that startup recovery has not settled yet, or None.

    Recovery delivers each record's receipt (or reattaches its live process),
    then removes the record; until then the record is the command's only
    evidence. Read-only: it grants no wait, reattachment or kill authority.
    """
    if not is_background_command_id(command_id) or user_id is None or not conv_id:
        return None
    paths = _record_paths(os.path.join(_records_root(), command_id))
    record = _read_record(paths['dir'])
    matched = _bridge.call('runtime_and_workspace.bg_validate_signal_guard', {
        'mode': 'recorded_match',
        'record': record,
        'command_id': command_id,
        'user_id': user_id,
        'conv_id': conv_id,
    })
    if not matched.get('matched'):
        return None
    try:
        with open(paths['exit'], encoding='utf-8') as fh:
            exit_code = fh.read(16).strip() or None
    except OSError:
        exit_code = None
    return {'command_id': command_id, 'command': str(record.get('command') or ''),
            'exit_code': exit_code}


def _remove_record_dir(rdir: str) -> None:
    try:
        shutil.rmtree(rdir, ignore_errors=True)
    except OSError as exc:
        logger.debug('[BackgroundCommand] record cleanup failed: %s', exc)


def _wrap_for_record(command: str, paths: dict) -> str:
    """POSIX wrapper: streams to files, exit code to a sentinel."""
    return _bridge.call('runtime_and_workspace.wrap_for_record', {
        'command': command,
        'stdout_path': paths['stdout'],
        'stderr_path': paths['stderr'],
        'exit_path': paths['exit'],
    })


def _read_bounded(path: str, redactor: Any = None) -> str:
    """Read a record stream, redacting before the window cut can split a value."""
    try:
        size = os.path.getsize(path)
        with open(path, 'rb') as fh:
            if size <= _RECORD_READ_CAP:
                data = fh.read()
                if redactor is not None:
                    data = redactor.redact_bytes(data)
            else:
                half = _RECORD_READ_CAP // 2
                head = fh.read(half)
                fh.seek(max(half, size - half))
                tail = fh.read()
                if redactor is not None:
                    head, tail = redactor.redact_cut(head, tail)
                data = head + b'\n...[middle omitted]...\n' + tail
        return data.decode('utf-8', errors='replace')
    except OSError:
        return ''


def _retains_output(paths: dict) -> bool:
    for key in ('stdout', 'stderr'):
        try:
            if os.path.getsize(paths[key]):
                return True
        except FileNotFoundError:
            continue
        except OSError:
            return True  # Unknown content is withheld, never read unscrubbed.
    return False


def _read_exit_code(paths: dict) -> int | None:
    try:
        with open(paths['exit'], encoding='ascii') as fh:
            return int(fh.read().strip() or '0')
    except (OSError, ValueError):
        return None


def _runner_observation(result: str) -> tuple[str, int] | None:
    """The shell's own output and exit status from the runner's result."""
    from lib.background_command_projection import command_result_status
    status = command_result_status(result)
    obs = _bridge.call('runtime_and_workspace.extract_runner_observation', {
        'result': result,
        'status': status,
    })
    return (obs[0], obs[1]) if obs is not None else None


def _result_from_record(record: dict, paths: dict, *, aborted: bool = False,
                        interrupted_by: str = '', runner_result: str = '',
                        redaction: _RecordRedaction | None = None) -> str:
    """The command's result from its record; ``redaction`` defaults to the record's."""
    from lib.project_mod.run_command import _format_run_output, split_group_warnings
    if redaction is None:
        redaction = _recorded_redaction(record)
    # The runner's process-group warnings describe this command's own group.
    runner_result, notices = split_group_warnings(runner_result)
    if redaction.withheld and _retains_output(paths):
        stdout = stderr = ''
        notices = [redaction.withheld, *notices]
    else:
        stdout = _read_bounded(paths['stdout'], redaction.redactor)
        stderr = _read_bounded(paths['stderr'], redaction.redactor)
    if aborted:
        return _format_run_output(record['command'], stdout, stderr, -1,
                                  aborted=True, notices=notices)
    if interrupted_by:
        return _format_run_output(record['command'], stdout, stderr, -1,
                                  interrupted_by=interrupted_by, notices=notices)
    code = _read_exit_code(paths)
    if code is None and runner_result:
        observed = _runner_observation(runner_result)
        if observed is not None:
            diagnostics, code = observed
            stderr = str(_bridge.call('runtime_and_workspace.bg_build_result_envelope', {
                'mode': 'merge_runner_stderr',
                'stderr': stderr,
                'diagnostics': diagnostics,
            }))
    return _format_run_output(record['command'], stdout, stderr,
                              code if code is not None else -1, notices=notices)


def _pid_starttime(pid: int) -> str | None:
    """Linux start-time token from the shared comm-safe process-stat parser."""
    from lib.project_mod.process_group import ProcessGroupRetirementError, read_process_fields
    try:
        return read_process_fields(pid)[19].decode('ascii')
    except (OSError, IndexError, TypeError, ValueError, UnicodeError, ProcessGroupRetirementError):
        return None


def _record_pid_alive(record: dict) -> bool:
    pid = record.get('pid')
    if not pid:
        return False
    try:
        os.kill(int(pid), 0)
    except (OSError, TypeError, ValueError):
        return False
    expected = record.get('pid_starttime')
    if expected:
        return _pid_starttime(int(pid)) == expected
    return True


def _kill_record_tree(record: dict) -> bool:
    """Return confirmed retirement, never equate missing signal authority to it."""
    import sys
    from lib.project_mod.process_group import retire_process_group
    token = record.get('pid_starttime')
    try:
        actual_pgid = os.getpgid(int(record['pid']))
    except (KeyError, OSError, TypeError, ValueError):
        actual_pgid = None
    guard = _bridge.call('runtime_and_workspace.bg_validate_signal_guard', {
        'mode': 'kill',
        'is_linux': sys.platform.startswith('linux'),
        'pid_starttime': token if isinstance(token, str) else None,
        'pid_alive': _record_pid_alive(record),
        'pgid': record.get('pgid'),
        'self_pgrp': os.getpgrp(),
        'actual_pgid': actual_pgid,
    })
    if not guard.get('allowed'):
        return False
    pgid = int(guard['pgid'])
    escaped = []
    if sys.platform.startswith('linux'):
        from lib.project_mod.process_group import (
            ProcessGroupRetirementError, escaped_descendant_groups,
        )
        try:
            # Bound to the verified start time: a leader that exits and whose
            # PID is reused during discovery links no subtree.
            escaped = escaped_descendant_groups(
                int(record['pid']), pgid, birth=token.encode('ascii'))
        except (OSError, ProcessGroupRetirementError):
            escaped = []  # Discovery never blocks retiring the recorded group itself.
    retire_process_group(pgid, leader_alive=lambda: _record_pid_alive(record),
                         escaped_groups=escaped)
    return True


def _deliver_record(record: dict, result: str) -> str:
    """Publish a recovered result through the standard lane; return its status.

    A headless record (nowhere to deliver) is ``not_applicable``.
    """
    if not record.get('conv_id') or record.get('user_id') is None:
        _note_unpublished(record['command_id'], str(record.get('task_id') or ''))
        return 'not_applicable'
    return deliver_completion(
        task={'convId': record['conv_id'], '_userId': record['user_id']},
        config=record.get('delivery_config'), command_id=record['command_id'],
        command=record['command'], result=result)


_DIED_NOTE = ('server restart — the recorded process is no longer running and '
              'no exit receipt is available; partial output above. Completion '
              'and effects are unconfirmed. Inspect outputs and current state '
              'before repeating any operation; do not automatically replay writes. '
              'Continue independent work')


def _reattach(record: dict, paths: dict) -> None:
    """Re-register a surviving process and watch it to settlement."""

    _bridge.call('runtime_and_workspace.bg_validate_signal_guard', {
        'mode': 'reattach_pgid',
        'pgid': record.get('pgid'),
        'self_pgrp': os.getpgrp(),
    })
    # Resolved once, before registration: the values are proven against the
    # recorded revisions now, so a later vault write cannot unscrub output.
    redaction = _recorded_redaction(record)
    command_id = record['command_id']
    done = threading.Event()
    initialized = _bridge.call('runtime_and_workspace.bg_init_command_record', {
        'mode': 'reattach',
        'command_id': command_id,
        'command': record.get('command') or '',
        'task_id': str(record.get('task_id') or ''),
        'conv_id': record.get('conv_id') or '',
        'origin_conv_id': record.get('origin_conv_id', record.get('conv_id') or ''),
        'user_id': record.get('user_id'),
        'started_at': record.get('started_at') or time.time(),
    })
    state: dict[str, Any] = initialized['state']
    task = initialized['task']
    entry = {'done': done, 'state': state, 'task': task,
             'launch_task_id': initialized['launch_task_id'],
             'user_id': record.get('user_id'),
             'conv_id': initialized['conv_id'],
             'origin_conv_id': initialized['origin_conv_id']}
    with _lock:
        if command_id in _registry:
            return
        _registry[command_id] = entry

    def _finish(result: str) -> None:
        with _lock:
            state.update(result=result, finished=True,
                         finished_at=time.time())
            entry['task'] = None
            done.set()
        status = _deliver_record(record, result)
        with _lock:
            state['delivery_status'] = status
        if status in _SETTLED_DELIVERY:
            _remove_record_dir(paths['dir'])
        if status == 'queued':
            wake_completed_background_batch(record.get('conv_id') or '', record.get('user_id'))
        with _lock:
            _prune_finished()
        logger.info('[BackgroundCommand:%s] reattached command settled',
                    command_id)

    def _retire_before_settlement() -> None:
        from lib.project_mod.process_group import ProcessGroupRetirementError, group_has_live_members
        try:
            if _kill_record_tree(record) is not True:
                raise ProcessGroupRetirementError('No verified recovered leader identity; no signal was authorized')
        except ProcessGroupRetirementError as error:
            # Do not orphan this watcher or publish an aborted result while an
            # owned descendant may still hold inherited exclusion/resources.
            with _lock:
                state['error'] = 'Cancellation requested; group retirement is not yet confirmed: ' + str(error)
            logger.warning('[BackgroundCommand:%s] retirement remains pending: %s', command_id, error)
            while True:
                try:
                    if not group_has_live_members(int(record['pgid'])):
                        break
                except ProcessGroupRetirementError:
                    pass  # Observation is still unavailable; neither signal nor settle by guess.
                time.sleep(REATTACH_POLL_S)

    def _worker() -> None:
        deadline = time.monotonic() + REATTACH_MAX_S
        while time.monotonic() < deadline:
            if task.get('aborted'):
                _retire_before_settlement()
                _finish(_result_from_record(record, paths, aborted=True,
                                            redaction=redaction))
                return
            if _read_exit_code(paths) is not None:
                _finish(_result_from_record(record, paths, redaction=redaction))
                return
            if not _record_pid_alive(record):
                _finish(_result_from_record(record, paths, redaction=redaction,
                                            interrupted_by=_DIED_NOTE))
                return
            time.sleep(REATTACH_POLL_S)
        _retire_before_settlement()
        _finish(_result_from_record(
            record, paths, redaction=redaction,
            interrupted_by='reattach lifetime exceeded — group retirement observed'))

    thread = threading.Thread(target=_worker, daemon=True,
                              name=f'bg-cmd-reattach-{command_id[3:]}')
    thread.start()


def recover_background_commands_on_startup() -> int:
    """Settle durable records left by a previous process.

    Finished commands deliver their result; still-running ones reattach
    (queryable via poll, stoppable via kill); dead ones deliver a
    died-with-the-server notice with partial output. Nothing is re-run and
    the model learns nothing unless the command actually died. Maintenance
    ticks can overlap; a sweep that finds another one running returns 0, so
    each record is published and settled by one sweep at a time.
    """
    global _recovery_in_progress, _recovery_scan_failed
    with _lock:
        if _recovery_in_progress:
            return 0
        _recovery_in_progress = True
    settled = 0
    scan_failed = False
    incomplete: set[tuple[int, str]] = set()
    try:
        try:
            names = (sorted(os.listdir(_records_root()))
                     if _posix_durable() else [])
        except FileNotFoundError:
            names = []
        except OSError as exc:
            logger.warning('[BackgroundCommand] record scan failed: %s', exc)
            names = []
            scan_failed = True
        for command_id in names:
            rdir = os.path.join(_records_root(), command_id)
            if not os.path.isdir(rdir):
                continue
            # Maintenance may retry this scan while new commands are being
            # created. Their process-local owner already watches the record.
            with _lock:
                if command_id in _registry:
                    continue
            paths = _record_paths(rdir)
            record = _read_record(rdir)
            has_exit = record is not None and _read_exit_code(paths) is not None
            classification = _bridge.call(
                'runtime_and_workspace.bg_classify_recovery_record', {
                    'record': record,
                    'record_file_exists': os.path.exists(paths['record']),
                    'has_exit_code': has_exit,
                    'pid_alive': (not has_exit and record is not None
                                  and _record_pid_alive(record)),
                })
            action = classification['action']
            if action == 'skip_orphan_dir':
                # A launch mints this directory and publishes record.json
                # before it starts any process. A directory without that file
                # (only the writer's lock) is an orphan of a launch that died
                # between those steps, not an unfinished command: never delete
                # it, but it must not make every task's publication hold
                # (``task_has_running_commands``) fail closed for good.
                logger.debug('[BackgroundCommand:%s] record metadata not published; '
                             'launch never started a command', command_id)
                continue
            if action == 'unreadable_metadata':
                # The file exists but cannot be read/validated: its owner may
                # still be a live command, so recovery stays incomplete.
                scan_failed = True
                logger.warning('[BackgroundCommand:%s] record metadata unreadable; '
                               'retrying recovery', command_id)
                continue
            if record is None:  # The planner only returns the actions above.
                continue
            pair = classification.get('identity')
            identity = ((int(pair[0]), str(pair[1]))
                        if isinstance(pair, list) and len(pair) == 2 else None)
            try:
                if action == 'deliver_exited':
                    delivered = _deliver_record(
                        record, _result_from_record(record, paths)) in _SETTLED_DELIVERY
                    if delivered:
                        _remove_record_dir(rdir)
                elif action == 'reattach':
                    _reattach(record, paths)
                    delivered = True  # The live registry entry blocks wake.
                else:
                    delivered = _deliver_record(record, _result_from_record(
                        record, paths,
                        interrupted_by=classification.get('died_note') or _DIED_NOTE)
                        ) in _SETTLED_DELIVERY
                    if delivered:
                        _remove_record_dir(rdir)
                if not delivered and identity is not None:
                    incomplete.add(identity)
                settled += 1
            except Exception as exc:
                if identity is not None:
                    incomplete.add(identity)
                logger.warning('[BackgroundCommand:%s] startup recovery failed: '
                               '%s', command_id, exc)
    finally:
        with _lock:
            _recovery_in_progress = False
            _recovery_scan_failed = scan_failed
            _recovery_incomplete_conversations.clear()
            _recovery_incomplete_conversations.update(incomplete)
    if settled:
        logger.info('[BackgroundCommand] startup recovery settled %d '
                    'record(s)', settled)
    # Receipts committed before the crash have no remaining process record;
    # their one collective wake starts a model turn, so it runs after
    # readiness (server_assembly._run_post_ready_deferred) and on every
    # maintenance tick, never inside this readiness-critical scan.
    return settled


__all__ = ['start_background_command', 'background_command_result',
           'check_background_command', 'kill_background_command',
           'list_background_commands', 'conversation_results_complete',
           'conversation_has_known_commands', 'wake_completed_background_batch',
           'deliver_completion', 'retry_failed_background_deliveries',
           'recovery_needs_retry', 'recover_background_commands_on_startup',
           'is_background_command_id', 'recorded_background_command']
