"""Shared task-owned orchestration intent and catalog request metadata (Rust-backed)."""
import copy
from lib.log import get_logger
from lib.tasks_pkg.orchestrator._rust_bridge import call as _rust_call

logger = get_logger(__name__)


def attach_tool_request_metadata(task, body, messages, tool_list, *, model, round_num, tid):
    from lib.tasks_pkg.coordinator_policy import coordinator_scope
    _coordinator = coordinator_scope(task)
    from lib.tasks_pkg.delegate_mode import delegate_mode_active
    _delegate = not _coordinator and delegate_mode_active(task)
    _tools_this_round = tool_list
    task['_ptc_local'] = None
    task['_toolOrchestration'] = None
    try:
        from lib.context_experiment_flags import normalize_context_experiment_flags
        _experiment_flags = normalize_context_experiment_flags(task.get('config') or {})
        body['_gpt56_breakpoint_mode'] = _experiment_flags['cache']['gpt56BreakpointMode']
        body['_tool_search_mode'] = _experiment_flags['tools']['toolSearch']
        body['_tool_schema_budget_tokens'] = int(_experiment_flags['tools']['schemaBudgetTokens'] or 0)
        _responses_flags = _experiment_flags['responses']
        _orchestration_flags = _experiment_flags['orchestration']
        from lib.tasks_pkg.invocation import is_child_invocation
        if is_child_invocation(task) and task.get('_invocationConversationToolPolicy') is None:
            _orchestration_flags = {**_orchestration_flags, 'multiAgent': 'disabled'}
        body['_responses_transport'] = _responses_flags['transport']
        body['_reasoning_mode'] = _responses_flags['reasoningMode']
        body['_text_verbosity'] = _responses_flags['verbosity']
        body['_image_detail'] = _responses_flags['imageDetail']
        from lib.tasks_pkg.tool_orchestration_policy import resolve_tool_orchestration
        from lib.tools.programmatic import ACTIVE_PROGRAMMATIC_MODES
        _requested_programmatic = (
            'off' if _coordinator or _delegate
            else _experiment_flags['tools']['programmaticCalling'])
        _requested_multi_agent = (
            'disabled' if _coordinator else _orchestration_flags['multiAgent'])
        _latched_optimization = (
            task.get('_toolOrchestrationPromptLatch')
            or (task.get('config') or {}).get('_modelReplayToolLatch'))
        if (isinstance(_latched_optimization, dict) and not _coordinator
                and _latched_optimization.get('programmaticRequestedMode') == _requested_programmatic
                and (not _delegate or _latched_optimization.get('multiAgent') == _requested_multi_agent)):
            _optimization = copy.deepcopy(_latched_optimization)
            _optimization['round'] = int(round_num)
            task['_toolOrchestrationPromptLatch'] = copy.deepcopy(_latched_optimization)
        else:
            _optimization = resolve_tool_orchestration(
                requested_programmatic=_requested_programmatic,
                requested_programmatic_exposure=_experiment_flags['tools']['programmaticExposure'],
                requested_multi_agent=_requested_multi_agent,
                messages=messages, tools=_tools_this_round, round_num=round_num,
                model=model, policy_version=_orchestration_flags['policy'])
            task['_toolOrchestrationPromptLatch'] = copy.deepcopy(_optimization)

        _decision_history = task.get('_toolOrchestrationDecisions')
        if not isinstance(_decision_history, list):
            _decision_history = []
            task['_toolOrchestrationDecisions'] = _decision_history
        applied = _rust_call('orchestrator.apply_tool_orchestration_decision', {
            'optimization': _optimization,
            'active_programmatic_modes': sorted(ACTIVE_PROGRAMMATIC_MODES),
            'delegate': bool(_delegate),
            'round_num': int(round_num),
            'decision_history': _decision_history,
        })
        body.update(applied['body_updates'])
        task['_ptc_local'] = applied['ptc_local']
        task['_toolOrchestration'] = dict(applied['optimization'])
        _decision_history[:] = applied['decision_history']
        body['_tool_orchestration_decision_sink'] = _decision_history[int(applied['sink_index'])]
    except Exception as e:
        logger.warning('[Task %s] context experiment flag lookup failed: %s',
                       tid, e, exc_info=True)
        if _coordinator:
            raise
    body['_frontend_selected_tool_names'] = list(task.get('_frontendSelectedToolNames') or [])
    body['_required_direct_tool_names'] = list(task.get('_requiredDirectToolNames') or [])
    body['_tool_namespace_by_name'] = dict(task.get('_toolNamespaceByName') or {})
    _executable_tool_catalog = task.get('_executable_tool_catalog')
    body['_executable_tool_catalog'] = list(
        _tools_this_round or []
        if not isinstance(_executable_tool_catalog, list)
        else _executable_tool_catalog)
    body['_tool_wire_catalog'] = list(_tools_this_round or [])
    body['_wire_tool_rows'] = task.setdefault('_wireToolRows', {})
    from lib.llm.request import WIRE_MESSAGE_ROWS_KEY
    body[WIRE_MESSAGE_ROWS_KEY] = task.setdefault('_wireMessageRows', {})
    body['_tool_discovery_policy_by_name'] = dict(task.get('_toolDiscoveryPolicyByName') or {})
    _tool_search_catalog_size = task.get('_toolSearchCatalogSize')
    body['_tool_search_catalog_size'] = int(
        len(body['_executable_tool_catalog'])
        if _tool_search_catalog_size is None else _tool_search_catalog_size)
    body['_tool_searchable_count'] = int(task.get('_toolSearchableCount') or 0)
    body['_tool_search_mode'] = str(task.get('_toolSearchMode') or body.get('_tool_search_mode') or 'local')
    body['_tool_search_fail_open'] = bool(task.get('_tool_search_fail_open'))
    body['_soft_revoked_wire_tool_names'] = list(task.get('_softRevokedWireToolNames') or [])
    body['_keep_gateway_on_wire'] = bool(task.get('_keepGatewayOnWire'))
