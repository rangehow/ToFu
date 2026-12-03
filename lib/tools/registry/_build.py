"""lib/tools/registry/_build.py — Built-in tool-spec builders + registration (pure-Rust backed)."""

from __future__ import annotations

from collections.abc import Mapping

from lib.log import get_logger
from lib.tools import _rust_bridge as _bridge
from lib.tools.environment_capabilities import BROWSER, DEVICES, GIT, SHELL  # noqa: F401
from lib.tools.registry._spec import (
    StreamStartPort,
    ToolContext,
    ToolSpec,
    register_tool_spec,
    spec_from_descriptor,
)

logger = get_logger(__name__)


def _build_search(ctx: ToolContext) -> list[dict]:
    from lib.tools.search import build_search_tool, search_tool_for_request
    return [build_search_tool() if ctx.schema_preview else search_tool_for_request()]


def _build_retained_agents(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available:
        return []
    from lib.tools.retained_agents import LIST_AGENTS_TOOL, MANAGE_AGENTS_TOOL
    return [LIST_AGENTS_TOOL, MANAGE_AGENTS_TOOL]


def _build_search_settings(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available:
        return []
    from lib.tools.search import build_update_search_settings_tool
    return [build_update_search_settings_tool()]


def _build_knowledge(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available:
        return []
    from lib.knowledge.tool import build_tool
    return build_tool(ctx)


def _handle_knowledge(*args, **kwargs):
    from lib.knowledge.tool import handle_tool
    return handle_tool(*args, **kwargs)


def _build_fetch(ctx: ToolContext) -> list[dict]:
    from lib.tools.search import build_fetch_url_tool
    return [build_fetch_url_tool()]


def _build_browser_download(ctx: ToolContext) -> list[dict]:
    from lib.tools.search import build_browser_download_url_to_server_tool
    return [build_browser_download_url_to_server_tool()]


def _build_read_files(ctx: ToolContext) -> list[dict]:
    from lib.tools.project import READ_FILES_TOOL
    return [READ_FILES_TOOL]


def _build_inspect_image(ctx: ToolContext) -> list[dict]:
    from lib.tools.image_edit import INSPECT_IMAGE_TOOL
    return [INSPECT_IMAGE_TOOL]


def _build_inspect_video(ctx: ToolContext) -> list[dict]:
    from lib.tools.video_inspect import INSPECT_VIDEO_TOOL
    return [INSPECT_VIDEO_TOOL]


def _build_project_result_meta(tool_name: str, tool_args: dict, tool_content: str) -> dict:
    from lib.tools.meta import build_project_tool_meta
    return build_project_tool_meta(tool_name, tool_args, tool_content)


def project_dispatch_tool_schemas(names) -> list[dict]:
    """Copy canonical file declarations for an already admitted dispatch profile."""
    from copy import deepcopy
    from lib.tools.project import PROJECT_TOOL_EDIT_FILE, PROJECT_TOOL_WRITE_FILE, READ_FILES_TOOL
    return [deepcopy(tool) for tool in (
        READ_FILES_TOOL, PROJECT_TOOL_WRITE_FILE, PROJECT_TOOL_EDIT_FILE,
    ) if tool['function']['name'] in names]


def _build_project_or_code_exec(ctx: ToolContext) -> list[dict]:
    from lib.tools.code_exec import CODE_EXEC_TOOL
    from lib.tools.project import project_tools_for_runtime
    tools = list(project_tools_for_runtime()) if ctx.project_ready else [CODE_EXEC_TOOL]
    if ctx.no_saved_conversation:
        from lib.tools.background_guidance import project_no_saved_conversation_tools
        tools = project_no_saved_conversation_tools(tools)
    elif not ctx.delivers_deferred_completions:
        from lib.tools.background_guidance import project_run_completion_tools
        tools = project_run_completion_tools(tools)
    return tools


def _build_browser(ctx: ToolContext) -> list[dict]:
    from lib.browser.availability import browser_capability_available
    if browser_capability_available(ctx.owner_user_id):
        from lib.browser.advanced import ADVANCED_BROWSER_TOOLS
        from lib.tools.browser import browser_tools
        tools = browser_tools() + list(ADVANCED_BROWSER_TOOLS)
        logger.debug('[Task %s] Browser extension retained — browser tools enabled (%d tools)',
                     ctx.tid, len(tools))
        return tools
    logger.debug('[Task %s] Browser tools unavailable: no registered extension', ctx.tid)
    return []


def _build_desktop(ctx: ToolContext) -> list[dict]:
    from lib.desktop.routing import has_reachable_device
    if ctx.owner_user_id and has_reachable_device(ctx.owner_user_id):
        from lib.desktop_tools import DESKTOP_TOOLS
        logger.debug('[Task %s] 🖥️ Desktop agent connected — %d desktop tools enabled',
                     ctx.tid, len(DESKTOP_TOOLS))
        return list(DESKTOP_TOOLS)
    logger.debug('[Task %s] Desktop tools unavailable: agent not connected', ctx.tid)
    return []


def _build_page_preview(ctx: ToolContext) -> list[dict]:
    if not ctx.project_ready:
        return []
    from lib.tools.browser import BROWSER_TOOL_PREVIEW_PAGE
    logger.debug('[Task %s] Page-preview tool enabled (server-side render)', ctx.tid)
    return [BROWSER_TOOL_PREVIEW_PAGE]


def _build_conv_ref(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available or ctx.current_count <= 0:
        return []
    if ctx.has_conv_ref or (ctx.project_enabled and ctx.project_path):
        from lib.tools.conversation import CONV_REF_TOOLS
        logger.debug('[Task %s] 💬 conv_ref tools enabled (has_conv_ref=%s project=%s)',
                     ctx.tid, ctx.has_conv_ref, bool(ctx.project_enabled and ctx.project_path))
        return list(CONV_REF_TOOLS)
    return []


def _build_project_integration(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available or ctx.current_count <= 0:
        return []
    if ctx.project_enabled and ctx.project_path:
        from lib.conversations.project_messages import TOOLS
        from lib.tools.conversation import INTEGRATION_TOOLS
        return list(INTEGRATION_TOOLS) + list(TOOLS)
    return []


def _start_project_message(task, name, arguments):
    from lib.conversations.project_messages import start_streamed_send
    start_streamed_send(task, name, arguments)


def _settle_project_messages(task):
    from lib.conversations.project_messages import settle_streamed_sends
    settle_streamed_sends(task)


_PROJECT_MESSAGE_STREAM_START = StreamStartPort(
    start=_start_project_message, settle=_settle_project_messages, key_argument='idempotency_key')


def canonical_human_guidance_schema() -> dict:
    from lib.tools.human_guidance import ASK_HUMAN_TOOL
    return ASK_HUMAN_TOOL


def _build_coordinator(ctx: ToolContext) -> list[dict]:
    from lib.project_dispatch.admission import KEY, repository_for
    from lib.tasks_pkg.coordinator_policy import coordinator_scope
    if KEY in ctx.cfg:
        binding = ctx.cfg[KEY]
        row = repository_for(binding).validate(binding)
        if (row['request'].get('profile', {}).get('mode') != 'coordinator'
                or binding['owner'] != ctx.owner_user_id or binding['recipientId'] != ctx.conv_id):
            return []
        from lib.project_dispatch.scope import coordinator_grant_scope
        scope = coordinator_grant_scope(row)
    elif getattr(ctx, 'coordinator_scope_known', False):
        scope = getattr(ctx, 'coordinator_scope', None)
        if not scope:
            return []
    else:
        scope = coordinator_scope({'_userId': ctx.owner_user_id, 'convId': ctx.conv_id,
                                   'config': ctx.cfg}, ctx.project_path) if ctx.owner_user_id else None
        if not scope:
            return []
    from lib.router.policy import is_router_scope
    from lib.router.watchdog.binding import is_watchdog_scope
    from lib.tools.coordinator import COORDINATOR_TOOLS, ROUTER_TOOL_SCHEMAS, WATCHDOG_TOOL_SCHEMAS
    return (list(COORDINATOR_TOOLS)
            + (list(ROUTER_TOOL_SCHEMAS) if is_router_scope(scope) else [])
            + (list(WATCHDOG_TOOL_SCHEMAS) if is_watchdog_scope(scope) else []))


def _start_coordinator_call(task, name, arguments):
    from lib.conversations.coordinator_tools import start_streamed_call
    start_streamed_call(task, name, arguments)


def _settle_coordinator_calls(task):
    from lib.conversations.coordinator_births import BIRTHS_KEY
    if not task.get(BIRTHS_KEY):
        return
    from lib.conversations.coordinator_workers import settle_streamed_delegations
    settle_streamed_delegations(task)


_COORDINATOR_STREAM_START = StreamStartPort(
    start=_start_coordinator_call, settle=_settle_coordinator_calls)


def _build_device_wait(ctx: ToolContext) -> list[dict]:
    if (not ctx.durable_state_available or not ctx.delivers_deferred_completions
            or not ctx.owner_user_id or not ctx.conv_id):
        return []
    router = any((tool.get('function') or {}).get('name') == 'delegate_project_work'
                 for tool in ctx.executable_tool_catalog)
    if not (bool(ctx.cfg.get('convDesktopEnabled')) or ctx.project_remote or router):
        return []
    from lib.desktop.device_waits import AWAIT_DEVICE_TOOL
    return [AWAIT_DEVICE_TOOL]


_DESKTOP_TOOL_NAMES = frozenset({
    'desktop_list_files', 'desktop_read_file', 'desktop_write_file',
    'desktop_open_file', 'desktop_open_app', 'desktop_run_command',
    'desktop_screenshot', 'desktop_gui_action', 'desktop_clipboard',
    'desktop_system_info',
})


def _build_channels(ctx: ToolContext) -> list[dict]:
    if (not ctx.durable_state_available or ctx.no_saved_conversation
            or not ctx.owner_user_id or not ctx.conv_id):
        return []
    from lib.channels.tools import visible_tools
    return visible_tools(ctx.owner_user_id, ctx.conv_id, ctx.project_path or '')


def _build_human_guidance(ctx: ToolContext) -> list[dict]:
    if ctx.current_count > 0:
        logger.debug('[Task %s] 🙋 Human guidance (ask_human) tool available', ctx.tid)
        return [canonical_human_guidance_schema()]
    return []


def _build_memory(ctx: ToolContext) -> list[dict]:
    if (not ctx.durable_state_available or ctx.lean or not ctx.has_base_tools
            or not bool(ctx.cfg.get('memoryEnabled', True))):
        return []
    from copy import deepcopy
    from lib.memory.tools import ALL_MEMORY_TOOLS
    return deepcopy(ALL_MEMORY_TOOLS)


def _build_skills(ctx: ToolContext) -> list[dict]:
    if ctx.lean or (not ctx.has_base_tools and not ctx.cfg.get('skillSelection')):
        return []
    from lib.skills import SKILL_READ_TOOLS
    return list(SKILL_READ_TOOLS)


def _build_skill_install(ctx: ToolContext) -> list[dict]:
    if ctx.lean or not ctx.has_base_tools:
        return []
    from lib.skills import SKILL_INSTALL_TOOLS
    return list(SKILL_INSTALL_TOOLS)


def _build_todo(ctx: ToolContext) -> list[dict]:
    if ctx.lean or not ctx.has_base_tools:
        return []
    from lib.tools.todo import TODO_WRITE_TOOL
    return [TODO_WRITE_TOOL]


def _build_scheduler(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available or ctx.lean or not ctx.has_base_tools:
        return []
    from lib.scheduler.tool_defs import SCHEDULER_TOOLS
    logger.debug('[Task %s] ⏰ Scheduler tools enabled (%d tools)', ctx.tid, len(SCHEDULER_TOOLS))
    tools = [tool for tool in SCHEDULER_TOOLS if tool['function']['name'] != 'timer_create']
    if not ctx.delivers_deferred_completions:
        from lib.scheduler.tool_defs import schedule_tools_without_current_conversation
        tools = schedule_tools_without_current_conversation(
            tools, reason=('this request has no saved conversation'
                           if ctx.no_saved_conversation else
                           'this task has no conversation of its own'))
    return tools


def _build_timer_watcher(ctx: ToolContext) -> list[dict]:
    if (not ctx.durable_state_available or not ctx.delivers_deferred_completions
            or ctx.lean or not ctx.has_base_tools):
        return []
    from lib.scheduler.tool_defs import TIMER_TOOL_CREATE
    return [TIMER_TOOL_CREATE]


def _build_tool_effect_inspection(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available or not ctx.conv_id:
        return []
    from lib.tools.tool_effect_inspection import TOOL_EFFECT_INSPECTION
    return [TOOL_EFFECT_INSPECTION.provider_schema()]


def _build_tool_result_artifacts(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available:
        return []
    from lib.context_experiment_flags import normalize_context_experiment_flags
    if normalize_context_experiment_flags(ctx.cfg)['tools']['resultEnvelope'] != 'v2':
        return []
    from lib.tools.tool_result_artifacts import build_tool_result_artifact_tools
    return build_tool_result_artifact_tools()


def _build_working_facts(ctx: ToolContext) -> list[dict]:
    if not ctx.durable_state_available:
        return []
    from lib.tools.working_facts import WORKING_FACT_CONTRACTS
    return [contract.provider_schema() for contract in WORKING_FACT_CONTRACTS]


def _handle_working_facts(*args, **kwargs):
    from lib.tasks_pkg.handlers.working_facts import handle_working_facts
    return handle_working_facts(*args, **kwargs)


def _build_swarm(ctx: ToolContext) -> list[dict]:
    from lib.swarm.message_contract import GET_AGENT_MESSAGES_TOOL, SEND_AGENT_MESSAGE_TOOL
    from lib.swarm.tools import GET_AGENT_RESULT_TOOL, SPAWN_AGENTS_TOOL
    from lib.tasks_pkg.approval_delegate import SET_APPROVAL_DELEGATE_TOOL
    logger.debug('[Task %s] 🐝 Async swarm enabled — spawn_agents / get_agent_result (project_enabled=%s)',
                 ctx.tid, ctx.project_enabled)
    return [SPAWN_AGENTS_TOOL, GET_AGENT_RESULT_TOOL,
            SET_APPROVAL_DELEGATE_TOOL, SEND_AGENT_MESSAGE_TOOL, GET_AGENT_MESSAGES_TOOL]


def _build_background(ctx: ToolContext) -> list[dict]:
    from lib.tools.coordinator import COORDINATOR_TOOL_NAMES
    from lib.tools.poll import KILL_TOOL, POLL_TOOL, coordinator_poll_tool
    names = {tool.get('function', {}).get('name') for tool in ctx.executable_tool_catalog}
    starts_background = (ctx.project_ready or ctx.code_exec_enabled
                         or ctx.has_base_tools or 'spawn_agents' in names)
    if names & COORDINATOR_TOOL_NAMES:
        return [coordinator_poll_tool()] + ([KILL_TOOL] if starts_background else [])
    if not starts_background:
        return []
    if ctx.no_saved_conversation:
        from lib.tools.background_guidance import project_no_saved_conversation_tools
        return project_no_saved_conversation_tools([POLL_TOOL, KILL_TOOL])
    if not ctx.delivers_deferred_completions:
        from lib.tools.background_guidance import project_run_completion_tools
        return project_run_completion_tools([POLL_TOOL, KILL_TOOL])
    return [POLL_TOOL, KILL_TOOL]


def _mcp_read_only_by_name(tools: list[dict], snapshot) -> dict[str, bool]:
    definitions = {(tool.get('function') or {}).get('name'): tool for tool in tools}
    read_only = {}
    for row in snapshot:
        if not isinstance(row, Mapping):
            continue
        name = row.get('namespaced_name')
        if not isinstance(name, str) or name not in definitions:
            continue
        if name in read_only:
            read_only[name] = False
            continue
        read_only[name] = row.get('read_only_hint') is True and row.get('openai_def') == definitions[name]
    return read_only


def _build_mcp(ctx: ToolContext) -> list[dict]:
    ctx.cfg['_mcpAllowedToolCatalog'] = []
    ctx.cfg['_mcpToolReadOnlyByName'] = {}
    ctx.cfg['_mcpToolSearchTextByName'] = {}
    if ctx.owner_user_id < 1 or not ctx.cfg.get('mcpEnabled', True):
        return []
    try:
        from lib.mcp import get_bridge
        bridge = get_bridge(ctx.owner_user_id)
        if bridge.connected:
            frozen_defs = getattr(bridge, 'get_frozen_openai_tool_defs', None)
            if frozen_defs is not None:
                mcp_tools = list(frozen_defs()[1])
            else:
                from copy import deepcopy
                mcp_tools = deepcopy(bridge.get_openai_tool_defs())
            ctx.cfg['_mcpAllowedToolCatalog'] = mcp_tools
            if mcp_tools:
                try:
                    _fingerprint, snapshot = bridge.get_tool_catalog_projection()
                except AttributeError as exc:
                    logger.debug('[Tools] bridge catalog projection unavailable: %s', exc)
                    try:
                        snapshot = bridge.get_tool_catalog_snapshot()
                    except AttributeError as snapshot_exc:
                        logger.debug('[Tools] bridge catalog snapshot unavailable: %s', snapshot_exc)
                        snapshot = [{
                            'openai_def': tool,
                            'namespaced_name': ((tool.get('function') or {}).get('name') or ''),
                            'meta': {},
                        } for tool in mcp_tools]
                ctx.cfg['_mcpToolReadOnlyByName'] = _mcp_read_only_by_name(mcp_tools, snapshot)
                try:
                    _search_text_by_name = bridge.get_tool_catalog_search_text_projection()
                except AttributeError:
                    from lib.mcp.tool_search import catalog_search_text_by_name
                    _search_text_by_name = catalog_search_text_by_name(snapshot)
                ctx.cfg['_mcpToolSearchTextByName'] = _search_text_by_name
                logger.info('[Task %s] MCP search-only authority: %d tools from %d servers, none on the wire',
                            ctx.tid, len(mcp_tools), bridge.server_count)
    except Exception as exc:
        ctx.cfg['_mcpAllowedToolCatalog'] = []
        ctx.cfg['_mcpToolReadOnlyByName'] = {}
        ctx.cfg['_mcpToolSearchTextByName'] = {}
        logger.warning('[Task %s] MCP catalog unavailable; continuing without MCP tools: %s', ctx.tid, exc)
    return []


def _build_custom(ctx: ToolContext) -> list[dict]:
    schemas = ctx.cfg.get('_customToolSchemas')
    if not schemas or not isinstance(schemas, list):
        return []
    logger.info('[Task %s] 🧩 Custom tools injected: %d', ctx.tid, len(schemas))
    return list(schemas)


_BUILTIN_BUILDERS = {
    'search': _build_search,
    'fetch': _build_fetch,
    'read_files': _build_read_files,
    'inspect_image': _build_inspect_image,
    'project': _build_project_or_code_exec,
    'browser': _build_browser,
    'desktop': _build_desktop,
    'page_preview': _build_page_preview,
    'conv_ref': _build_conv_ref,
    'project_integration': _build_project_integration,
    'coordinator': _build_coordinator,
    'channels': _build_channels,
    'human_guidance': _build_human_guidance,
    'search_settings': _build_search_settings,
    'knowledge': _build_knowledge,
    'browser_download': _build_browser_download,
    'inspect_video': _build_inspect_video,
    'memory': _build_memory,
    'skills': _build_skills,
    'skill_install': _build_skill_install,
    'todo': _build_todo,
    'scheduler': _build_scheduler,
    'timer_watcher': _build_timer_watcher,
    'tool_effect_inspection': _build_tool_effect_inspection,
    'tool_result_artifacts': _build_tool_result_artifacts,
    'working_facts': _build_working_facts,
    'swarm': _build_swarm,
    'mcp': _build_mcp,
    'tool_gateway': lambda _ctx: [],
    'background': _build_background,
    'retained_agents': _build_retained_agents,
    'device_wait': _build_device_wait,
    'custom': _build_custom,
}

_BUILTIN_EXPOSURE_GATES = {
    'search': lambda ctx: ctx.search_mode in ('single', 'multi'),
    'fetch': lambda ctx: ctx.fetch_enabled or ctx.search_enabled,
    'project': lambda ctx: ctx.project_ready or ctx.code_exec_enabled,
    'browser': lambda ctx: ctx.browser_enabled,
    'desktop': lambda ctx: ctx.desktop_enabled,
    'human_guidance': lambda ctx: ctx.human_guidance_enabled,
    'search_settings': lambda ctx: ctx.cfg.get('searchSettingsEnabled') is True,
    'browser_download': lambda ctx: (
        ctx.fetch_enabled or ctx.search_enabled
        or ctx.search_mode in ('single', 'multi') or ctx.browser_enabled
    ),
    'retained_agents': lambda ctx: ctx.durable_state_available,
}


def build_builtin_specs() -> list[ToolSpec]:
    """Register the built-in tool specs in canonical (cache-stable) order."""
    from lib.tools.rich_response import build_spec as build_rich_spec
    from lib.tools.tool_effect_inspection import TOOL_EFFECT_INSPECTION
    from lib.tools.tool_result_artifacts import TOOL_RESULT_ARTIFACT_CONTRACTS
    from lib.tools.working_facts import WORKING_FACT_CONTRACTS

    descriptors = _bridge.call('registry_builtin_specs', {})
    builtins: list[ToolSpec] = []
    for desc in descriptors:
        key = desc['key']
        if key == 'rich_response':
            builtins.append(build_rich_spec())
            continue
        overrides: dict = {}
        if key in _BUILTIN_EXPOSURE_GATES:
            overrides['exposure_gate'] = _BUILTIN_EXPOSURE_GATES[key]
        if key == 'project':
            overrides['result_meta_builder'] = _build_project_result_meta
        elif key == 'project_integration':
            overrides['stream_start_by_name'] = {'send_project_message': _PROJECT_MESSAGE_STREAM_START}
        elif key == 'coordinator':
            overrides['stream_start_by_name'] = {'delegate_project_work': _COORDINATOR_STREAM_START}
        elif key == 'knowledge':
            overrides['handler'] = _handle_knowledge
        elif key == 'tool_effect_inspection':
            overrides['contracts'] = (TOOL_EFFECT_INSPECTION,)
        elif key == 'tool_result_artifacts':
            overrides['contracts'] = TOOL_RESULT_ARTIFACT_CONTRACTS
        elif key == 'working_facts':
            overrides['contracts'] = WORKING_FACT_CONTRACTS
            overrides['handler'] = _handle_working_facts
        builtins.append(spec_from_descriptor(desc, _BUILTIN_BUILDERS[key], **overrides))
    return builtins


def _register_builtins() -> None:
    """Install the canonical built-in declarations once."""
    for spec in build_builtin_specs():
        register_tool_spec(spec)
