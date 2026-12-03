"""Shared task tool preparation for chat, coordinators and child invocations.

Role adapters supply capability/discovery policy. assemble_round_tools binds
execution contracts and prepares the startup admission schema through the same
gateway projector for every role. Returned candidates remain available to the
final provider projection; discovery never changes execution authority.
"""

from __future__ import annotations

from lib.log import get_logger
from lib.tasks_pkg.model_config import _assemble_tool_list
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call


logger = get_logger(__name__)


def _disable_tools_for_turn(task) -> None:
    """Clear every tool authority/projection field for a text-only turn."""

    task.pop('_rootToolAssemblyConfig', None)
    task.pop('_rootMcpToolNames', None)
    task.pop('_rootMcpPendingServers', None)
    task['_tool_gateway_names'] = []
    task['_tool_schema'] = []
    task['_toolInitialVisibleNames'] = []
    task['_executable_tool_catalog'] = []
    task['_requiredDirectToolNames'] = []
    task['_toolExecutionScope'] = 'available'
    task['_toolDiscoveryPolicyByName'] = {}
    task['_toolSearchCatalogSize'] = 0
    task['_toolSearchableCount'] = 0
    task['_toolSearchMode'] = 'off'
    task['_toolScriptSafeByName'] = {}
    task['_executableToolNamespaceByName'] = {}
    task['_executableToolSearchTextByName'] = {}
    task['_toolContractDocumentsByName'] = {}
    task['_frontendSelectedToolNames'] = []
    task['_toolNamespaceByName'] = {}
    task['_disabledTools'] = []
    task['_disabledCatalogToolNames'] = []
    task['_disabledToolRuleByName'] = {}
    task['_planBlockedToolNames'] = []
    task['_softRevokedWireToolNames'] = []
    task['_deferredAddedToolNames'] = []
    task['_keepGatewayOnWire'] = False
    task['_toolPrefixPreserved'] = False
    task.pop('_toolLifecycleBaseline', None)
    task.pop('_toolExposureTelemetry', None)


def attach_gateway_contract_documents(task, search_mode: str) -> bool:
    """Add contracts for the stable local gateway tools added after config.

    Registry-backed documents are assembled in model config. The local
    ``search_tools`` / ``execute_tools`` schemas are injected later at the
    provider boundary, so their execution contracts must be compiled at the
    same boundary or validation correctly fails closed on every gateway call.
    Returns whether the gateway documents were attached; ``False`` tells the
    caller to continue this otherwise valid turn without any tools.
    """
    from lib.tools.contracts import compile_execution_contract_documents
    from lib.tools.gateway import (
        execute_program_schema, execute_tools_schema, gateway_tool_schemas,
    )

    from lib.tools.programmatic import ACTIVE_PROGRAMMATIC_MODES, programmatic_tier
    from lib.context_experiment_flags import normalize_context_experiment_flags
    # Compatibility clients use config.tools for schema lists. The common
    # normalizer separates those declarations from request policy settings.
    settings = normalize_context_experiment_flags(task.get('config'))['tools']
    mode = settings['programmaticCalling']
    include_program = (mode in ACTIVE_PROGRAMMATIC_MODES
                       and programmatic_tier(requested=mode) == 'program')

    from lib.tasks_pkg.coordinator_policy import coordinator_scope
    from lib.tasks_pkg.delegate_mode import delegate_mode_active
    if coordinator_scope(task) or delegate_mode_active(task):
        include_program = False
    schemas = gateway_tool_schemas(
        include_search=search_mode != 'off', include_execute=True,
        include_program_action=include_program)
    # Historical call names are admitted for replay, not reintroduced on the
    # model wire. Program policy is still enforced by the shared handler.
    compatibility_schemas = [execute_tools_schema()]
    if include_program:
        compatibility_schemas.append(execute_program_schema())
    # The gateway surface and the compatibility aliases can name the same
    # schema (``execute_tools``); compile each wire contract once.
    seen_names: set[str] = set()
    unique_schemas: list[dict] = []
    for schema in [*schemas, *compatibility_schemas]:
        name = str((schema.get('function') or {}).get('name') or '')
        if name and name in seen_names:
            continue
        if name:
            seen_names.add(name)
        unique_schemas.append(schema)
    schemas = unique_schemas
    task['_tool_gateway_names'] = [schema['function']['name']
                                   for schema in schemas]

    try:
        gateway_documents = compile_execution_contract_documents(
            schemas,
            namespace='gateway',
        )
    except Exception as error:
        # These documents and schemas are derived request metadata, not the
        # authority itself. Never advertise an unvalidated gateway, but do not
        # abort an otherwise valid text turn either: the caller disables every
        # tool for this turn, which is fail-closed for side effects and
        # fail-soft for the main orchestration flow.
        task['_tool_gateway_names'] = []
        logger.error(
            '[ToolAssembly] gateway contract compilation failed; disabling '
            'tools for this turn and continuing text-only: %s',
            error, exc_info=True)
        return False
    task.setdefault('_toolContractDocumentsByName', {}).update(gateway_documents)
    return True


def project_dispatch_file_tools(profile):
    """Canonical file declarations narrowed to one files-mode dispatch profile."""
    from lib.tools.registry import project_dispatch_tool_schemas
    schemas = project_dispatch_tool_schemas(profile['tools'])
    return _rust_call('orchestrator.project_dispatch_file_tools', {
        'schemas': schemas,
        'read_paths': list(profile['readPaths']),
        'write_paths': list(profile['writePaths']),
    })


def _child_tool_inputs(task):
    """A child's frozen tools, documents and policy, told its own delivery.

    A child invocation borrows its parent's conversation without owning a turn
    there, so no command completion is pushed to it and it may create neither
    a timer continuation nor a ``current`` schedule
    (lib.tasks_pkg.conversation_delivery). Its tool surface must say so before
    any later projection.
    """
    from lib.tasks_pkg.conversation_delivery import conversation_delivery_available
    tools = list(task['_invocationTools'])
    documents = task.get('_invocationToolContracts')
    policy = task.get('_invocationConversationToolPolicy')
    if conversation_delivery_available(task):
        return tools, documents, policy
    from lib.scheduler.tool_defs import schedule_tools_without_current_conversation
    from lib.swarm.routing import is_leaf_worker
    from lib.tools.background_guidance import (
        project_leaf_worker_documents, project_leaf_worker_tools,
        project_pull_only_completion_documents, project_pull_only_completion_tools)
    # The same catalog the poll/kill handler reads as _executable_tool_catalog.
    leaf = is_leaf_worker(task, (policy or {}).get('_executableToolCatalog', tools))

    def project_tools(catalog):
        catalog = schedule_tools_without_current_conversation(
            project_pull_only_completion_tools(catalog),
            reason="this agent owns no turn in its parent's conversation")
        return project_leaf_worker_tools(catalog) if leaf else catalog

    def project_documents(documents_by_name):
        documents_by_name = project_pull_only_completion_documents(documents_by_name)
        if leaf:
            documents_by_name = project_leaf_worker_documents(documents_by_name)
        if not isinstance(documents_by_name, dict):
            return documents_by_name
        return {name: document for name, document in documents_by_name.items()
                if name != 'timer_create'}

    if policy is not None:
        policy = dict(policy)
        for key, project in (('_executableToolCatalog', project_tools),
                             ('_toolContractDocumentsByName', project_documents)):
            if key in policy:
                policy[key] = project(policy[key])
    return project_tools(tools), project_documents(documents), policy


def assemble_round_tools(cfg, task, mcfg):
    """Assemble this turn's tool schema.

    ``cfg`` / ``task`` / ``mcfg`` are positional carriers (mcfg is the
    resolved model-config dict from Section 1). Returns the 2-tuple
    ``(tool_list, has_real_tools)``. Wire visibility remains stable for the
    entire turn. Root MCP authority refreshes before each request within the
    initial capability ceiling, independently of the frozen declarations:
    the MCP names assembled now, plus every tool of a server the owner had
    enabled but that was not connected yet (a restarted execution host runs
    Turns while its MCP auto-connect is still starting servers).
    """
    result = _assemble_round_tools(cfg, task, mcfg)
    if '_rootToolAssemblyConfig' in task:
        from lib.mcp.types import parse_namespaced_name
        assembled = {(parse_namespaced_name(name) or ('',))[0] for name in task['_rootMcpToolNames']}
        task['_rootMcpPendingServers'] = [
            server for server in _owner_enabled_mcp_servers(cfg, task) if server not in assembled]
    return result


_OWNER_ENABLED_MCP_SERVERS_KEY = '_ownerEnabledMcpServers'


def _owner_enabled_mcp_servers(cfg, task):
    """The MCP servers the owner enabled for this Turn, read once per Turn.

    A shadow assembly (``refresh_root_mcp_authority``) copies the task and so
    reuses the Turn's read.
    """
    if _OWNER_ENABLED_MCP_SERVERS_KEY not in task:
        task[_OWNER_ENABLED_MCP_SERVERS_KEY] = _read_owner_enabled_mcp_servers(cfg)
    return list(task[_OWNER_ENABLED_MCP_SERVERS_KEY])


def _read_owner_enabled_mcp_servers(cfg):
    owner = int(cfg.get('userId') or cfg.get('_turnOwnerUserId') or 0)
    if owner < 1 or not cfg.get('mcpEnabled', True):
        return []
    from lib.mcp.config import load_mcp_config
    try:
        config = load_mcp_config(user_id=owner)
    except Exception as error:
        # No ceiling beyond the assembled names: unreadable configuration
        # never grants a server.
        logger.warning('[ToolAssembly] owner MCP configuration unreadable; '
                       'late-connecting servers stay unavailable this turn: %s',
                       type(error).__name__)
        return []
    return sorted(server for server, row in config.items()
                  if isinstance(row, dict) and row.get('enabled', True))


def _assemble_round_tools(cfg, task, mcfg):
    from lib.tasks_pkg.execution_profile import is_third_party_text
    if is_third_party_text(task):
        # Third-party text is answered by a plain model reply, whatever the config.
        _disable_tools_for_turn(task)
        return [], False
    from lib.project_dispatch.admission import is_dispatch_task, validate_task, repository_for, profile_for
    if is_dispatch_task(task):
        binding = validate_task(task)
        assignment = repository_for(binding).read(binding['assignmentId'])
        profile = profile_for(assignment)
        if profile['mode'] not in ('project', 'coordinator'):
            _disable_tools_for_turn(task)
            if profile['mode'] == 'consult':
                return [], False
            from lib.tools.contracts import compile_execution_contract_documents
            schemas = project_dispatch_file_tools(profile)
            documents = compile_execution_contract_documents(schemas, namespace='project')
            task['_tool_schema'] = schemas
            task['_executable_tool_catalog'] = schemas
            task['_requiredDirectToolNames'] = [tool['function']['name'] for tool in schemas]
            task['_toolContractDocumentsByName'] = documents
            task['_executableToolNamespaceByName'] = {name: 'project' for name in profile['tools']}
            return schemas, bool(schemas)
    from lib.tasks_pkg.invocation import is_child_invocation
    if is_child_invocation(task):
        # The scheduler already intersected role and parent capabilities.
        # Empty means no authority, never auto-assemble the root inventory.
        from lib.tools.contracts import compile_execution_contract_documents
        tools, documents, conversation_policy = _child_tool_inputs(task)
        _disable_tools_for_turn(task)
        # The child's authority keeps its MCP tools; only search reaches them.
        from lib.tools.mcp_exposure import without_mcp_tools
        if conversation_policy is not None:
            return _apply_assembled_tool_policy(
                {**cfg, **conversation_policy}, task, without_mcp_tools(tools),
                bool(tools))
        if not tools:
            return [], False
        contracts = compile_execution_contract_documents(
            tools, authoritative_documents_by_name=documents,
            namespace='invocation')
        discovery = task.get('_invocationToolDiscoveryPolicy') or {}
        return _apply_assembled_tool_policy({**cfg, **discovery,
            '_executableToolCatalog': tools,
            '_toolContractDocumentsByName': contracts,
            '_toolScriptSafeByName': task.get('_invocationToolScriptSafeByName') or {},
        }, task, without_mcp_tools(tools), bool(tools))

    from lib.tasks_pkg.delegate_mode import DELEGATION_VIEW_KEY
    # Each assembly decides the delegate surface afresh from this config.
    task.pop(DELEGATION_VIEW_KEY, None)
    try:
        from lib.tasks_pkg.conversation_delivery import (
            conversation_delivery_available, has_no_saved_conversation)
        from lib.tasks_pkg.coordinator_policy import coordinator_scope
        coordinator = coordinator_scope(task, mcfg['project_path'])
        tool_list, has_real_tools = _assemble_tool_list(
            cfg, mcfg['project_path'], mcfg['project_enabled'], task['id'],
            mcfg['search_mode'], mcfg['search_enabled'],
            mcfg['fetch_enabled'],
            mcfg['code_exec_enabled'], mcfg['browser_enabled'],
            mcfg['desktop_enabled'],
            image_gen_enabled=mcfg['image_gen_enabled'],
            human_guidance_enabled=mcfg.get('human_guidance_enabled', False),
            scheduler_enabled=mcfg.get('scheduler_enabled', False),
            messages=task['messages'],
            # Headless messages carry a client job label, not a durable
            # conversation declaration authority. Preserve task-only MCP
            # selection even when that label happens to name a stored row.
            conv_id=('' if task.get('_inline_messages') or task.get('_transientRuntime')
                     else task.get('convId', '')),
            no_saved_conversation=has_no_saved_conversation(task),
            completion_delivery=conversation_delivery_available(task),
            # One role decision per Turn, from the conversation's binding.
            # Dispatch grants keep their own storage-free validation branch.
            coordinator_scope=coordinator,
            coordinator_scope_known=not is_dispatch_task(task),
        )
        if coordinator:
            from lib.project_dispatch.delegation import capture_worker_policy
            # Workers are granted the owner's enabled servers even when this
            # Turn started before they connected (a restarted execution host).
            capture_worker_policy(task, cfg, cfg.get('_executableToolCatalog') or tool_list, mcfg['model'],
                                  enabled_mcp_servers=_owner_enabled_mcp_servers(cfg, task))
            from lib.tasks_pkg.coordinator_policy import (
                coordinator_tool_settings, prepare_coordinator_tool_surface)
            if not is_dispatch_task(task):
                # Admission already fixed a continuation's settings to its grant's.
                # Re-normalizing them drifts from the grant whenever a flag value
                # is retired, and the grant fence then stops the continuation.
                cfg['tools'] = coordinator_tool_settings(cfg)
            tool_list = prepare_coordinator_tool_surface(task, cfg, tool_list, mcfg['project_path'])
            has_real_tools = bool(tool_list)
    except Exception as error:
        from lib.agent_core.tool_errors import MCPDeclarationError
        from lib.tools.registry import ToolSpecSelectionError
        if isinstance(error, (MCPDeclarationError, ToolSpecSelectionError)):
            # Durable identity and explicit task policy are not schema caches.
            # Text-only would silently replace the requested execution contract.
            _disable_tools_for_turn(task)
            raise
        # Other schemas/lookup metadata are a derived projection. A broken
        # registry/plugin must never gain execution
        # authority, but it also need not prevent the model from answering in
        # plain text. Clear every task-owned authority field because assembly
        # may have failed after producing only part of the projection.
        logger.error(
            '[ToolAssembly] registry assembly failed; disabling tools for '
            'this turn and continuing text-only: %s',
            error, exc_info=True)
        _disable_tools_for_turn(task)
        return [], False

    if is_dispatch_task(task):
        from lib.project_dispatch.scope import WORKSPACE_SUBMIT_TOOL, granted_tools
        from lib.scheduler.tool_defs import ROLE_SCHEDULER_TOOL_NAMES
        # A continuation's grant admits its role's catalog, which the role surface above
        # already projected: it keeps its request Turn's tools and wire (docs/ROUTER.md R15).
        allowed = granted_tools(profile, assignment=assignment)
        # ``GrantedTools`` admits every tool of a granted MCP server through
        # ``__contains__``; materialize those names for the pure-Rust filter,
        # which sees only an explicit list.
        allowed_names = set(allowed)
        mcp_servers = frozenset(getattr(allowed, 'mcp_servers', ()) or ())
        if mcp_servers:
            from lib.mcp.types import parse_namespaced_name
            candidates = {
                str((tool.get('function') or {}).get('name') or '')
                for tool in [*(tool_list or ()), *(cfg.get('_executableToolCatalog') or ()),
                             *(cfg.get('_mcpAllowedToolCatalog') or ())]
                if isinstance(tool, dict)
            }
            allowed_names |= {
                name for name in candidates
                if name and (parse_namespaced_name(name) or ('',))[0] in mcp_servers
            }
        # A scheduler name or the workspace submit a Worker's grant admits without listing
        # it (derived for grants frozen before) is executable but not direct: search_tools/
        # execute_tools reach it, and the frozen grant's wire, name budget and prompt prefix stay.
        unlisted = ((ROLE_SCHEDULER_TOOL_NAMES | {WORKSPACE_SUBMIT_TOOL}) - set(profile['tools'])
                    if profile['mode'] == 'project' else frozenset())
        map_keys = ('_toolContractDocumentsByName', '_toolNamespaceByName',
                    '_executableToolNamespaceByName', '_toolDiscoveryPolicyByName',
                    '_toolScriptSafeByName', '_executableToolSearchTextByName')
        filtered = _rust_call('orchestrator.filter_dispatch_grant_tools', {
            'allowed': sorted(allowed_names),
            'unlisted': sorted(unlisted),
            'tool_list': tool_list,
            'executable_catalog': cfg.get('_executableToolCatalog', []),
            'required_direct': cfg.get('_requiredDirectToolNames', []),
            'maps': {k: cfg.get(k) or {} for k in map_keys},
        })
        tool_list = filtered['tool_list']
        cfg['_executableToolCatalog'] = filtered['executable_catalog']
        for key in map_keys:
            cfg[key] = filtered['maps'][key]
        cfg['_requiredDirectToolNames'] = filtered['required_direct']
        has_real_tools = bool(tool_list)
    scheduler_role = None
    if coordinator:
        from lib.router.policy import is_router_scope
        scheduler_role = 'router' if is_router_scope(coordinator) else 'coordinator'
    elif is_dispatch_task(task) and profile['mode'] == 'project':
        scheduler_role = 'worker'
    if scheduler_role:
        # A project role schedules only Coordinator wakes under its own grant
        # (lib.scheduler.authority); its ceiling above already admitted the names.
        from lib.scheduler.tool_defs import project_role_scheduler_surface
        tool_list = project_role_scheduler_surface(cfg, tool_list, role=scheduler_role)
    result = _apply_assembled_tool_policy(cfg, task, tool_list, has_real_tools)
    from lib.tasks_pkg.delegate_mode import (
        delegate_mode_enabled, delegation_tool_catalog, narrow_root_to_delegate_surface,
    )
    if (result[1] and not coordinator and not is_dispatch_task(task)
            and delegate_mode_enabled(cfg)):
        narrowed = narrow_root_to_delegate_surface(
            cfg, task, result[0], _apply_assembled_tool_policy)
        if narrowed is not None:
            result = narrowed

    if not result[1]:
        task.pop('_rootToolAssemblyConfig', None)
        task.pop('_rootMcpToolNames', None)
        task.pop('_rootMcpPendingServers', None)
        return result
    task['_rootToolAssemblyConfig'] = dict(mcfg)

    # Delegate Mode keeps MCP authority only in the delegation view; refresh
    # follows that view so workers still receive late-connecting servers.
    task['_rootMcpToolNames'] = sorted({
        str((tool.get('function') or {}).get('name') or '')
        for tool in [*(tool_list or []),
                     *(task.get('_executable_tool_catalog') or []),
                     *delegation_tool_catalog(task)]
        if str((tool.get('function') or {}).get('name') or '').startswith('mcp__')})
    return result


def refresh_root_mcp_authority(task):
    """Refresh live grants for the root's existing MCP surface, never its wire.

    Startup can precede asynchronous MCP connection. Reuse ordinary assembly
    on detached carriers so plan/selection/owner policy still decides grants;
    a dispatched Worker's or Coordinator's assembly also intersects its grant.
    Child authority is an immutable parent intersection, not a root inventory.
    """
    from lib.tasks_pkg.invocation import is_child_invocation
    from lib.mcp.types import parse_namespaced_name
    mcfg = task.get('_rootToolAssemblyConfig')
    if not isinstance(mcfg, dict) or is_child_invocation(task):
        return

    def name(tool):
        return str((tool.get('function') or {}).get('name') or '')

    names = set(task.get('_rootMcpToolNames') or [])
    pending = set(task.get('_rootMcpPendingServers') or [])
    if not names and not pending:
        return

    def eligible(tool_name):
        return tool_name in names or (
            parse_namespaced_name(tool_name) or ('',))[0] in pending

    cfg = dict(task.get('config') or {})
    shadow = dict(task, config=cfg)
    _assemble_round_tools(cfg, shadow, mcfg)
    from lib.tasks_pkg.delegate_mode import DELEGATION_VIEW_KEY, delegate_mode_active
    target, source = task, shadow
    if delegate_mode_active(task):
        # The narrowed root owns no MCP tools; refresh what workers inherit.
        target = task[DELEGATION_VIEW_KEY].get('task')
        source = (shadow.get(DELEGATION_VIEW_KEY) or {}).get('task')
        if not isinstance(target, dict) or not isinstance(source, dict):
            return
    from lib.tools.gateway import is_tool_disabled
    disabled_rules = list(target.get('_disabledTools') or ())
    source_ns = source.get('_executableToolNamespaceByName') or {}
    original = target.get('_executable_tool_catalog') or []
    refreshed = [
        tool for tool in source.get('_executable_tool_catalog', [])
        if eligible(name(tool))
        and not (disabled_rules and is_tool_disabled(
            name(tool), str(source_ns.get(name(tool)) or ''), disabled_rules))
    ]
    live_names = {name(tool) for tool in refreshed}
    # Publish the complete catalog + associated policy projection before any
    # request/streaming ingestion begins. Nothing below adds wire declarations.
    updates = {'_executable_tool_catalog': [
        tool for tool in original if not name(tool).startswith('mcp__')] + refreshed}
    for key in ('_toolContractDocumentsByName', '_executableToolNamespaceByName',
                '_executableToolSearchTextByName', '_toolScriptSafeByName'):
        updates[key] = {key_name: value for key_name, value in (target.get(key) or {}).items()
                        if not key_name.startswith('mcp__')}
        updates[key].update({key_name: value for key_name, value in (source.get(key) or {}).items()
                             if key_name in live_names})
    # Discovery policies/counts belong to the frozen provider surface. Removing
    # an unavailable tool's searchable policy would default it to eager on wire.
    # Search/execution still intersect these hints with the live catalog.
    target.update(updates)


def _apply_assembled_tool_policy(cfg, task, tool_list, has_real_tools):
    """Prepare one ordinary authority/gateway projection from assembled facts."""
    _executable_catalog = cfg.get('_executableToolCatalog')
    task['_executable_tool_catalog'] = list(
        tool_list or []
        if not isinstance(_executable_catalog, list)
        else _executable_catalog)
    task['_toolExecutionScope'] = str(
        cfg.get('_toolExecutionScope') or 'available')
    task['_toolDiscoveryPolicyByName'] = dict(
        cfg.get('_toolDiscoveryPolicyByName') or {})
    task['_requiredDirectToolNames'] = list(
        cfg.get('_requiredDirectToolNames') or [])
    _catalog_size = cfg.get('_toolSearchCatalogSize')
    task['_toolSearchCatalogSize'] = int(
        len(task['_executable_tool_catalog'])
        if _catalog_size is None else _catalog_size)
    task['_toolSearchableCount'] = int(
        cfg.get('_toolSearchableCount') or 0)
    task['_toolSearchMode'] = str(cfg.get('_toolSearchMode') or '')
    task['_toolScriptSafeByName'] = dict(
        cfg.get('_toolScriptSafeByName') or {})
    task['_executableToolNamespaceByName'] = dict(
        cfg.get('_executableToolNamespaceByName') or
        cfg.get('_toolNamespaceByName') or {})
    task['_executableToolSearchTextByName'] = dict(
        cfg.get('_executableToolSearchTextByName') or {})
    task['_toolContractDocumentsByName'] = dict(
        cfg.get('_toolContractDocumentsByName') or {})
    from lib.context_experiment_flags import normalize_context_experiment_flags
    _search_mode = (task['_toolSearchMode']
                    or normalize_context_experiment_flags(
                        cfg)['tools']['toolSearch'])
    if _search_mode != 'off':
        # A stored child policy may still carry the retired ``auto`` or
        # ``native``; the wire boundary resolves both to local discovery, so
        # the admission estimate must use that same surface.
        _search_mode = 'local'
    # Provider-boundary strategy decides whether the stable gateway schema is
    # visible. Admission remains task-owned: every nested name is resolved
    # against the immutable executable catalog and enters the ordinary
    # approval / hook / executor pipeline. A derived contract defect must not
    # advertise a gateway that rejects every call, but it also must not abort
    # an otherwise valid text turn. Disable all tools for this turn: closed for
    # side effects, soft for the main orchestration flow.
    if not attach_gateway_contract_documents(task, _search_mode):
        _disable_tools_for_turn(task)
        return [], False
    if isinstance(cfg.get('_toolExposureTelemetry'), dict):
        task['_toolExposureTelemetry'] = dict(cfg['_toolExposureTelemetry'])
    task['_frontendSelectedToolNames'] = list(
        cfg.get('_frontendSelectedToolNames') or [])
    task['_toolNamespaceByName'] = dict(
        cfg.get('_toolNamespaceByName') or {})
    task['_disabledTools'] = list(cfg.get('_disabledTools') or [])
    task['_disabledCatalogToolNames'] = list(cfg.get('_disabledCatalogToolNames') or [])
    task['_disabledToolRuleByName'] = dict(cfg.get('_disabledToolRuleByName') or {})
    task['_planBlockedToolNames'] = list(cfg.get('_planBlockedToolNames') or [])
    task['_softRevokedWireToolNames'] = list(cfg.get('_softRevokedWireToolNames') or [])
    task['_deferredAddedToolNames'] = list(cfg.get('_deferredAddedToolNames') or [])
    task['_keepGatewayOnWire'] = bool(cfg.get('_keepGatewayOnWire'))
    task['_toolPrefixPreserved'] = bool(cfg.get('_toolPrefixPreserved'))
    task['_toolLifecycleBaseline'] = (
        dict(cfg['_toolLifecycleBaseline'])
        if isinstance(cfg.get('_toolLifecycleBaseline'), dict) else None
    )
    tool_list = _prepare_initial_tool_surface(cfg, task, tool_list, _search_mode)
    telemetry = task.get('_toolExposureTelemetry')
    if isinstance(telemetry, dict) and isinstance(task.get('_tool_schema'), list):
        telemetry['exposed'] = len(task['_tool_schema'])
    return tool_list, has_real_tools


def _prepare_initial_tool_surface(cfg, task, tool_list, search_mode):
    """Keep provider candidates separate from the pre-route admission estimate.

    Local discovery compacts the estimate before a provider has been selected.
    Retaining the candidates lets the final shared wire boundary re-project
    them (fail-open, live controls, pins), where admission checks the actual
    routed request again.
    """
    from lib.context_experiment_flags import normalize_context_experiment_flags
    from lib.llm.tool_wire import provider_tool_name
    from lib.tools.gateway import local_wire_tools
    from lib.tools.mcp_exposure import (
        withholds_mcp_tools, without_mcp_names, without_mcp_tools)

    authority = task['_executable_tool_catalog']
    # MCP tools are search-only (lib/tools/mcp_exposure.py): no candidate,
    # requirement, pin or recorded visibility makes one direct.
    tool_list = without_mcp_tools(tool_list)
    task['_requiredDirectToolNames'] = without_mcp_names(task['_requiredDirectToolNames'])
    task['_frontendSelectedToolNames'] = without_mcp_names(task['_frontendSelectedToolNames'])
    authority_names = set(without_mcp_names(provider_tool_name(tool) for tool in authority))
    required = set(task['_requiredDirectToolNames']) & authority_names
    pins = set(task['_frontendSelectedToolNames']) & authority_names
    initial = cfg.get('_toolInitialVisibleNames')
    if initial is not None:
        allowed = set(initial) | required | pins
        tool_list = [tool for tool in tool_list if provider_tool_name(tool) in allowed]
    visible_names = {provider_tool_name(tool) for tool in tool_list}
    missing = (required | pins) - visible_names
    if missing:
        tool_list = tool_list + [tool for tool in authority if provider_tool_name(tool) in missing]
        visible_names |= missing
    task['_toolInitialVisibleNames'] = sorted(visible_names)
    policies = {**task['_toolDiscoveryPolicyByName'],
                **{name: 'eager' for name in required | pins}}
    # Bind the same effective policy for admission and final wire projection;
    # otherwise a selected searchable tool can disappear on the second pass.
    task['_toolDiscoveryPolicyByName'] = policies
    task['_toolSearchableCount'] = max(task['_toolSearchableCount'], sum(
        policies.get(provider_tool_name(tool)) == 'searchable'
        or provider_tool_name(tool) not in visible_names for tool in authority))
    task['_toolSearchMode'] = search_mode
    # Every round's wire surface is projected from these schemas and never
    # edits them in place: settled (deep-immutable, byte-identical) rows keep
    # their identity through request detachment, so per-round schema
    # encodes, counts and digests memoize on them instead of repeating.
    from lib.conversation_sync.settled_rows import settle_items
    tool_list = settle_items(tool_list)
    task['_tool_schema'] = tool_list
    if (authority or task.get('_keepGatewayOnWire')) and search_mode == 'local':
        flags = normalize_context_experiment_flags(cfg)['tools']
        task['_tool_schema'] = local_wire_tools(
            tool_list, discovery_catalog_size=len(authority),
            searchable_count=task['_toolSearchableCount'],
            discovery_policy_by_name=policies,
            schema_budget_tokens=flags['schemaBudgetTokens'], model=cfg.get('model') or '',
            priority_names=pins, required_names=required,
            keep_discovery=(
                withholds_mcp_tools(authority, tool_list)
                or bool(task.get('_keepGatewayOnWire'))
            ))
    return tool_list
