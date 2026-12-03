# HOT_PATH
"""Automation handlers for scheduler, desktop and swarm tool families."""

from __future__ import annotations

from lib.desktop_tools import DESKTOP_TOOL_NAMES
from lib.log import get_logger
from lib.scheduler.executor import execute_scheduler_tool
from lib.scheduler.tool_defs import SCHEDULER_TOOL_NAMES
from lib.swarm.tools import SWARM_TOOL_NAMES
from lib.tasks_pkg.delegate_mode import delegation_tool_catalog
from lib.tasks_pkg.executor import tool_registry
from lib.tasks_pkg.handlers._adapter import simple_call
from lib.tasks_pkg.manager import append_event
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def _scheduler_post_build(meta, tool_content, _fn_args):
    receipt = getattr(tool_content, 'timer_receipt', None)
    if isinstance(receipt, dict):
        meta['timerReceipt'] = dict(receipt)


@tool_registry.tool_set(SCHEDULER_TOOL_NAMES, category='scheduler',
                        description='Schedule reminders and recurring tasks')
def _handle_scheduler_tool(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    from lib.tasks_pkg.conversation_delivery import (
        completion_conversation_id, deferred_completion_refusal)
    from lib.tasks_pkg.manager._registry import task_user_id

    refusal = deferred_completion_refusal(task, fn_name, fn_args)
    if refusal:
        return simple_call(task, fn_name, fn_args, rn, round_entry, tc_id,
                           executor=lambda *_args: refusal,
                           source='Scheduler', module_tag='Scheduler')
    # A project Worker, a Coordinator or the Global Router schedules under its
    # own grant (lib.scheduler.authority); a failed lookup refuses this call.
    from lib.llm.llm_errors import AbortedError
    from lib.scheduler.authority import SchedulerRefused, resolve_actor
    from lib.scheduler.executor._roles import execute_role_scheduler_tool, failed_text
    try:
        actor = resolve_actor(task)
    except AbortedError:
        raise
    except Exception as error:
        if not isinstance(error, SchedulerRefused):
            logger.warning('[Scheduler] actor lookup failed; refusing %s', fn_name, exc_info=True)
        built = _rust_bridge.call(
            'handlers.plan_agent_desktop_outcome',
            {
                'kind': 'scheduler_actor_error',
                'is_scheduler_refused': isinstance(error, SchedulerRefused),
                'error_message': str(error),
                'error_code': str(getattr(error, 'code', '') or ''),
            },
            sanitize=True,
        )
        return simple_call(task, fn_name, fn_args, rn, round_entry, tc_id,
                           executor=lambda *_args: failed_text(str(built['text'])),
                           source='Scheduler', module_tag='Scheduler')
    fn_args['_source_conv_id'] = completion_conversation_id(task)
    fn_args['_source_task_id'] = task.get('id', '')
    fn_args['_user_id'] = task_user_id(task)
    fn_args['_tool_call_id'] = tc_id
    if fn_name == 'timer_create':
        # Creation returns immediately, but the completed tool round keeps one
        # durable hand-off marker that links to the background watcher.
        fn_args['_parent_task'] = task
        fn_args['_tool_round_num'] = rn
    if actor.role != 'owner':
        executor = lambda name, arguments: execute_role_scheduler_tool(actor, name, arguments, task=task)
    elif fn_name == 'schedule_manage' and fn_args.get('action') == 'run':
        executor = lambda name, arguments: execute_scheduler_tool(
            name, arguments, principal=actor.invocation_principal,
            manual_detect_admission=actor.manual_detect_admission,
            caller_shutdown=task.get('_manualDetectHostShutdown'))
    else:
        executor = execute_scheduler_tool
    return simple_call(
        task, fn_name, fn_args, rn, round_entry, tc_id,
        executor=executor,
        source='Scheduler', module_tag='Scheduler',
        post_build=_scheduler_post_build,
    )


def _run_desktop(fn_name, fn_args, user_id='', cancellation=None, task=None, call_key=None):
    """Desktop tool executor — wraps send_desktop_command + format_desktop_result.

    The wire cmd_type is the full tool name verbatim: the agent's dispatch
    table (lib/desktop_agent/_dispatch.COMMANDS) is keyed by it, prefix and
    all — never strip or rewrite it here. ``user_id`` (RWA P4a) scopes the
    command to the caller's own agents on relay deployments. The optional
    ``device`` argument (agent ID or case-insensitive name of one of those
    agents) becomes the command's target and never reaches the agent. ``task`` lets an
    error name await_device while the owner's device is offline.

    The Home decides placement before anything is sent
    (``lib.desktop.routing.route_device_call``): the named device, else the
    owner's default computer, else the only online device; otherwise a typed
    refusal. ``call_key`` (the call's idempotency key) becomes the command id,
    so a replayed call never runs twice.
    """
    from lib.desktop import format_desktop_result, send_desktop_command
    from lib.desktop.routing import RoutingRefusal, route_device_call
    prepared = _rust_bridge.call(
        'handlers.plan_agent_desktop_outcome',
        {'kind': 'desktop_params', 'fn_args': fn_args},
        sanitize=True,
    )
    if not prepared.get('ok'):
        return str(prepared.get('error_text') or '')
    params = dict(prepared.get('params') or {})
    selector = prepared.get('selector')
    options = {} if cancellation is None else {'cancellation': cancellation}
    route = route_device_call(user_id, selector=selector)
    if isinstance(route, RoutingRefusal):
        return _desktop_error(f'{route.code}: {route.message}', task, route.agent)
    target = route.agent
    options['target_agent_id'] = target['agent_id']
    if call_key:
        options['cmd_id'] = call_key
    result, error = send_desktop_command(
        fn_name, params, timeout=None, user_id=user_id, **options)
    if error:
        return _desktop_error(error, task, target)
    return format_desktop_result(fn_name, result)


def _desktop_error(error, task, target):
    """Name await_device while the (addressed) device is offline and the task can wait."""
    hint = ''
    if task is not None:
        from lib.desktop.device_waits import offline_hint
        hint = offline_hint(task, target['agent_id'] if target else None)
    return str(_rust_bridge.call(
        'handlers.plan_agent_desktop_outcome',
        {'kind': 'desktop_error', 'error': str(error), 'offline_hint': hint},
        sanitize=True,
    )['text'])


def _desktop_post_build(meta, tool_content, _fn_args):
    """Screenshot results arrive as a __screenshot__ dict; keep the UI snippet
    human-readable instead of str()-ing the base64 carrier."""
    prepared = _rust_bridge.call(
        'handlers.plan_agent_desktop_outcome',
        {'kind': 'desktop_post_build', 'tool_content': tool_content},
        sanitize=True,
    )
    if prepared.get('has_snippet'):
        meta['snippet'] = str(prepared.get('snippet') or '')


@tool_registry.tool_set(DESKTOP_TOOL_NAMES, category='desktop',
                        description='Interact with the desktop agent')
def _handle_desktop_tool(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    # Closure (same pattern as _run_swarm) so the task's bridge user rides
    # into the command — RWA P4a user scoping on relay deployments.
    from lib.project_mod.tool_admission import Cancellation

    from lib.desktop.routing import call_idempotency_key

    def _exec_desktop(_fn_name, _fn_args):
        return _run_desktop(
            _fn_name, _fn_args, user_id=task.get('_userId', '') or '',
            cancellation=Cancellation(task), task=task,
            call_key=call_idempotency_key(task, rn, tc_id, _fn_name))
    return simple_call(
        task, fn_name, fn_args, rn, round_entry, tc_id,
        executor=_exec_desktop,
        source='Desktop Agent', module_tag='Desktop',
        post_build=_desktop_post_build,
    )


@tool_registry.handler('await_device', category='desktop',
                       description='Wake this conversation when a device reconnects')
def _handle_await_device(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    from lib.tasks_pkg.conversation_delivery import deferred_completion_refusal

    # Only a conversation whose turn this task owns can be woken later.
    refusal = deferred_completion_refusal(task, fn_name, fn_args)

    def _exec_await(_fn_name, _fn_args):
        if refusal:
            return refusal
        from lib.desktop.device_waits import await_device
        return await_device(task, _fn_args)
    return simple_call(
        task, fn_name, fn_args, rn, round_entry, tc_id,
        executor=_exec_await,
        source='Desktop Agent', module_tag='DeviceWait',
    )


@tool_registry.tool_set({'set_approval_delegate'}, category='swarm',
                        description='Register a task-scoped approval-delegation policy')
def _handle_set_approval_delegate(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    from lib.tasks_pkg.approval_delegate import register_approval_delegate

    def _exec(_fn_name, _fn_args):
        return register_approval_delegate(task, _fn_args)

    return simple_call(
        task, fn_name, fn_args, rn, round_entry, tc_id,
        executor=_exec,
        source='Approval Delegate', badge='policy', module_tag='ApprovalDelegate',
    )


# Swarm tool badge labels (text only — the frontend renders the SVG icon, so
# no emoji prefix here per CLAUDE.md §3.4; an emoji would duplicate the icon).
_SWARM_BADGE_VERB = {
    'spawn_agents':     'spawn',
    'await_agents':     'await',
    'get_agent_result': 'result',
    'store_artifact':   'store',
    'read_artifact':    'read',
    'list_artifacts':   'list',
}


@tool_registry.tool_set(SWARM_TOOL_NAMES, category='swarm',
                        description='Spawn and manage parallel sub-agents (async)')
def _handle_swarm_tool(task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg, project_path, project_enabled, all_tools=None):
    from lib.tasks_pkg.conversation_delivery import deferred_completion_refusal
    refusal = deferred_completion_refusal(task, fn_name, fn_args)
    if refusal:
        return simple_call(task, fn_name, fn_args, rn, round_entry, tc_id,
                           executor=lambda *_args: refusal,
                           source='Swarm', module_tag='Swarm')

    # Custom executor closes over task/cfg/all_tools to preserve the full swarm API
    def _run_swarm(_fn_name, _fn_args):
        from lib.swarm.integration import execute_swarm_tool
        from lib.agent_inbox import has_pending
        conv_id = task.get('convId', '')
        return execute_swarm_tool(
            _fn_name, _fn_args, task,
            abort_check=lambda: bool(task.get('aborted')),
            pending_input_check=(
                lambda: has_pending(conv_id, modes=['user-steer', 'background-command'])
            ) if conv_id else None,
            on_event=lambda ev: append_event(task, ev),
            project_path=project_path,
            project_enabled=project_enabled,
            model=cfg.get('model'),
            thinking_enabled=cfg.get('thinking_enabled'),
            search_mode=cfg.get('search_mode', 'multi'),
            cfg=cfg,
            all_tools=delegation_tool_catalog(task, fallback=all_tools),
        )

    badge = str(_rust_bridge.call(
        'handlers.compute_swarm_badge', {'fn_name': fn_name, 'fn_args': fn_args}, sanitize=True))

    post_build = (_build_await_post_build() if fn_name == 'await_agents'
                  else _build_spawn_post_build() if fn_name == 'spawn_agents'
                  else None)

    return simple_call(
        task, fn_name, fn_args, rn, round_entry, tc_id,
        executor=_run_swarm,
        source='Swarm', badge=badge, module_tag='Swarm',
        post_build=post_build,
    )


def _build_spawn_post_build():
    def _post_build(meta, tool_content, _fn_args):
        if not isinstance(tool_content, str):
            return
        receipt = _rust_bridge.call(
            'handlers.extract_spawn_launch_receipt',
            {'tool_content': tool_content}, sanitize=True)
        if receipt is not None:
            meta['swarmLaunchReceipt'] = receipt
    return _post_build


def _build_await_post_build():
    """Return a post_build hook that rewrites the await_agents result badge."""
    import json as _json

    def _post_build(meta, tool_content, _fn_args):
        try:
            data = _json.loads(tool_content) if isinstance(tool_content, str) else tool_content
        except (ValueError, TypeError) as e:
            logger.debug('[Swarm] await_agents result not JSON, keeping default badge: %s', e)
            return
        if not isinstance(data, dict):
            return
        updates = _rust_bridge.call(
            'handlers.compute_await_post_build', {'data': data}, sanitize=True
        )
        if isinstance(updates, dict):
            meta.update(updates)

    return _post_build
