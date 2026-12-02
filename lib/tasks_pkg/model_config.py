# HOT_PATH
"""Model configuration resolution, tool list assembly, and search addendum generation.

Extracted from orchestrator.py to reduce file size and isolate concerns.
"""


from lib.log import get_logger, task_log_tag

logger = get_logger(__name__)

import lib as _lib  # module ref for hot-reload (Settings changes take effect without restart)
from lib.tasks_pkg import _core_rust_bridge as _bridge
from lib.tools.registry import (
    ToolContext, all_specs, assemble_tool_list, resolve_enabled_plugins,
)


_MODEL_CONFIG_KEYS = (
    'chatMode', 'model', 'maxTokens', 'temperature', 'thinkingEnabled',
    'searchMode', 'responseFormat', 'thinkingDepth', 'defaultThinkingDepth',
    'preset', 'effort', 'messages', 'fetchEnabled', 'projectPath',
    'memoryEnabled', 'codeExecEnabled', 'browserEnabled', 'desktopEnabled',
    'imageGenEnabled', 'humanGuidanceEnabled', 'schedulerEnabled',
)


def resolve_max_output_tokens(cfg):
    """Production request budget before model/context transport clamps."""
    val = cfg.get('maxTokens') if isinstance(cfg, dict) else None
    if isinstance(val, bool):
        val = None
    return int(_bridge.call(
        'model_and_replay.resolve_max_output_tokens',
        {'cfg': {'maxTokens': val}},
        sanitize=True,
    ))


def _has_ultrathink_keyword(text: str) -> bool:
    """Check if text contains the 'ultrathink' keyword (case-insensitive)."""
    return bool(_bridge.call('model_and_replay.has_ultrathink_keyword', {'text': str(text)}))


def _extract_latest_user_text(cfg) -> str:
    """Extract the text of the most recent user message from the task config."""
    msgs = cfg.get('messages', []) if isinstance(cfg, dict) else []
    if not msgs:
        return ''
    return str(_bridge.call(
        'model_and_replay.extract_latest_user_text',
        {'cfg': {'messages': msgs}},
        sanitize=True,
    ))


def _memory_scope(cfg):
    """``(memory_enabled, project_path, project_enabled)`` of a chat-mode cfg."""
    project_path = cfg.get('projectPath', '')
    project_enabled = bool(project_path)
    if not project_enabled:
        from lib.desktop.remote import remote_worktree_binding
        project_enabled = remote_worktree_binding(cfg) is not None
    return cfg.get('memoryEnabled', True), project_path, project_enabled


def resolve_memory_scope(cfg):
    """Resolve ``(memory_enabled, project_path, project_enabled)`` as a task does."""
    from lib.tasks_pkg.chat_mode import apply_chat_mode, normalize_chat_mode
    if normalize_chat_mode(cfg) is not None:
        cfg = apply_chat_mode(cfg)
    return _memory_scope(cfg)


def _resolve_model_config(cfg, task_id):
    """Resolve model and features from the task config via pure-Rust engine."""
    tid = task_log_tag(task_id)
    from lib.tasks_pkg.plan_mode import plan_mode_enabled
    plan_mode = bool(plan_mode_enabled(cfg))
    remote_active = False
    if not cfg.get('projectPath', ''):
        from lib.desktop.remote import remote_worktree_binding
        remote_active = remote_worktree_binding(cfg) is not None

    subset = {k: cfg[k] for k in _MODEL_CONFIG_KEYS if k in cfg}
    if isinstance(subset.get('maxTokens'), bool):
        subset['maxTokens'] = None
    defaults = {
        'LLM_MODEL': getattr(_lib, 'LLM_MODEL', '') or '',
        'QWEN_MODEL': getattr(_lib, 'QWEN_MODEL', '') or '',
        'GEMINI_MODEL': getattr(_lib, 'GEMINI_MODEL', '') or '',
        'GEMINI_FLASH_PREVIEW_MODEL': getattr(_lib, 'GEMINI_FLASH_PREVIEW_MODEL', '') or '',
        'MINIMAX_MODEL': getattr(_lib, 'MINIMAX_MODEL', '') or '',
        'DOUBAO_MODEL': getattr(_lib, 'DOUBAO_MODEL', '') or '',
    }
    res = _bridge.call(
        'model_and_replay.resolve_model_config',
        {
            'cfg': subset,
            'defaults': defaults,
            'remote_worktree_active': remote_active,
            'plan_mode': plan_mode,
        },
        sanitize=True,
    )
    if res.get('ultrathink_triggered'):
        logger.info('[Task %s] 🧠 Ultrathink keyword detected — escalating to max depth', tid)
    resolved = res['config']
    # Preserve raw responseFormat object if non-JSON value was passed
    if 'responseFormat' in cfg:
        resolved['response_format'] = cfg.get('responseFormat')
    return resolved


def _assemble_tool_list(cfg, project_path, project_enabled, task_id,
                         search_mode, search_enabled, fetch_enabled,
                         code_exec_enabled, browser_enabled, desktop_enabled,
                         image_gen_enabled=False,
                         human_guidance_enabled=False, scheduler_enabled=False,
                         messages=None, conv_id='', no_saved_conversation=False,
                         completion_delivery=True, coordinator_scope=None,
                         coordinator_scope_known=False):
    """Build the tool_list based on enabled features.

    Returns ``(tool_list, has_real_tools)`` where ``tool_list`` may be ``None``
    if no tools are enabled. Tool availability is not coupled to a round
    budget: a model keeps the same tool surface until it naturally stops.

    **Caller-supplied tools take precedence.** When
    ``cfg['_explicitToolSchemas']`` or ``cfg['tools']`` is a non-empty list
    (set by the embedded runtime or OpenAI/Anthropic compat adapters), the
    auto-derived feature toggles (search/fetch/memory/etc.) are ignored.
    Plan Mode is the deliberate exception: it fail-closes unproven schemas and
    always supplies the canonical ``ask_human`` protocol required for
    within-turn clarification.
    """
    tid = task_log_tag(task_id)
    from lib.tasks_pkg.plan_mode import (
        plan_mode_enabled, plan_mode_filter_tool_schemas,
    )
    _plan_mode = plan_mode_enabled(cfg)
    if _plan_mode:
        # Keep this invariant at the assembly boundary as well as model-config
        # resolution so direct/headless assembly callers cannot lose the
        # within-turn interaction tool by skipping the resolver.
        human_guidance_enabled = True
    explicit_tools = cfg.get('_explicitToolSchemas')
    if not isinstance(explicit_tools, list) or not explicit_tools:
        explicit_tools = cfg.get('tools')
    if isinstance(explicit_tools, list) and explicit_tools:
        from lib.tools.gateway import normalize_disabled_tools
        val = _bridge.call('lifecycle_and_delivery.model_config_validate_explicit_tools', {
            'explicit_tools': explicit_tools,
            'disabled_tools': normalize_disabled_tools(cfg.get('disabledTools')),
        }, sanitize=True)
        for i in val['dropped_indices']:
            logger.warning('[Task %s] dropping malformed tool[%d]: %r', tid, i, explicit_tools[i])
        if val['has_valid_explicit']:
            ok = [explicit_tools[i] for i in val['ok_indices']]
            def _schema_name(tool):
                fn = tool.get('function') or {}
                return str((fn.get('name') if isinstance(fn, dict) else '') or tool.get('name') or '')
            if _plan_mode:
                from lib.tasks_pkg.tool_dispatch._flags import _registry_tool_flags
                ok, dropped = plan_mode_filter_tool_schemas(
                    ok, _registry_tool_flags()[0],
                    owner_user_id=int(cfg.get('userId') or cfg.get('_turnOwnerUserId') or 0))
                if dropped:
                    logger.info('[Task %s] Plan Mode — dropped %d unproven caller-supplied tool schema(s): %s',
                                tid, len(dropped), ', '.join(sorted(dropped)))
                from copy import deepcopy
                from lib.tools.registry import canonical_human_guidance_schema
                ok = [tool for tool in ok if _schema_name(tool) != 'ask_human']
                ok.append(deepcopy(canonical_human_guidance_schema()))
            from lib.tools.contracts import adapt_legacy_tool_contract, compile_execution_contract_documents
            contract_documents, contracted = {}, []
            for tool in ok:
                name = _schema_name(tool)
                if not name:
                    continue
                try:
                    contract_documents[name] = adapt_legacy_tool_contract(
                        tool, namespace=('builtin' if name == 'ask_human' and _plan_mode else 'custom'),
                        permission=('write' if tool.get('write') else 'read'),
                        idempotency=('non_idempotent' if tool.get('write') else 'read_only'),
                    ).search_document()
                except Exception as exc:
                    logger.warning('[Task %s] dropping caller-supplied tool %s: contract compile failed: %s',
                                   tid, name, exc)
                    continue
                custom_document = (cfg.get('_customToolContracts') or {}).get(name)
                if custom_document is not None:
                    contract_documents[name] = custom_document
                contracted.append(tool)
            ok = contracted
            cfg['_toolContractDocumentsByName'] = compile_execution_contract_documents(
                ok, namespace='custom', authoritative_documents_by_name=contract_documents)
            cfg['_executableToolCatalog'] = list(ok)
            cfg.update(_bridge.call('lifecycle_and_delivery.model_config_explicit_authority_maps', {
                'final_names': [_schema_name(tool) for tool in ok if _schema_name(tool)],
                'caller_names': val['caller_names'],
                'plan_mode': bool(_plan_mode),
            }))
            logger.info('[Task %s] using %d explicit/Plan tool(s); auto-derived tools disabled', tid, len(ok))
            return (ok or None), bool(ok)

    # ── Declarative assembly — the per-feature if-ladder now lives as
    #    self-describing ToolSpec objects in lib/tools/registry/.  Native
    #    tools AND third-party plugins (tofu.tools entry points) flow through
    #    the same registry, so adding/removing a tool needs ZERO edits here.
    #    The spec registration order reproduces the cache-stable layout the
    #    old ladder produced.
    # Third-party (tofu.tools entry-point) plugins are gated per request so a
    # plugin installed in a shared multi-tenant process can't leak its tool
    # schema into unrelated callers. Resolved from cfg['plugins'] →
    # TOFU_DEFAULT_TOOL_PLUGINS env → fail-closed (no plugins). See
    # lib/tools/registry/ "Plugin isolation" and docs/contracts/TOOL_PLUGINS.md.
    enabled_plugins = resolve_enabled_plugins(cfg)
    # ``lean`` is a retained seam (is_lean_mode, always False after the air/pro
    # merge) that would drop the always-on capability tools (memory/todo/
    # scheduler). Derived from cfg here so every _assemble_tool_list caller
    # (orchestrator, swarm rehydrate, Flow runner, tests) honors it with
    # no signature change — the chatMode key rides on cfg.
    from lib.tasks_pkg.chat_mode import is_lean_mode, normalize_chat_mode
    _lean = is_lean_mode(normalize_chat_mode(cfg))
    ctx = ToolContext(
        cfg=cfg, task_id=task_id, lean=_lean,
        project_path=project_path, project_enabled=project_enabled,
        search_mode=search_mode, search_enabled=search_enabled,
        fetch_enabled=fetch_enabled, code_exec_enabled=code_exec_enabled,
        browser_enabled=browser_enabled, desktop_enabled=desktop_enabled,
        image_gen_enabled=image_gen_enabled,
        human_guidance_enabled=human_guidance_enabled,
        scheduler_enabled=scheduler_enabled, messages=messages,
        enabled_plugins=enabled_plugins,
        conv_id='' if cfg.get('_storageFreeRuntime') else conv_id,
        no_saved_conversation=no_saved_conversation,
        completion_delivery=completion_delivery,
        coordinator_scope=coordinator_scope,
        coordinator_scope_known=coordinator_scope_known,
        owner_user_id=int(
            cfg.get('userId') or cfg.get('_turnOwnerUserId') or 0),
    )
    tool_list, has_real_tools = assemble_tool_list(ctx)

    # ── Prefix-preserving tool lifecycle (Rust-backed) ──
    # Unifies conversation `disabledTools`, Plan Mode filtering, and frozen
    # conversation wire baselines in one Rust boundary (`reconcile_tool_lifecycle`).
    # On Turn 1 / fresh post-compaction epochs, disabled & Plan-Mode-banned
    # schemas are omitted cleanly from both wire and authority. On Turn 2+ of an
    # owned conversation with a valid `_toolWireBaseline`, existing wire schemas
    # stay frozen in place (soft revocation on wire, hard revocation in
    # executable_tool_catalog) and newly added non-required tools defer behind
    # search_tools/execute — eliminating mid-conversation prompt-cache breaks.
    from lib.context_experiment_flags import normalize_context_experiment_flags
    from lib.tools.gateway import (
        normalize_disabled_tools,
        reconcile_tool_lifecycle,
    )
    _live_tool_search_mode = normalize_context_experiment_flags(
        cfg)['tools']['toolSearch']
    _disabled_tools = normalize_disabled_tools(cfg.get('disabledTools'))
    _plan_banned_names: list[str] = []
    _plan_restricted_schemas: dict[str, dict] = {}
    if _plan_mode and (tool_list or ctx.executable_tool_catalog):
        from lib.tasks_pkg.tool_dispatch._flags import _registry_tool_flags
        _write_names = _registry_tool_flags()[0]
        _plan_kept, _plan_dropped = plan_mode_filter_tool_schemas(
            ctx.executable_tool_catalog, _write_names,
            owner_user_id=ctx.owner_user_id)
        _plan_info = _bridge.call('lifecycle_and_delivery.model_config_plan_restrictions', {
            'plan_kept': list(_plan_kept),
            'plan_dropped': list(_plan_dropped),
        }, sanitize=True)
        _plan_banned_names = list(_plan_info['plan_banned_names'])
        _plan_restricted_schemas = dict(_plan_info['plan_restricted_schemas'])
        if _plan_banned_names:
            logger.info('[Task %s] 🗺️ Plan Mode — restricting %d mutating tool(s): %s',
                        tid, len(_plan_banned_names), ', '.join(_plan_banned_names[:16]))

    _prev_baseline = cfg.get('_toolLifecycleBaseline')
    if (_prev_baseline is None
            and not cfg.get('_storageFreeRuntime')
            and ctx.owner_user_id > 0
            and isinstance(ctx.conv_id, str)
            and ctx.conv_id.strip()):
        from lib.storage.mcp_declarations import read_tool_wire_baseline
        _prev_baseline = read_tool_wire_baseline(
            user_id=ctx.owner_user_id,
            conversation_id=ctx.conv_id,
            compaction_boundary=str(cfg.get('_compactionBoundary') or ''),
        )

    _reconciled = reconcile_tool_lifecycle({
        'authority_catalog': list(ctx.executable_tool_catalog),
        'candidate_wire_tools': list(tool_list or []),
        'namespace_by_name': dict(ctx.tool_namespace_by_name),
        'discovery_policy_by_name': dict(ctx.discovery_policy_by_name),
        'disabled_tools': _disabled_tools,
        'plan_mode': bool(_plan_mode),
        'plan_mode_banned_names': _plan_banned_names,
        'plan_mode_restricted_schemas': _plan_restricted_schemas,
        'required_direct_names': sorted(ctx.direct_wire_tool_names),
        'search_gateway_active': _live_tool_search_mode != 'off',
        'previous_wire_names': (
            list(_prev_baseline.get('wireNames') or [])
            if isinstance(_prev_baseline, dict) else None
        ),
        'previous_wire_has_gateway': (
            bool(_prev_baseline.get('hasGateway'))
            if isinstance(_prev_baseline, dict) else False
        ),
    })
    tool_list = list(_reconciled['wire_tools'])
    ctx.executable_tool_catalog = list(_reconciled['executable_catalog'])
    ctx.discovery_policy_by_name = dict(_reconciled['discovery_policy_by_name'])
    has_real_tools = bool(tool_list) or bool(ctx.executable_tool_catalog)
    cfg['_disabledTools'] = list(_reconciled['disabled_tools'])
    cfg['_disabledCatalogToolNames'] = list(_reconciled['disabled_catalog_names'])
    cfg['_disabledToolRuleByName'] = dict(_reconciled['disabled_rule_by_name'])
    cfg['_planBlockedToolNames'] = list(_reconciled['plan_blocked_names'])
    cfg['_softRevokedWireToolNames'] = list(_reconciled['soft_revoked_wire_names'])
    cfg['_deferredAddedToolNames'] = list(_reconciled['deferred_added_names'])
    cfg['_keepGatewayOnWire'] = bool(_reconciled['keep_gateway_on_wire'])
    cfg['_toolPrefixPreserved'] = bool(_reconciled['prefix_preserved'])
    cfg['_toolLifecycleBaseline'] = _prev_baseline if isinstance(_prev_baseline, dict) else None

    # Preserve the complete task-level execution authority before any routed
    # exposure is applied. Composer exposure toggles never grant authority.
    # Settled like the contract and search maps below: the per-call prefetch
    # identity digests it once per assembly instead of on every tool call.
    from lib.conversation_sync.settled_rows import settle_or_none
    _catalog = list(ctx.executable_tool_catalog)
    cfg['_executableToolCatalog'] = settle_or_none(_catalog) or _catalog
    cfg['_requiredDirectToolNames'] = sorted(ctx.direct_wire_tool_names)
    try:
        cfg['_toolExecutionScope'] = normalize_context_experiment_flags(
            cfg)['tools']['executionScope']
    except Exception as exc:
        logger.debug('[ModelConfig] context experiment flags unavailable: %s', exc)
        cfg['_toolExecutionScope'] = 'available'
    cfg['_toolDiscoveryPolicyByName'] = dict(
        ctx.discovery_policy_by_name)
    cfg['_toolScriptSafeByName'] = dict(ctx.script_safe_by_name)
    cfg['_executableToolNamespaceByName'] = dict(ctx.tool_namespace_by_name)
    # Settled (deep-immutable, byte-identical JSON): readers replace these
    # maps copy-on-write, and per-call identities digest each once per
    # assembly instead of re-encoding them on every tool call.
    for _key, _value in (
            ('_executableToolSearchTextByName', ctx.search_text_by_name),
            ('_toolContractDocumentsByName', ctx.tool_contract_documents_by_name)):
        _value = dict(_value)
        _settled = settle_or_none(_value)
        cfg[_key] = _value if _settled is None else _settled

    # Request-local routing telemetry describes this assembly's live surface.
    try:
        from lib.context_telemetry import stamp_tool_exposure
        _mode = normalize_context_experiment_flags(
            cfg)['tools']['nativeExposure']
        _available = sum(
            len(spec.provides) for spec in all_specs()
            if spec.source == 'builtin')
        _holder: dict = {}
        stamp_tool_exposure(
            _holder, mode=_mode, available=_available,
            exposed=len(tool_list),
            routed_keys=sorted(ctx.routed_spec_keys),
            omitted_keys=sorted(ctx.omitted_spec_keys))
        cfg['_toolExposureTelemetry'] = _holder['_toolExposureTelemetry']
    except Exception as _telemetry_exc:
        logger.debug('[Task %s] tool exposure telemetry skipped: %s',
                     tid, _telemetry_exc)

    cfg.update(_bridge.call('lifecycle_and_delivery.model_config_project_wire_provenance', {
        'tool_list': list(tool_list or ()),
        'executable_catalog': list(ctx.executable_tool_catalog),
        'frontend_selected': sorted(ctx.frontend_selected_tool_names),
        'tool_namespace_by_name': dict(ctx.tool_namespace_by_name),
        'discovery_policy_by_name': dict(ctx.discovery_policy_by_name),
        'tool_search_mode': _live_tool_search_mode,
    }, sanitize=True))
    return (tool_list or None), has_real_tools
