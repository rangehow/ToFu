"""Team identity policy for the existing exact-run message service (Rust-backed)."""
from __future__ import annotations

from types import SimpleNamespace

from lib.swarm._rust_bridge import op as _rust_op
from lib.swarm.run_messages import RunMessageError, binding_for
from lib.tasks_pkg.manager import task_user_id

_msgs = _rust_op("messages")


def is_team_worker(task: dict) -> bool:
    """Classify caller role without validating or granting a message binding."""
    from lib.tasks_pkg.invocation import is_child_invocation
    return bool(is_child_invocation(task) or task.get('_parentTaskId'))


def worker_binding(task: dict) -> dict | None:
    if not is_team_worker(task):
        return None
    binding = task.get('_swarmMessageBinding')
    if (not isinstance(binding, dict)
            or binding.get('owner') != task_user_id(task)
            or binding.get('tenant') != str(task.get('_tenant_id') or '')
            or not binding.get('agentId') or not binding.get('swarmKey')
            or not _executes_run(task, binding)):
        raise RunMessageError('message_forbidden', 'A worker requires its original owned team identity')
    return binding


def _executes_run(task: dict, binding: dict) -> bool:
    parent_id, run_id = task.get('_parentTaskId'), binding.get('swarmRunId')
    if not parent_id or not run_id:
        return False
    if parent_id == run_id:
        return True
    from lib.swarm.integration import _get_session
    session = _get_session(binding['swarmKey'])
    if session is None or session.task_id != run_id:
        return False
    agent = getattr(session, '_agents', {}).get(binding['agentId'])
    return (session._parent_task_proxy.get('id') == parent_id
            or getattr(agent, '_child', None) is task)


def validate_worker(task: dict, run_id: str, session=None) -> dict | None:
    binding = worker_binding(task)
    if binding is None:
        return None
    if binding['swarmRunId'] != run_id:
        raise RunMessageError('message_forbidden', 'Workers can message only their original team run')
    from lib.swarm.run_messages import validate_target
    validate_target(binding, active_retained=session is not None)
    if session is not None:
        agent = getattr(session, '_agents', {}).get(binding['agentId'])
        if (getattr(agent, '_child', None) is not task
                or binding['agentId'] in session._results_by_id):
            raise RunMessageError('message_forbidden', 'Worker is no longer executing this assignment')
    return binding


def message_key(task: dict, key: str) -> str:
    binding = worker_binding(task)
    if binding is None:
        return key
    return _msgs("team_message_key", agent_id=binding['agentId'], key=key)


def coordinator_binding(session) -> dict:
    spec = SimpleNamespace(id=session.task_id, retained_agent_id='', retained_run_id='', retained_scope='')
    return binding_for(session._parent_task_proxy, spec, session.inbox_key, run_id=session.task_id)


def validate_coordinator(binding: dict) -> None:
    from lib.tasks_pkg.manager.runtime import chat_task_runtime
    parent = chat_task_runtime.get(binding['swarmRunId'])
    if (parent is None or parent.get('status') not in {'running', 'pending'}
            or parent.get('aborted')
            or (parent.get('abort_event') is not None and parent['abort_event'].is_set())
            or task_user_id(parent) != binding['owner']
            or str(parent.get('_tenant_id') or '') != binding['tenant']
            or str(parent.get('convId') or '') != binding['conversationId']):
        raise RunMessageError('message_run_ended', 'Original coordinator is no longer running',
                              category='coordinator_inactive')


def prepare_coordinator_mailbox(task: dict) -> None:
    if (task.get('_parentTaskId') or task.get('_transientRuntime')
            or task.get('_invocationStorageFree')):
        return
    from lib.swarm.integration import _get_session
    session = _get_session(task.get('convId') or task.get('id', ''))
    if (session is not None and session.task_id == task.get('id')
            and session.user_id == task_user_id(task)
            and session.conv_id == str(task.get('convId') or '')
            and str(session._parent_task_proxy.get('_tenant_id') or '') == str(task.get('_tenant_id') or '')):
        task['_swarmMessageBinding'] = coordinator_binding(session)


def team_guidance(binding: dict) -> str:
    return _msgs("team_guidance", agent_id=binding['agentId'], swarm_run_id=binding['swarmRunId'])
