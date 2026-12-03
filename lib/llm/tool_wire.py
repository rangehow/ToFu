"""Shared final tool visibility projection before caching/protocol translation.

project_tool_wire mutates one request copy using the existing task catalog,
selected route capabilities and orchestration decisions. It grants no execution
rights, performs no HTTP/storage work, and preserves transport diagnostics.
"""
from dataclasses import dataclass

from lib.llm._rust_bridge import call as _rust_call
from lib.log import get_logger
from lib.provider.gateway_profiles import gateway_trait

logger = get_logger(__name__)

_DISCOVERY_PAIR = frozenset({'search_tools', 'execute'})


def provider_tool_name(tool):
    if not isinstance(tool, dict):
        return ''
    function = tool.get('function')
    if isinstance(function, dict):
        return str(function.get('name') or '')
    return str(tool.get('name') or '')


_provider_tool_name = provider_tool_name


def mark_execute_freeform(tools, *, inference_profile, api_protocol, oauth=''):
    """Mark only an already-visible execute on an explicitly supported route."""
    if not isinstance(tools, list):
        return tools
    from lib.llm.route_features import route_feature
    enabled = route_feature(inference_profile, 'responses_custom_tool',
                            protocol=api_protocol, oauth=oauth or '') is True
    entries = []
    for tool in tools:
        fn = tool.get('function') if isinstance(tool, dict) else None
        if isinstance(fn, dict):
            entries.append({
                "name": fn.get('name') if isinstance(fn.get('name'), str) else '',
                "has_freeform": 'x-tofu-freeform' in fn,
                "freeform_is_true": fn.get('x-tofu-freeform') is True,
            })
        else:
            entries.append(None)
    ops = _rust_call("tool_wire_mark_execute_freeform_plan", {
        "entries": entries, "enabled": enabled,
    })
    if not ops:
        return tools
    result = list(tools)
    for op in ops:
        idx = op["index"]
        tool = result[idx]
        fn = tool['function']
        if op["action"] == "add":
            result[idx] = {**tool, 'function': {**fn, 'x-tofu-freeform': True}}
        else:
            result[idx] = {**tool, 'function': {k: v for k, v in fn.items()
                                                if k != 'x-tofu-freeform'}}
    return result


def provider_tool_name_budget_bytes(*, api_protocol, base_url, model):
    """Return the selected route's tool-name byte budget; 0 means none."""
    if api_protocol != 'anthropic':
        return 0
    budget = gateway_trait('anthropic_claude_tool_name_budget_bytes', base_url=base_url)
    if not budget:
        return 0
    from lib.model_info import is_claude
    return budget if is_claude(model) else 0


def tool_name_bytes(tools):
    """Joined provider-visible tool-name size, counted as sum(len(name) + 1)."""
    if not isinstance(tools, list):
        return 0
    return int(_rust_call("tool_wire_name_bytes", {
        "names": [_provider_tool_name(t) for t in tools],
    }))


def _hides_a_name(tools, *, budget_bytes, floor):
    """Whether fitting ``tools`` to the budget must hide a name outside ``floor``."""
    if not isinstance(tools, list):
        return False
    return bool(_rust_call("tool_wire_hides_a_name", {
        "names": [_provider_tool_name(t) for t in tools],
        "budget_bytes": int(budget_bytes or 0),
        "floor": list(floor),
    }))


def fit_tool_name_budget(tools, *, budget_bytes, required_names):
    """Hide the longest optional names until the joined names fit the budget."""
    res = _rust_call("tool_wire_fit_budget_indices", {
        "names": [_provider_tool_name(t) for t in tools],
        "budget_bytes": int(budget_bytes or 0),
        "required_names": list(required_names),
    })
    if not res["changed"]:
        return tools
    return [tools[index] for index in res["indices"]]


@dataclass(frozen=True, slots=True)
class ToolWireProjection:
    budget_compacted_names: object
    budget_dropped_names: object
    executable_catalog: object
    final_schema_budget: object
    multi_agent_backend: object
    ptc_backend: object
    tool_search_backend: object
    tool_name_budget_bytes: int


def project_tool_wire(body, *, api_protocol, base_url='', oauth='', log_prefix='',
        responses_profile='compatible', inference_profile=None, activity_sink=None):
    _responses_feature_profile = responses_profile
    _route_inference_profile = inference_profile
    _request_activity_sink = activity_sink
    # Resolve discovery at the last common boundary before cache markers and
    # protocol translation.  Authorization continues to use the task-owned
    # executable catalog in the dispatch pipeline; this only controls what the
    # model sees on the wire.
    from lib.tools.gateway import preserve_background_wire_tools
    from lib.tools.direct_wire import (
        declared_direct_names, live_direct_names, preserve_direct_wire_tools)
    from lib.tools.poll import BACKGROUND_TOOL_NAMES
    _executable_catalog = body.get('_executable_tool_catalog')
    _background_authority = (
        _executable_catalog if isinstance(_executable_catalog, list)
        else body.get('tools') if isinstance(body.get('tools'), list) else [])
    _background_names = {
        _provider_tool_name(tool) for tool in _background_authority
        if _provider_tool_name(tool) in BACKGROUND_TOOL_NAMES
    }
    _direct_declarations = declared_direct_names(body.get('_required_direct_tool_names'))
    _choice = body.get('tool_choice')
    _choice_function = _choice.get('function') if isinstance(_choice, dict) else None
    if isinstance(_choice_function, dict) and _choice_function.get('name'):
        # A named choice needs its exact live schema even when discovery or
        # routing hid it. The authority intersection below prevents re-grants.
        _direct_declarations.add(str(_choice_function['name']))
    from lib.tools.mcp_exposure import (
        is_mcp_tool_name, withholds_mcp_tools, without_mcp_names, without_mcp_tools)
    # MCP tools are search-only (lib/tools/mcp_exposure.py): no declaration,
    # pin or named choice restores one from authority onto the wire. A choice
    # naming one would dangle, so the model chooses (and searches) instead.
    _direct_declarations = set(without_mcp_names(_direct_declarations))
    if (isinstance(_executable_catalog, list) and isinstance(_choice_function, dict)
            and is_mcp_tool_name(_choice_function.get('name'))):
        body.pop('tool_choice', None)
    _direct_names = live_direct_names(_background_authority, _direct_declarations)
    _protected_names = _background_names | _direct_names
    if _protected_names:
        # Discovery must not defer controls for live handles. Pins
        # derive only from task authority, never search or an old projection.
        body['_frontend_selected_tool_names'] = sorted(
            set(body.get('_frontend_selected_tool_names') or ())
            | _protected_names)
        body['_tool_discovery_policy_by_name'] = {
            **(body.get('_tool_discovery_policy_by_name') or {}),
            **{name: 'eager' for name in _protected_names},
        }
    _tool_search_backend = ''
    _required_direct_names: set[str] = set(_direct_names)
    _name_budget = provider_tool_name_budget_bytes(
        api_protocol=api_protocol, base_url=base_url,
        model=body.get('model') or '')
    if isinstance(_executable_catalog, list):
        from lib.tools.gateway import (
            CODE_CORE_DIRECT_TOOL_NAMES,
            GATEWAY_TOOL_NAMES,
            full_wire_tools,
            local_wire_tools,
            resolve_tool_search_backend,
        )
        if body.get('_tool_search_fail_open'):
            _tool_search_backend = 'full'
        else:
            _tool_search_backend = resolve_tool_search_backend(
                body.get('_tool_search_mode') or 'local')
        body['_resolved_tool_search_backend'] = _tool_search_backend
        _pins = list(body.get('_frontend_selected_tool_names') or ())
        _pin_set = {str(name) for name in _pins}
        _schema_budget = int(body.get('_tool_schema_budget_tokens') or 0)

        # Execution authority and prompt visibility are intentionally distinct.
        # The former remains live so an enabled tool can be called by name even
        # when it was not searched; the latter is this round's model-visible
        # projection and is the normal source for provider tool schemas.
        _stable_wire_catalog = body.get('_tool_wire_catalog')
        if isinstance(_stable_wire_catalog, list):
            _wire_catalog = list(_stable_wire_catalog)
        else:
            # Direct boundary callers derive visibility from the same
            # canonical authority when no narrower wire projection exists.
            _wire_catalog = [tool for tool in _executable_catalog
                             if isinstance(tool, dict)]
        if _tool_search_backend == 'full' and body.get(
                '_tool_search_fail_open'):
            # A local retrieval failure is the one intentional exception: make
            # the executable directory visible so availability wins over cache.
            _wire_catalog = [tool for tool in _executable_catalog
                             if isinstance(tool, dict)]
        # MCP tools are search-only whatever the source of this round's
        # visibility; execute_tools reaches them through authority.
        _wire_catalog = without_mcp_tools(_wire_catalog)
        _wire_catalog = preserve_background_wire_tools(
            _wire_catalog, authority_catalog=_background_authority)
        _wire_catalog = preserve_direct_wire_tools(
            _wire_catalog, authority_catalog=_background_authority,
            declared=_direct_declarations)
        _wire_names = {
            str(((tool.get('function') or {}).get('name')
                 if isinstance(tool.get('function'), dict)
                 else tool.get('name')) or '')
            for tool in _wire_catalog if isinstance(tool, dict)
        }
        _code_specific_floor = CODE_CORE_DIRECT_TOOL_NAMES - {'read_files'}
        if _wire_names & _code_specific_floor:
            _required_direct_names.update(
                CODE_CORE_DIRECT_TOOL_NAMES & _wire_names)
        if _tool_search_backend == 'local':
            body['tools'] = local_wire_tools(
                _wire_catalog,
                discovery_policy_by_name=body.get(
                    '_tool_discovery_policy_by_name'),
                discovery_catalog_size=body.get(
                    '_tool_search_catalog_size'),
                searchable_count=body.get('_tool_searchable_count'),
                include_search=True,
                schema_budget_tokens=_schema_budget,
                model=body.get('model') or '',
                priority_names=_pin_set,
                required_names=_required_direct_names,
                # PTC and multi-agent projection still follow. Reserve any
                # needed discovery gateway now, but fit exactly once below.
                apply_schema_budget=False,
                # Withheld MCP tools (or a frozen conversation wire that already
                # carried search_tools/execute) have no other path than discovery.
                keep_discovery=(
                    bool(body.get('_keep_gateway_on_wire'))
                    or withholds_mcp_tools(_executable_catalog, _wire_catalog)
                    or _hides_a_name(
                        _wire_catalog, budget_bytes=_name_budget,
                        floor=(_required_direct_names | GATEWAY_TOOL_NAMES
                               | BACKGROUND_TOOL_NAMES))),
                on_tool_isolated=_request_activity_sink)
        else:
            # ``off`` gets the full catalog, without a discovery primitive.
            body['tools'] = full_wire_tools(_wire_catalog)
        body['_frontend_selected_tool_names'] = _pins

    # Programmatic Tool Calling: resolve the per-request backend at the same
    # last common boundary (mirrors the Tool Search dual-backend precedent).
    # ``off`` leaves the wire untouched; ``native_openai`` lets the Responses
    # converter attach the hosted-only fields; ``local`` projects the
    # JavaScript gateway (JSON batches after per-task authoring failures or
    # the explicit batch tier). Hosted protocol support never proves
    # proficiency on a different fallback route.
    from lib.tools.programmatic import (
        ACTIVE_PROGRAMMATIC_MODES,
        local_programmatic_tool_names,
        programmatic_tier,
        resolve_programmatic_backend,
    )
    _requested_ptc = str(
        body.get('_programmatic_tool_calling') or 'off').strip().lower()
    _local_ptc_present = bool(local_programmatic_tool_names(
        _executable_catalog if isinstance(_executable_catalog, list)
        else body.get('tools')))
    if (body.get('_force_local_programmatic')
            and _requested_ptc in ACTIVE_PROGRAMMATIC_MODES
            and _local_ptc_present):
        # Nested local-Swarm workers and a retry after an explicit native-field
        # rejection keep the program inside the application. This preserves
        # one authority/catalog and avoids nesting provider continuations.
        _ptc_backend = 'local'
    else:
        _ptc_backend = resolve_programmatic_backend(
            _requested_ptc,
            protocol=api_protocol, model=body.get('model') or '',
            responses_profile=_responses_feature_profile,
            base_url=base_url or '', oauth=oauth or '',
            eligible_present=bool(body.get('_programmatic_eligible_tools')),
            local_present=_local_ptc_present,
            inference_profile=_route_inference_profile)
    body['_resolved_programmatic_backend'] = _ptc_backend
    _orchestration_sink = body.get('_tool_orchestration_decision_sink')
    _programmatic_exposure = str(
        body.get('_programmatic_exposure') or 'additive').strip().lower()
    _record_orchestration_v2_evidence = (
        isinstance(_orchestration_sink, dict)
        and body.get('_tool_orchestration_policy_version')
        == 'tool-orchestration/v2')
    if isinstance(_orchestration_sink, dict):
        _orchestration_sink['programmaticBackend'] = _ptc_backend
        if '_programmatic_exposure' in body:
            _orchestration_sink['programmaticExposure'] = (
                _programmatic_exposure)
            _visible_names = {
                str((tool.get('function') or {}).get('name') or '')
                for tool in (body.get('tools') or ())
                if isinstance(tool, dict)
                and isinstance(tool.get('function'), dict)
            }
            _orchestration_sink['programmaticHiddenDirectToolCount'] = (
                len(_visible_names - {'execute', 'execute_tools'} - BACKGROUND_TOOL_NAMES)
                if (_ptc_backend == 'local'
                    and _programmatic_exposure == 'gateway_only')
                else 0)
        if _record_orchestration_v2_evidence and _ptc_backend != 'off':
            from lib.orchestration.adoption import (
                record_orchestration_projection)
            record_orchestration_projection(
                _orchestration_sink,
                lane='programmatic', backend=_ptc_backend)
    if _ptc_backend == 'local' and isinstance(body.get('tools'), list):
        from lib.tools.gateway import ptc_local_wire_tools
        _local_tier = programmatic_tier(requested=_requested_ptc)
        if body.get('_programmatic_tier') == 'batch':
            _local_tier = 'batch'
        body['_programmatic_tier'] = _local_tier
        if isinstance(_orchestration_sink, dict):
            _orchestration_sink['programmaticTier'] = _local_tier
        body['tools'] = ptc_local_wire_tools(
            body['tools'], tier=_local_tier,
            eligible=body.get('_programmatic_eligible_tools') or (),
            exposure=_programmatic_exposure,
            projection_evidence=_orchestration_sink,
            required_direct_names=_required_direct_names,
            model=body.get('model') or '')
        # MCP tools are search-only, so a program-tier gateway alone would not
        # advertise the stable calls gateway the search-only contract names
        # (``execute_tools``). Keep it alongside the program action only when
        # MCP tools are withheld; ordinary programmatic turns stay single-gateway.
        if isinstance(_executable_catalog, list) and isinstance(body.get('tools'), list):
            from lib.tools.mcp_exposure import withholds_mcp_tools
            if withholds_mcp_tools(_executable_catalog, _wire_catalog):
                _gateway_names = {
                    str((tool.get('function') or {}).get('name') or '')
                    for tool in body['tools'] if isinstance(tool, dict)
                }
                if 'execute_tools' not in _gateway_names:
                    from lib.tools.gateway import execute_tools_schema
                    body['tools'].append(execute_tools_schema(include_program=False))
        if isinstance(_orchestration_sink, dict) and _programmatic_exposure == 'code_api':
            _after_names = {str((tool.get('function') or {}).get('name') or '')
                            for tool in body['tools'] if isinstance(tool, dict)}
            _orchestration_sink['programmaticHiddenDirectToolCount'] = len(
                _visible_names - _after_names - BACKGROUND_TOOL_NAMES - {'execute', 'execute_program', 'execute_tools', 'search_tools'})

    # Multi-agent is an independent control plane.  Resolve it after PTC so
    # both lanes may be active in one request: local models see execute_tools
    # plus a read-only spawn_agents projection, while public GPT-5.6 Responses
    # receives the two native extensions together.  Native projection removes
    # spawn_agents from the visible surface to avoid offering two competing
    # control planes; execution authority remains task-owned and unchanged.
    from lib.swarm.routing import (
        ACTIVE_MULTI_AGENT_MODES,
        catalog_has_spawn_agents,
        project_multi_agent_wire_tools,
        resolve_multi_agent_backend,
    )
    _multi_agent_authority_catalog = (
        _executable_catalog if isinstance(_executable_catalog, list)
        else body.get('tools') if isinstance(body.get('tools'), list)
        else [])
    _local_swarm_available = catalog_has_spawn_agents(
        _multi_agent_authority_catalog)
    if (body.get('_force_local_multi_agent')
            and str(body.get('_multi_agent_mode') or '').lower()
            in ACTIVE_MULTI_AGENT_MODES):
        _multi_agent_backend = (
            'local_swarm' if _local_swarm_available else 'off')
    else:
        _multi_agent_backend = resolve_multi_agent_backend(
            body.get('_multi_agent_mode') or 'off',
            protocol=api_protocol, model=body.get('model') or '',
            responses_profile=_responses_feature_profile,
            base_url=base_url or '', oauth=oauth or '',
            local_swarm_available=_local_swarm_available,
            inference_profile=_route_inference_profile)
    body['_resolved_multi_agent_backend'] = _multi_agent_backend
    if isinstance(_orchestration_sink, dict):
        _orchestration_sink['multiAgentBackend'] = _multi_agent_backend
        if (_record_orchestration_v2_evidence
                and _multi_agent_backend != 'off'):
            from lib.orchestration.adoption import (
                record_orchestration_projection)
            record_orchestration_projection(
                _orchestration_sink,
                lane='multi_agent', backend=_multi_agent_backend)
    if isinstance(body.get('tools'), list):
        body['tools'] = project_multi_agent_wire_tools(
            body['tools'], authority_catalog=_multi_agent_authority_catalog,
            backend=_multi_agent_backend,
            programmatic_workers=(
                _ptc_backend in ('local', 'native_openai')))

    # Recover lifecycle controls after every visibility projection, but never
    # re-grant a control removed from the live catalog (e.g. read-only kill).
    if isinstance(body.get('tools'), list) or _background_names:
        body['tools'] = preserve_background_wire_tools(
            body.get('tools'), authority_catalog=_background_authority)
    if isinstance(body.get('tools'), list) or _direct_names:
        body['tools'] = preserve_direct_wire_tools(
            body.get('tools'), authority_catalog=_background_authority,
            declared=_direct_declarations)

    # PTC and Multi-agent may append schemas after Tool Search projection. Fit
    # an explicit, model-neutral local cost target exactly once at this final
    # common projection boundary.
    _final_schema_budget = int(body.get('_tool_schema_budget_tokens') or 0)
    _budget_dropped_names: list[str] = []
    _budget_compacted_names: list[str] = []
    _required_names = set(_required_direct_names)
    if _multi_agent_backend != 'off':
        # Protect the launch and any directly exposed result schema from
        # budget eviction; registry-deferred result recovery stays hidden. Unified
        # poll/kill are already a mandatory budget floor when authorized;
        # never pull the replay-only await_agents into a new wire surface.
        from lib.swarm.tools import (
            GET_AGENT_RESULT_TOOL, SPAWN_AGENTS_TOOL)
        _required_names.update(
            _provider_tool_name(tool)
            for tool in (SPAWN_AGENTS_TOOL, GET_AGENT_RESULT_TOOL))
    if (_final_schema_budget and _tool_search_backend == 'local'
            and isinstance(body.get('tools'), list)):
        from lib.tools.gateway import fit_tool_schema_budget
        _before_budget = {
            _provider_tool_name(tool): tool for tool in body['tools']
            if _provider_tool_name(tool)
        }
        _priority_names = set(body.get('_frontend_selected_tool_names') or ())
        body['tools'] = fit_tool_schema_budget(
            body['tools'], budget_tokens=_final_schema_budget,
            model=body.get('model') or '', priority_names=_priority_names,
            required_names=_required_names,
            on_tool_isolated=_request_activity_sink)
        _after_budget = {
            _provider_tool_name(tool): tool for tool in body['tools']
            if _provider_tool_name(tool)
        }
        _budget_dropped_names = [
            name for name in _before_budget if name not in _after_budget]
        _budget_compacted_names = [
            name for name, schema in _before_budget.items()
            if name in _after_budget and _after_budget[name] != schema]

    # A route's tool-name byte budget is a provider constraint, not a cost
    # target. Hide names only while search_tools/execute_tools stay on the
    # wire, so every hidden tool remains discoverable and executable.
    from lib.tools.gateway import GATEWAY_TOOL_NAMES
    _name_floor = _required_names | GATEWAY_TOOL_NAMES | BACKGROUND_TOOL_NAMES
    _named_wire = body.get('tools')
    if (_name_budget and isinstance(_named_wire, list)
            and _DISCOVERY_PAIR <= set(map(_provider_tool_name, _named_wire))):
        _fitted = fit_tool_name_budget(
            _named_wire, budget_bytes=_name_budget, required_names=_name_floor)
        if _fitted is not _named_wire:
            _kept_names = set(map(_provider_tool_name, _fitted))
            _hidden_names = [name for name in map(_provider_tool_name, _named_wire)
                             if name not in _kept_names]
            _budget_dropped_names.extend(_hidden_names)
            logger.info(
                '%s [ToolWire] tool-name budget %d bytes hid %d tool(s) '
                'behind search_tools: %s', log_prefix, _name_budget,
                len(_hidden_names), ','.join(_hidden_names))
            body['tools'] = _fitted
    if _name_budget and isinstance(body.get('tools'), list):
        # Hiding needs a discovery path: an explicit Tool Search ``off`` (or a
        # catalog without search_tools/execute_tools) keeps every tool direct,
        # and required names are never hidden. Such a request still goes out,
        # but this route will not reuse its prompt cache, so say so per request.
        _sent_name_bytes = tool_name_bytes(body['tools'])
        if _sent_name_bytes > _name_budget:
            logger.warning(
                '%s [ToolWire] tool-name budget %d bytes NOT met: %d bytes '
                'sent (%s); this route will not reuse its prompt cache for '
                'this request', log_prefix, _name_budget, _sent_name_bytes,
                'no search_tools/execute_tools discovery path, Tool '
                f'Search backend={_tool_search_backend or "none"}'
                if _hides_a_name(body['tools'], budget_bytes=_name_budget,
                                 floor=_name_floor)
                else 'required direct tools alone exceed it')

    # Wire-contract invariant at the LAST common boundary: whatever shape the
    # tools array arrived in (registry assembly, latched catalogs, headless
    # custom tools, rescue re-dispatch), every element that reaches a provider
    # is an object with a usable name, and function tools carry
    # ``type='function'``.  A single ``None`` used to crash
    # ``add_cache_breakpoints`` (2026-08-19 task c9aba5d0 FATAL) and 400
    # Gemini ("'tools' array element to be an object"); a missing ``type``
    # 400s kimi ("unknown tool type: ").  Clean arrays pass through by
    # identity, so the prompt-cache hot path is untouched.
    #
    # The surface is settled around it, reusing the task's previous rows
    # wherever a schema is interchangeable with them: unchanged schemas keep
    # their identity across rounds, so preflight verdicts, detachment and
    # per-round encodes, counts and digests memoize on the rows
    # (settled_rows.rows_memo). A preflight repair is settled afterwards.
    if isinstance(body.get('tools'), list):
        body['tools'] = mark_execute_freeform(
            body['tools'], inference_profile=_route_inference_profile,
            api_protocol=api_protocol, oauth=oauth)
        # On verified official OpenAI Responses routes, mask soft-revoked frozen
        # wire tools using native `allowed_tools` so the top-level tools prefix
        # stays byte-identical while the decoder cannot emit revoked calls.
        _soft_revoked = body.get('_soft_revoked_wire_tool_names')
        if _soft_revoked and api_protocol == 'responses':
            from lib.llm.route_features import route_feature
            _supports_allowed = (
                route_feature(_route_inference_profile, 'responses_allowed_tools',
                              protocol=api_protocol, oauth=oauth or '') is True
                or (_route_inference_profile is None
                    and _responses_feature_profile == 'official')
            )
            if _supports_allowed:
                _allowed_choice = _rust_call('tool_wire_compute_allowed_tools_choice', {
                    'wire_names': [_provider_tool_name(t) for t in body['tools']],
                    'soft_revoked': list(_soft_revoked),
                    'existing_choice': body.get('tool_choice'),
                    'route_supports_allowed_tools': True,
                })
                if _allowed_choice is not None:
                    body['tool_choice'] = _allowed_choice
    _wire_rows = body.get('_wire_tool_rows')
    if not isinstance(_wire_rows, dict):
        _wire_rows = None
    _settle_wire_rows(body, _wire_rows)
    if isinstance(body.get('tools'), list):
        from lib.tools.gateway import preflight_wire_tool_body
        _settled_tools = body['tools']
        preflight_wire_tool_body(
            body, log_prefix=log_prefix,
            on_tool_isolated=_request_activity_sink)
        if body.get('tools') is not _settled_tools:
            _settle_wire_rows(body, _wire_rows)

    return ToolWireProjection(_budget_compacted_names, _budget_dropped_names, _executable_catalog, _final_schema_budget, _multi_agent_backend, _ptc_backend, _tool_search_backend, _name_budget)


def _settle_wire_rows(body, wire_rows):
    if wire_rows is None or not isinstance(body.get('tools'), list):
        return
    from lib.conversation_sync.settled_rows import settle_items
    body['tools'] = wire_rows['tools'] = settle_items(
        body['tools'], previous=wire_rows.get('tools'))
