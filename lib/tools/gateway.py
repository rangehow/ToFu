"""Local multi-provider Tool Search and stable execution contracts (pure-Rust backed)."""

from __future__ import annotations

import hashlib
import json
import re
from collections.abc import Mapping
from typing import Any, Callable

from lib.conversation_sync.settled_rows import (
    is_settled, memo_get, memo_put, rows_memo, settle_or_none,
)
from lib.log import get_logger
from lib.tools import _rust_bridge as _bridge
from lib.tools.background_guidance import project_background_tool_guidance
from lib.tools.contracts import (
    ToolContractError,
    clamp_tool_arguments_from_documents,
    display_text_warning,
    validate_tool_arguments_from_documents,
)
from lib.tools.discovery_vocabulary import CAPABILITY_SEARCH_CONCEPTS  # noqa: F401
from lib.tools.poll import BACKGROUND_TOOL_NAMES

logger = get_logger(__name__)

SEARCH_TOOLS_NAME = 'search_tools'
EXECUTE_NAME = 'execute'
EXECUTE_TOOLS_NAME = 'execute_tools'
EXECUTE_PROGRAM_NAME = 'execute_program'
EXECUTION_GATEWAY_NAMES = frozenset({EXECUTE_NAME, EXECUTE_TOOLS_NAME, EXECUTE_PROGRAM_NAME})
GATEWAY_TOOL_NAMES = EXECUTION_GATEWAY_NAMES | {SEARCH_TOOLS_NAME}

_PROGRAM_EXECUTION_SCOPE = (
    'Same permissions/approvals. No imports/timers/files/processes/network; '
    'external effects use tools.*. ')

LOCAL_TOOL_SEARCH_MIN_FUNCTIONS = 12
LOCAL_TOOL_SEARCH_DEFAULT_LIMIT = 8
LOCAL_TOOL_SEARCH_MAX_LIMIT = 20
LOCAL_TOOL_SEARCH_MAX_QUERY_CHARS = 512
LOCAL_TOOL_SEARCH_MAX_NAMESPACE_CHARS = 128
LOCAL_TOOL_SEARCH_MAX_CURSOR_CHARS = 128
LOCAL_TOOL_SEARCH_TERM_CACHE_MAX_INPUT_CHARS = 1024
LOCAL_TOOL_SEARCH_MAX_RESULT_CHARS = 24_000
CODE_CORE_DIRECT_TOOL_NAMES = frozenset({
    'read_files', 'search_files', 'find_files', 'edit_file', 'run_command',
})

ToolIsolationReporter = Callable[[dict[str, Any]], None]

_DECODED_RESULT_PROJECTION_KEY = ('wire-preflight', 'decoded-result-projection')
_NAME_SHAPED_RE = re.compile(r'^[a-z0-9_]+$')


def _is_kimi(model: str) -> bool:
    from lib.model_info import is_kimi
    return bool(is_kimi(model))


def _schema_name(tool: Any) -> str:
    if not isinstance(tool, dict):
        return ''
    fn = tool.get('function')
    if isinstance(fn, dict):
        return str(fn.get('name') or '')
    return str(tool.get('name') or '')


def search_tools_schema() -> dict[str, Any]:
    return dict(_bridge.call('search_tools_schema', {}))


def execute_tools_schema(*, include_program: bool = True) -> dict[str, Any]:
    return dict(_bridge.call('execute_tools_schema', {'include_program': bool(include_program)}))


def execute_program_schema() -> dict[str, Any]:
    return dict(_bridge.call('execute_program_schema', {}))


def execute_schema(*, include_program: bool = True) -> dict[str, Any]:
    return dict(_bridge.call('execute_schema', {'include_program': bool(include_program)}))


def _stable_local_execute_tools_schema() -> dict[str, Any]:
    return execute_schema(include_program=False)


def gateway_tool_schemas(*, include_search: bool = True,
                         include_execute: bool | None = None,
                         include_program_action: bool = False
                         ) -> list[dict[str, Any]]:
    return list(
        _bridge.call(
            'gateway_tool_schemas',
            {
                'include_search': bool(include_search),
                'include_execute': include_execute,
                'include_program_action': bool(include_program_action),
            },
        )
    )


def tool_schema_tokens(tools: Any, *, model: str = '') -> int:
    """Count the provider payload, not harness-only declaration metadata."""
    from lib.tools.contracts import provider_tool_definitions
    tools = provider_tool_definitions(list(tools or ()))
    payload = rows_memo(tools, ('tool-schema', 'sorted-json'), lambda: json.dumps(
        tools, ensure_ascii=False, sort_keys=True,
        separators=(',', ':'), default=str))
    try:
        from lib.token_counter import count_text
        return max(0, int(count_text(payload, model=model or '')))
    except Exception as exc:
        logger.debug('[ToolGateway] schema token fallback: %s', exc)
        return max(1, (len(payload) + 3) // 4) if payload else 0


def tool_schema_fingerprint(tools: Any) -> str:
    """Return a bounded digest of the exact final tool projection shape."""
    tools_list = list(tools or ())
    return rows_memo(
        tools_list,
        ('tool-schema', 'fingerprint'),
        lambda: str(_bridge.call('tool_schema_fingerprint', {'tools': tools_list}, sanitize=True)),
    )


def _project_moonshot_root_object(
    schema: Mapping[str, Any], *, path: str = '$',
) -> tuple[Mapping[str, Any], tuple[str, ...], str]:
    if not isinstance(schema, Mapping):
        return schema, (), f'{path} must be an object schema'
    res = _bridge.call(
        'project_moonshot_root_object',
        {'schema': dict(schema), 'path': path},
        sanitize=True,
    )
    repairs = tuple(res.get('repairs') or ())
    error = str(res.get('error') or '')
    if error or res.get('unchanged'):
        return schema, repairs, error
    return res['schema'], repairs, ''


def _normalize_provider_schema_anyof_types(
    schema: Mapping[str, Any], *, path: str = '$',
) -> tuple[Mapping[str, Any], tuple[str, ...], str]:
    if not isinstance(schema, Mapping):
        return schema, (), f'{path} must be an object schema'
    res = _bridge.call(
        'normalize_provider_schema_anyof_types',
        {'schema': dict(schema), 'path': path},
        sanitize=True,
    )
    repairs = tuple(res.get('repairs') or ())
    error = str(res.get('error') or '')
    if error or res.get('unchanged'):
        return schema, repairs, error
    return res['schema'], repairs, ''


def _normalize_provider_tool_schema(
    tool: dict[str, Any], *, model: str = '',
) -> tuple[dict[str, Any], tuple[str, ...], str]:
    res = _bridge.call(
        'normalize_provider_tool_schema',
        {'tool': tool, 'kimi': _is_kimi(model)},
        sanitize=True,
    )
    repairs = tuple(res.get('repairs') or ())
    error = str(res.get('error') or '')
    if error or res.get('unchanged'):
        return tool, repairs, error
    return res['tool'], repairs, ''


def _without_json_schema_annotations(schema: Mapping[str, Any]) -> Any:
    if not isinstance(schema, Mapping):
        return schema
    return _bridge.call('without_json_schema_annotations', {'schema': dict(schema)}, sanitize=True)


def _without_schema_annotations(value: Any) -> Any:
    return _bridge.call('without_schema_annotations', {'value': value}, sanitize=True)


def _required_property_error(
    schema: Any, path: str = '$', *,
    inherited_properties: frozenset[str] = frozenset(),
) -> str:
    if not isinstance(schema, Mapping):
        return ''
    return str(
        _bridge.call(
            'required_property_error',
            {
                'schema': dict(schema),
                'path': path,
                'inherited_properties': sorted(inherited_properties),
            },
            sanitize=True,
        )
        or ''
    )


def _moonshot_schema_shape_error(
    schema: Any, path: str = '$', *, root: bool = False,
) -> str:
    if not isinstance(schema, Mapping):
        return ''
    return str(
        _bridge.call(
            'moonshot_schema_shape_error',
            {'schema': dict(schema), 'path': path, 'root': bool(root)},
            sanitize=True,
        )
        or ''
    )


def _wire_tool_schema_error(tool: dict[str, Any], *, model: str = '') -> str:
    return str(
        _bridge.call(
            'wire_tool_schema_error',
            {'tool': tool, 'kimi': _is_kimi(model)},
            sanitize=True,
        )
        or ''
    )


def _source_wire_tool_schema_error(tool: dict[str, Any], *, model: str = '') -> str:
    return str(
        _bridge.call(
            'source_wire_tool_schema_error',
            {'tool': tool, 'kimi': _is_kimi(model)},
            sanitize=True,
        )
        or ''
    )


def _report_tool_isolation(
    reporter: ToolIsolationReporter | None,
    *,
    tool_name: str,
    stage: str,
    reason_code: str,
    detail: str,
) -> None:
    if not callable(reporter):
        return
    try:
        reporter({
            'toolName': str(tool_name or 'unknown tool')[:160],
            'stage': str(stage or 'wire_preflight')[:80],
            'reasonCode': str(reason_code or 'invalid_schema')[:160],
            'detail': str(detail or '')[:400],
            'action': 'omitted',
        })
    except Exception as exc:
        logger.warning(
            '[ToolGateway] tool-isolation observer failed (request continues): %s',
            exc,
        )


def fit_tool_schema_budget(
    tools: list[dict[str, Any]] | None, *, budget_tokens: int,
    model: str = '', priority_names: set[str] | frozenset[str] = frozenset(),
    required_names: set[str] | frozenset[str] = frozenset(),
    on_tool_isolated: ToolIsolationReporter | None = None,
) -> list[dict[str, Any]]:
    """Fit optional schemas while retaining every valid required capability."""
    values: list[dict[str, Any]] = []
    for tool in tools or ():
        if not isinstance(tool, dict):
            _report_tool_isolation(
                on_tool_isolated,
                tool_name='',
                stage='budget_preflight',
                reason_code='non_object_schema',
                detail=f'expected object, got {type(tool).__name__}',
            )
            continue
        source_schema_error = _source_wire_tool_schema_error(tool, model=model)
        if source_schema_error:
            logger.error(
                '[ToolGateway] omitted invalid tool schema before budget fit: '
                'tool=%s error=%s',
                _schema_name(tool) or '?', source_schema_error)
            _report_tool_isolation(
                on_tool_isolated,
                tool_name=_schema_name(tool),
                stage='budget_preflight',
                reason_code='invalid_schema',
                detail=source_schema_error,
            )
            continue
        normalized_tool, repair_paths, normalization_error = (
            _normalize_provider_tool_schema(tool, model=model)
        )
        if normalization_error:
            logger.error(
                '[ToolGateway] omitted invalid tool schema before budget fit: '
                'tool=%s error=%s',
                _schema_name(tool) or '?', normalization_error)
            _report_tool_isolation(
                on_tool_isolated,
                tool_name=_schema_name(tool),
                stage='budget_preflight',
                reason_code='invalid_schema',
                detail=normalization_error,
            )
            continue
        if repair_paths:
            logger.warning(
                '[ToolGateway] projected provider-compatible MFJS schema '
                'before budget fit: tool=%s paths=%s',
                _schema_name(tool) or '?', ','.join(repair_paths[:8]))
        tool = normalized_tool
        schema_error = _wire_tool_schema_error(tool, model=model)
        if schema_error:
            logger.error(
                '[ToolGateway] omitted invalid tool schema before budget fit: '
                'tool=%s error=%s', _schema_name(tool) or '?', schema_error)
            _report_tool_isolation(
                on_tool_isolated,
                tool_name=_schema_name(tool),
                stage='budget_preflight',
                reason_code='invalid_schema',
                detail=schema_error,
            )
            continue
        values.append(tool)
    budget = max(0, int(budget_tokens or 0))
    gateway = [tool for tool in values if _schema_name(tool) in GATEWAY_TOOL_NAMES]
    if not budget or tool_schema_tokens(values, model=model) <= budget:
        return values
    direct = [(index, tool) for index, tool in enumerate(values)
              if _schema_name(tool) not in GATEWAY_TOOL_NAMES]
    required = ({str(name) for name in required_names if str(name)}
                | BACKGROUND_TOOL_NAMES)
    essential = {
        *CODE_CORE_DIRECT_TOOL_NAMES, 'web_search', 'fetch_url',
        'read_tool_artifact', 'search_tool_artifact',
    }
    ranked = sorted(
        (row for row in direct if _schema_name(row[1]) not in required),
        key=lambda row: (
            0 if _schema_name(row[1]) in essential else
            1 if _schema_name(row[1]) in priority_names else 2,
            row[0],
        ),
    )
    selected_tools: dict[int, dict[str, Any]] = {}
    compacted_names: list[str] = []
    selected = list(gateway)
    for index, tool in direct:
        if _schema_name(tool) not in required:
            continue
        selected.append(tool)
        selected_tools[index] = tool
    required_tokens = tool_schema_tokens(selected, model=model)
    if required_tokens > budget:
        logger.warning(
            '[ToolGateway] required direct schemas exceed cost target: '
            'tokens=%d target=%d required=%s; retaining functional floor',
            required_tokens, budget, ','.join(sorted(required)))
    for index, tool in ranked:
        candidate = tool
        if tool_schema_tokens([*selected, candidate], model=model) > budget:
            candidate = _without_schema_annotations(tool)
            schema_error = _wire_tool_schema_error(candidate)
            if schema_error:
                logger.error(
                    '[ToolGateway] annotation compaction violated the schema '
                    'contract; omitting tool=%s error=%s',
                    _schema_name(tool) or '?', schema_error)
                _report_tool_isolation(
                    on_tool_isolated,
                    tool_name=_schema_name(tool),
                    stage='annotation_compaction',
                    reason_code='invalid_schema_after_compaction',
                    detail=schema_error,
                )
                continue
            if tool_schema_tokens([*selected, candidate], model=model) > budget:
                continue
            compacted_names.append(_schema_name(tool))
        selected.append(candidate)
        selected_tools[index] = candidate
    result = [selected_tools[index] for index, _tool in direct
              if index in selected_tools]
    result.extend(gateway)
    dropped = [_schema_name(tool) for index, tool in direct
               if index not in selected_tools]
    if compacted_names or dropped:
        logger.info(
            '[ToolGateway] schema budget=%d selected=%d compacted=%d (%s) '
            'dropped=%d (%s)',
            budget, len(result), len(compacted_names),
            ','.join(compacted_names[:12]), len(dropped),
            ','.join(dropped[:12]))
    return result


def _project_decoded_result_schema(keep):
    """``keep`` without its private result declaration, described on the wire."""
    from lib.tools.contracts import decoded_result_description, serialize_decoded_result_schema
    projected = dict(keep)
    declared = projected.pop('decoded_result_schema')
    if declared is not None and isinstance(keep.get('function'), dict):
        try:
            declared = serialize_decoded_result_schema(declared)
        except ValueError:
            declared = None
        if declared is not None:
            function = dict(keep['function'])
            function['description'] = decoded_result_description(
                function.get('description') or '', declared)
            projected['function'] = function
    return projected


def sanitize_wire_tools(
    tools: Any,
    *,
    model: str = '',
    log_prefix: str = '',
    on_tool_isolated: ToolIsolationReporter | None = None,
) -> list[dict[str, Any]]:
    """Enforce the provider wire contract on a request's ``tools`` array."""
    if not isinstance(tools, list):
        return []
    from lib.tools.wire_schema import canonicalize_tool_definition

    source_validates_wire = not _is_kimi(model)
    offenders: list[str] = []
    repaired_types: list[str] = []
    repaired_schemas: list[str] = []
    out: list[dict[str, Any]] | None = None
    kept_names: set[str] = set()
    for idx, tool in enumerate(tools):
        keep = tool
        drop = False
        if not isinstance(tool, dict):
            drop = True
            offenders.append(f'#{idx}:non-dict({type(tool).__name__})')
            _report_tool_isolation(
                on_tool_isolated,
                tool_name='',
                stage='wire_preflight',
                reason_code='non_object_schema',
                detail=f'expected object, got {type(tool).__name__}',
            )
        else:
            name = _schema_name(tool)
            if not name:
                drop = True
                offenders.append(
                    f'#{idx}:nameless(keys={sorted(map(str, tool))[:6]})')
                _report_tool_isolation(
                    on_tool_isolated,
                    tool_name='',
                    stage='wire_preflight',
                    reason_code='missing_tool_name',
                    detail='tool schema has no function/name field',
                )
            else:
                clean_key = ('wire-preflight-clean', model)
                settled = is_settled(tool)
                if settled and memo_get(tool, clean_key):
                    keep, repair_paths, schema_error = tool, (), ''
                else:
                    source_schema_error = _source_wire_tool_schema_error(
                        tool, model=model)
                    if source_schema_error:
                        keep = tool
                        repair_paths = ()
                        normalization_error = source_schema_error
                    else:
                        keep, repair_paths, normalization_error = (
                            _normalize_provider_tool_schema(tool, model=model)
                        )
                    schema_error = normalization_error
                    if not schema_error and (keep is not tool or not source_validates_wire):
                        schema_error = _wire_tool_schema_error(keep, model=model)
                    if settled and not schema_error and not repair_paths and keep is tool:
                        memo_put(tool, clean_key, True)
                if schema_error:
                    drop = True
                    offenders.append(
                        f'#{idx}:{name}:invalid-schema({schema_error})')
                    _report_tool_isolation(
                        on_tool_isolated,
                        tool_name=name,
                        stage='wire_preflight',
                        reason_code='invalid_schema',
                        detail=schema_error,
                    )
                elif repair_paths:
                    repaired_schemas.append(
                        f'#{idx}:{name}({",".join(repair_paths[:8])})')
            if not drop and name in kept_names:
                drop = True
                offenders.append(f'#{idx}:{name}:duplicate-name')
                _report_tool_isolation(
                    on_tool_isolated,
                    tool_name=name,
                    stage='wire_preflight',
                    reason_code='duplicate_name',
                    detail='another entry already defines this provider name',
                )
            if not drop and isinstance(keep.get('function'), dict) \
                    and keep.get('type') != 'function':
                keep = {**keep, 'type': 'function'}
                repaired_types.append(f'#{idx}:{name}')
            if not drop and 'decoded_result_schema' in keep:
                projected = (memo_get(tool, _DECODED_RESULT_PROJECTION_KEY)
                             if keep is tool and is_settled(tool) else None)
                if projected is None:
                    projected = _project_decoded_result_schema(keep)
                    if keep is tool and is_settled(tool):
                        projected = memo_put(tool, _DECODED_RESULT_PROJECTION_KEY,
                                             settle_or_none(projected) or projected)
                keep = projected
            if not drop:
                keep = canonicalize_tool_definition(keep)
                kept_names.add(name)
        if out is None and (drop or keep is not tool):
            out = list(tools[:idx])
        if out is not None and not drop:
            out.append(keep)
    if out is None:
        return tools
    if offenders or repaired_types:
        logger.warning(
            '%s[ToolGateway] wire tools invariant enforced: dropped=%s '
            'repaired_type=%s repaired_schema=%s — a producer emitted '
            'non-conforming entries; fix the producer, this boundary only '
            'contains the blast radius',
            log_prefix or '', offenders or '-', repaired_types or '-',
            repaired_schemas or '-')
    elif repaired_schemas:
        logger.debug(
            '%s[ToolGateway] projected %d provider-compatible tool schemas: %s',
            log_prefix or '', len(repaired_schemas), repaired_schemas[:4])
    return out


def preflight_wire_tool_body(
    body: dict[str, Any],
    *,
    log_prefix: str = '',
    on_tool_isolated: ToolIsolationReporter | None = None,
) -> None:
    """Apply the one tool-schema wire boundary shared by every transport."""
    if not isinstance(body.get('tools'), list):
        return
    body['tools'] = sanitize_wire_tools(
        body['tools'],
        model=str(body.get('model') or ''),
        log_prefix=log_prefix,
        on_tool_isolated=on_tool_isolated,
    )
    if not body['tools']:
        body.pop('tools', None)
        body.pop('tool_choice', None)


def catalog_index(catalog: Any) -> dict[str, dict[str, Any]]:
    """Return the first server-owned schema for every registered name."""
    out: dict[str, dict[str, Any]] = {}
    for tool in catalog or ():
        name = _schema_name(tool)
        if name and isinstance(tool, dict):
            out.setdefault(name, tool)
    return out


def resolve_tool_search_backend(mode: str) -> str:
    return str(_bridge.call('resolve_tool_search_backend', {'mode': str(mode or '')}))


def preserve_background_wire_tools(
    tools: list[dict[str, Any]] | None,
    *,
    authority_catalog: list[dict[str, Any]],
) -> list[dict[str, Any]]:
    raw_tools = list(tools or ())
    auth = list(authority_catalog or ())
    projected = list(
        _bridge.call(
            'preserve_background_wire_tools',
            {'tools': raw_tools, 'authority_catalog': auth},
            sanitize=True,
        )
    )
    # Preserve original Python object identity for unmodified entries (prompt-cache fast paths).
    originals: dict[str, dict[str, Any]] = {}
    for item in raw_tools:
        if isinstance(item, dict):
            n = _schema_name(item)
            if n and n not in BACKGROUND_TOOL_NAMES:
                originals.setdefault(n, item)
    for item in auth:
        if isinstance(item, dict):
            n = _schema_name(item)
            if n in BACKGROUND_TOOL_NAMES:
                originals[n] = item
    out = []
    for item in projected:
        if isinstance(item, dict):
            orig = originals.get(_schema_name(item))
            if orig is not None and orig == item:
                out.append(orig)
                continue
        out.append(item)
    return out


def local_wire_tools(
    catalog: list[dict[str, Any]] | None,
    *,
    discovery_policy_by_name: dict[str, str] | None = None,
    discovery_catalog_size: int | None = None,
    searchable_count: int | None = None,
    include_search: bool = True,
    schema_budget_tokens: int = 0,
    model: str = '',
    priority_names: set[str] | frozenset[str] = frozenset(),
    required_names: set[str] | frozenset[str] = frozenset(),
    apply_schema_budget: bool = True,
    keep_discovery: bool = False,
    on_tool_isolated: ToolIsolationReporter | None = None,
) -> list[dict[str, Any]]:
    """Build a deterministic local surface from a stable schema projection."""
    tools = [tool for tool in (catalog or []) if isinstance(tool, dict)]
    policy = (discovery_policy_by_name
              if isinstance(discovery_policy_by_name, dict) else {})
    names = {_schema_name(tool) for tool in tools}
    gateways = [tool for tool in gateway_tool_schemas(include_search=include_search)
                if _schema_name(tool) not in names]
    try:
        total = max(len(tools), int(discovery_catalog_size)) \
            if discovery_catalog_size is not None else len(tools)
    except (TypeError, ValueError):
        total = len(tools)
    visible_searchable = sum(
        policy.get(_schema_name(tool), 'eager') == 'searchable'
        for tool in tools)
    try:
        searchable = max(visible_searchable, int(searchable_count)) \
            if searchable_count is not None else visible_searchable
    except (TypeError, ValueError):
        searchable = visible_searchable

    def _fit(surface):
        if not apply_schema_budget:
            return list(surface)
        return fit_tool_schema_budget(
            list(surface), budget_tokens=schema_budget_tokens, model=model,
            priority_names=priority_names, required_names=required_names,
            on_tool_isolated=on_tool_isolated)

    if total < LOCAL_TOOL_SEARCH_MIN_FUNCTIONS or searchable <= 0:
        budget_pressure = keep_discovery or bool(
            schema_budget_tokens
            and tool_schema_tokens(tools, model=model) > schema_budget_tokens)
        surface = tools
        if budget_pressure:
            surface = tools + [g for g in gateways if _schema_name(g) not in names]
        return _fit(surface)

    eager = [
        tool for tool in tools
        if policy.get(_schema_name(tool), 'eager') == 'eager'
        or _schema_name(tool) in BACKGROUND_TOOL_NAMES
    ]
    eager_names = {_schema_name(tool) for tool in eager}
    surface = eager + [g for g in gateways if _schema_name(g) not in eager_names]
    return _fit(surface)


def full_wire_tools(catalog: list[dict[str, Any]] | None) -> list[dict[str, Any]]:
    return [tool for tool in (catalog or []) if isinstance(tool, dict)]


def ptc_local_wire_tools(
    catalog: list[dict[str, Any]] | None,
    *,
    tier: str,
    eligible: list[str] | tuple | set,
    exposure: str = 'additive',
    projection_evidence: dict[str, Any] | None = None,
    required_direct_names: set[str] | frozenset[str] = frozenset(),
    model: str = '',
) -> list[dict[str, Any]]:
    include_program = str(tier or '').strip().lower() == 'program'
    execute = execute_schema(include_program=include_program)
    if (not include_program and str(exposure or '').strip().lower() == 'code_api'
            and isinstance(projection_evidence, dict)):
        projection_evidence['programmaticCodeApi'] = {'reason': 'code_api_requires_program_tier'}
        projection_evidence['programmaticExposureRequested'] = 'code_api'
        projection_evidence['programmaticExposure'] = 'additive'
    if include_program and str(exposure or '').strip().lower() == 'code_api':
        from lib.tools.code_api import compile_code_api_action
        required = (set(required_direct_names) & {_schema_name(tool) for tool in catalog or []
                    if isinstance(tool, dict)}) - BACKGROUND_TOOL_NAMES - EXECUTION_GATEWAY_NAMES
        if required:
            compiled, proof = None, {'reason': 'code_api_required_direct_tools',
                                     'requiredNames': sorted(required)}
        else:
            compiled, proof = compile_code_api_action(
                catalog, execute, count_tokens=lambda rows: tool_schema_tokens(rows, model=model),
                excluded_names=GATEWAY_TOOL_NAMES | BACKGROUND_TOOL_NAMES,
                discovery_result_chars=LOCAL_TOOL_SEARCH_MAX_RESULT_CHARS)
        if isinstance(projection_evidence, dict):
            projection_evidence['programmaticCodeApi'] = proof
            projection_evidence['programmaticExposureRequested'] = 'code_api'
            projection_evidence['programmaticExposure'] = 'code_api' if compiled is not None else 'additive'
        if compiled is not None:
            controls = [tool for tool in catalog or []
                        if isinstance(tool, dict) and _schema_name(tool) in BACKGROUND_TOOL_NAMES]
            return controls + [compiled]
    gateway_only = str(exposure or '').strip().lower() == 'gateway_only'
    out = []
    added_execute = False
    for tool in catalog or []:
        if not isinstance(tool, dict):
            continue
        name = _schema_name(tool)
        if name in EXECUTION_GATEWAY_NAMES:
            if not added_execute:
                out.append(execute)
                added_execute = True
        elif not gateway_only or name in BACKGROUND_TOOL_NAMES:
            out.append(tool)
    if not added_execute:
        out.append(execute)
    return out


def _extract_terms(text: str) -> list[str]:
    return list(_bridge.call('extract_terms', {'text': str(text or '')}))


def _cursor_decode(cursor: Any) -> int:
    return int(_bridge.call('cursor_decode', {'cursor': str(cursor or '')}))


def _cursor_encode(offset: int) -> str:
    return str(_bridge.call('cursor_encode', {'offset': int(offset)}))


def search_execution_notice(execution_gateway: str = EXECUTE_NAME) -> str:
    return str(_bridge.call('search_execution_notice', {'execution_gateway': str(execution_gateway)}))


def search_executable_catalog(
    catalog: list[dict[str, Any]] | None,
    query: Any,
    *,
    namespace: Any = '',
    limit: Any = LOCAL_TOOL_SEARCH_DEFAULT_LIMIT,
    cursor: Any = '',
    namespace_by_name: dict[str, str] | None = None,
    search_text_by_name: dict[str, Any] | None = None,
    contract_documents_by_name: dict[str, Any] | None = None,
    visible_names: set[str] | frozenset[str] | None = None,
    disclosed_names: set[str] | frozenset[str] | None = None,
    execution_gateway: str = EXECUTE_NAME,
) -> dict[str, Any]:
    """Rank hidden members of the immutable catalog via pure-Rust BM25 + concept search."""
    query_text = str(query or '').strip()
    qlower = query_text.lower()
    indexed_catalog = catalog_index(catalog)
    name_case = {name.lower(): name for name in indexed_catalog if name not in GATEWAY_TOOL_NAMES}
    pre_resolved_alias = None
    if query_text and name_case.get(qlower) is None and '_' in qlower and _NAME_SHAPED_RE.fullmatch(qlower):
        try:
            from lib.tool_input_repair import resolve_tool_name
            resolved, alias_kind = resolve_tool_name(query_text, known=set(name_case.values()))
            if alias_kind and resolved in set(name_case.values()):
                pre_resolved_alias = [resolved, query_text]
        except Exception as exc:
            logger.debug('[ToolGateway] exact alias lookup failed: %s', exc)
    try:
        parsed_limit = int(limit) if limit is not None else None
    except (TypeError, ValueError):
        parsed_limit = LOCAL_TOOL_SEARCH_DEFAULT_LIMIT
    return dict(
        _bridge.call(
            'search_executable_catalog',
            {
                'catalog': list(catalog or ()),
                'query': str(query or ''),
                'namespace': str(namespace or ''),
                'limit': parsed_limit,
                'cursor': str(cursor or ''),
                'namespace_by_name': dict(namespace_by_name) if isinstance(namespace_by_name, dict) else {},
                'search_text_by_name': dict(search_text_by_name) if isinstance(search_text_by_name, dict) else {},
                'contract_documents_by_name': dict(contract_documents_by_name) if isinstance(contract_documents_by_name, dict) else {},
                'visible_names': sorted(str(n) for n in (visible_names or ())),
                'disclosed_names': sorted(str(n) for n in (disclosed_names or ())),
                'execution_gateway': str(execution_gateway or EXECUTE_NAME),
                'pre_resolved_alias': pre_resolved_alias,
            },
            sanitize=True,
        )
    )


def _tool_parameters(tool: dict[str, Any]) -> dict[str, Any]:
    fn = tool.get('function') if isinstance(tool.get('function'), dict) else tool
    params = fn.get('parameters') if isinstance(fn, dict) else None
    return params if isinstance(params, dict) else {}


def _resolve_catalog_name_detail(
    raw_name: Any,
    catalog: list[dict[str, Any]] | None,
    *,
    namespace_by_name: dict[str, str] | None = None,
) -> tuple[str | None, dict[str, Any] | None, dict[str, Any] | None]:
    """Resolve a catalog name and describe any deterministic repair."""
    attempted = str(raw_name or '').strip()
    index = catalog_index(catalog)
    unavailable = None
    curated = None
    fuzzy_scores: list[list[Any]] = []
    if attempted and attempted not in index:
        try:
            from lib.tools.environment_capabilities import environment_unavailable_tool
            unavailable = environment_unavailable_tool(attempted)
        except Exception as exc:
            logger.debug('[ToolGateway] environment capability lookup failed: %s', exc)
            unavailable = None
        if unavailable is None:
            try:
                from lib.tool_input_repair import resolve_tool_name
                resolved, kind = resolve_tool_name(attempted, known=set(index))
                if kind and resolved in index:
                    curated = [resolved, str(kind)]
            except Exception as exc:
                logger.debug('[ToolGateway] curated alias resolution failed: %s', exc)
            try:
                from lib.tool_input_repair import _name_similarity
                fuzzy_scores = [[name, float(_name_similarity(attempted, name))] for name in index]
            except Exception as exc:
                logger.debug('[ToolGateway] fuzzy name scoring failed: %s', exc)
    res = _bridge.call(
        'resolve_catalog_name_detail',
        {
            'raw_name': str(raw_name or ''),
            'catalog': list(catalog or ()),
            'namespace_by_name': dict(namespace_by_name) if isinstance(namespace_by_name, dict) else {},
            'unavailable': unavailable,
            'curated_alias': curated,
            'fuzzy_scores': fuzzy_scores,
        },
        sanitize=True,
    )
    return res.get('name'), res.get('error'), res.get('repair')


def resolve_catalog_name(
    raw_name: Any,
    catalog: list[dict[str, Any]] | None,
    *,
    namespace_by_name: dict[str, str] | None = None,
) -> tuple[str | None, dict[str, Any] | None]:
    name, error, _repair = _resolve_catalog_name_detail(
        raw_name, catalog, namespace_by_name=namespace_by_name)
    return name, error


def _normalize_schema_value(
    value: Any, schema: Any, path: str, repairs: list[dict[str, Any]], *,
    source_arguments: dict[str, Any] | None = None,
) -> Any:
    res = _bridge.call(
        'normalize_schema_value',
        {
            'value': value,
            'schema': schema,
            'path': path,
            'repairs': list(repairs),
            'source_arguments': source_arguments,
        },
        sanitize=True,
    )
    repairs[:] = list(res.get('repairs') or ())
    if not res.get('ok'):
        raise ValueError(json.dumps(res['error'], ensure_ascii=False))
    return res['value']


def normalize_gateway_call(
    raw_call: Any,
    *,
    catalog: list[dict[str, Any]] | None,
    namespace_by_name: dict[str, str] | None,
    gateway_call_id: str,
    index: int,
    source: str,
    contract_documents_by_name: Mapping[str, Any] | None = None,
) -> tuple[dict[str, Any] | None, dict[str, Any] | None]:
    if not isinstance(raw_call, dict):
        return None, {'code': 'invalid_call', 'index': index,
                      'message': 'call must be an object'}
    function = raw_call.get('function')
    function = function if isinstance(function, dict) else {}
    raw_name = raw_call.get('name') or raw_call.get('tool') or function.get('name')
    name, error, name_repair = _resolve_catalog_name_detail(
        raw_name, catalog, namespace_by_name=namespace_by_name)
    if error:
        return None, {**error, 'index': index, 'attempted': raw_name}
    assert name is not None

    raw_args = (raw_call['arguments'] if 'arguments' in raw_call
                else raw_call.get('args', raw_call.get('input', function.get('arguments', {}))))
    if raw_args is None:
        raw_args = {}
    repairs: list[dict[str, Any]] = []
    if isinstance(raw_args, str):
        if name == 'edit_file':
            from lib.tool_input_repair._codex_patch import (
                looks_like_codex_patch, parse_codex_patch)
            if looks_like_codex_patch(raw_args):
                _converted, _conv_err = parse_codex_patch(raw_args)
                if _converted is not None:
                    raw_args = _converted
                    repairs.append({'path': '$.arguments', 'kind': 'codex_apply_patch'})
                else:
                    return None, {
                        'code': 'invalid_arguments', 'index': index,
                        'name': name,
                        'message': f'apply_patch not executed — {_conv_err}'}
        if isinstance(raw_args, str):
            try:
                raw_args = json.loads(raw_args or '{}')
            except json.JSONDecodeError as exc:
                logger.debug('[ToolGateway] invalid call arguments JSON: %s', exc)
                return None, {'code': 'invalid_arguments_json', 'index': index,
                              'name': name, 'message': str(exc),
                              'retry_hint': ('Repair arguments as a JSON object '
                                             'matching arguments_schema.')}
    if not isinstance(raw_args, dict):
        return None, {'code': 'invalid_arguments', 'index': index,
                      'name': name, 'message': 'Arguments must be an object.',
                      'retry_hint': ('Provide arguments as a JSON object '
                                     'matching arguments_schema.')}
    if name_repair:
        repairs.append(name_repair)
    decoded_args = raw_args
    try:
        from lib.tool_input_repair import validate_then_repair
        raw_args, shared_repairs = validate_then_repair(name, raw_args)
        repairs.extend({'path': str(path), 'kind': str(kind)} for path, kind in shared_repairs)
    except Exception as exc:
        logger.debug('[ToolGateway] shared argument repair failed: %s', exc)

    supplied_id = raw_call.get('call_id') or raw_call.get('id') or function.get('call_id')
    res = _bridge.call(
        'finalize_gateway_call',
        {
            'name': name,
            'raw_args': raw_args,
            'decoded_args': decoded_args,
            'initial_repairs': repairs,
            'catalog': list(catalog or ()),
            'contract_documents_by_name': (
                dict(contract_documents_by_name)
                if contract_documents_by_name is not None
                else None
            ),
            'gateway_call_id': str(gateway_call_id),
            'index': int(index),
            'source': str(source),
            'supplied_id': str(supplied_id) if supplied_id else None,
        },
        sanitize=True,
    )
    return res.get('call'), res.get('error')


def normalize_unified_execute_payload(payload: Any) -> dict[str, Any]:
    """Classify a unified action without executing either interpretation."""
    return dict(_bridge.call('normalize_unified_execute_payload', {'payload': payload}, sanitize=True))


def normalize_execute_request(
    payload: Any,
    *,
    catalog: list[dict[str, Any]] | None,
    namespace_by_name: dict[str, str] | None,
    gateway_call_id: str,
    source: str = 'execute_calls',
    contract_documents_by_name: Mapping[str, Any] | None = None,
    program_entry: bool = False,
    unified_entry: bool = False,
) -> dict[str, Any]:
    if unified_entry:
        try:
            payload = normalize_unified_execute_payload(payload)
        except ValueError as exc:
            return {'calls': [], 'program': None, 'execution': 'auto',
                    'warnings': [], 'errors': [{'code': 'invalid_request', 'message': str(exc)}]}
    if program_entry:
        if (not isinstance(payload, dict) or set(payload) != {'code'}
                or not isinstance(payload['code'], str) or not payload['code'].strip()):
            return {'calls': [], 'program': None, 'execution': 'auto',
                    'warnings': [], 'errors': [{'code': 'invalid_request',
                    'message': 'execute_program requires only a non-empty code string'}]}
        payload = {'program': payload['code']}
    if not isinstance(payload, dict):
        return {'calls': [], 'program': None, 'execution': 'auto',
                'warnings': [], 'errors': [{
                    'code': 'invalid_request',
                    'message': 'execute_tools arguments must be an object'}]}
    raw_program = payload.get('program')
    program = raw_program if isinstance(raw_program, str) else None
    warnings: list[dict[str, Any]] = []
    raw_calls = payload.get('calls')
    if raw_calls is None and any(key in payload for key in ('name', 'tool', 'function')):
        raw_calls = payload
        warnings.append({
            'code': 'wrapped_single_call',
            'message': 'A top-level tool call was treated as calls[0].',
        })
    if program is not None and raw_calls not in (None, [], {}):
        warnings.append({
            'code': 'program_preferred_over_calls',
            'message': ('Both program and calls were supplied; program was '
                        'executed and calls were ignored.'),
        })
        raw_calls = []
    if raw_calls is None:
        raw_calls = []
    elif isinstance(raw_calls, dict):
        raw_calls = [raw_calls]
    elif isinstance(raw_calls, str):
        try:
            raw_calls = json.loads(raw_calls)
            if isinstance(raw_calls, dict):
                raw_calls = [raw_calls]
        except json.JSONDecodeError as exc:
            logger.debug('[ToolGateway] calls payload JSON invalid: %s', exc)
            raw_calls = None
    if not isinstance(raw_calls, list):
        return {'calls': [], 'program': program, 'execution': 'auto',
                'warnings': warnings, 'errors': [{
                    'code': 'invalid_calls',
                    'message': 'calls must be an object or array'}]}
    execution = str(payload.get('execution') or 'auto').lower()
    errors: list[dict[str, Any]] = []
    if execution not in ('auto', 'sequential', 'parallel'):
        errors.append({'code': 'invalid_execution',
                       'message': 'execution must be auto, sequential, or parallel'})
        execution = 'auto'
    normalized = []
    if len(raw_calls) > 16:
        errors.append({'code': 'too_many_calls', 'limit': 16, 'actual': len(raw_calls)})
        raw_calls = raw_calls[:16]
    for position, raw_call in enumerate(raw_calls):
        call, error = normalize_gateway_call(
            raw_call, catalog=catalog,
            namespace_by_name=namespace_by_name,
            gateway_call_id=gateway_call_id, index=position, source=source,
            contract_documents_by_name=contract_documents_by_name)
        if error:
            errors.append(error)
        elif call:
            normalized.append(call)
    if program is None and not normalized and not errors:
        errors.append({'code': 'missing_work', 'message': 'provide calls or program'})
    return {'calls': normalized, 'program': program, 'execution': execution,
            'warnings': warnings, 'errors': errors}


def normalize_disabled_tools(raw: Any) -> list[str]:
    """Canonicalize conversation-level ``disabledTools`` rules in Rust."""
    return list(_bridge.call('normalize_disabled_tools', {'disabled_tools': raw}))


def matching_disabled_rule(name: str, namespace: str, disabled_tools: Any) -> str | None:
    """Return the canonical rule disabling *name* (or None) via Rust."""
    res = _bridge.call('matching_disabled_rule', {
        'name': str(name or ''),
        'namespace': str(namespace or ''),
        'disabled_tools': list(disabled_tools or ()),
    })
    return str(res) if isinstance(res, str) and res else None


def is_tool_disabled(name: str, namespace: str, disabled_tools: Any) -> bool:
    """Return whether *name* matches conversation-level ``disabledTools``."""
    return bool(_bridge.call('is_tool_disabled', {
        'name': str(name or ''),
        'namespace': str(namespace or ''),
        'disabled_tools': list(disabled_tools or ()),
    }))


def validate_tool_wire_baseline(
    slot: Any, *, owner_user_id: int, conversation_id: str,
    compaction_boundary: str = '',
) -> dict[str, Any] | None:
    """Validate a private ``_toolWireBaseline`` slot in Rust."""
    res = _bridge.call('validate_tool_wire_baseline', {
        'slot': slot,
        'owner_user_id': int(owner_user_id or 0),
        'conversation_id': str(conversation_id or ''),
        'compaction_boundary': str(compaction_boundary or ''),
    }, sanitize=True)
    return dict(res) if isinstance(res, dict) else None


def build_tool_wire_baseline(
    *, owner_user_id: int, conversation_id: str, compaction_boundary: str = '',
    wire_names: list[str] | tuple[str, ...],
    executable_names: list[str] | tuple[str, ...],
    disabled_tools: list[str] | tuple[str, ...] = (),
    plan_mode: bool = False,
) -> dict[str, Any]:
    """Build a canonical private ``_toolWireBaseline`` slot in Rust."""
    return dict(_bridge.call('build_tool_wire_baseline', {
        'owner_user_id': int(owner_user_id or 0),
        'conversation_id': str(conversation_id or ''),
        'compaction_boundary': str(compaction_boundary or ''),
        'wire_names': list(wire_names or ()),
        'executable_names': list(executable_names or ()),
        'disabled_tools': list(disabled_tools or ()),
        'plan_mode': bool(plan_mode),
    }, sanitize=True))


def reconcile_tool_lifecycle(payload: dict[str, Any]) -> dict[str, Any]:
    """Prefix-preserving wire + authority reconciliation in Rust."""
    return dict(_bridge.call('reconcile_tool_lifecycle', payload, sanitize=True))


def compute_tool_catalog_delta(payload: dict[str, Any]) -> dict[str, Any]:
    """Compute append-only tail ``<tool_catalog_delta>`` in Rust."""
    return dict(_bridge.call('compute_tool_catalog_delta', payload, sanitize=True))


def disabled_tool_search_availability(
    query: str, namespace: str, disabled_tools: Any,
    disabled_catalog_names: Any, namespace_by_name: Mapping[str, str] | None = None,
) -> list[dict[str, Any]]:
    """Produce search ``capability_availability`` rows for disabled tools in Rust."""
    return list(_bridge.call('disabled_tool_search_availability', {
        'query': str(query or ''),
        'namespace': str(namespace or ''),
        'disabled_tools': list(disabled_tools or ()),
        'disabled_catalog_names': list(disabled_catalog_names or ()),
        'namespace_by_name': dict(namespace_by_name or {}),
    }, sanitize=True))


__all__ = [
    'EXECUTE_NAME', 'EXECUTE_TOOLS_NAME', 'EXECUTE_PROGRAM_NAME',
    'EXECUTION_GATEWAY_NAMES', 'GATEWAY_TOOL_NAMES', 'SEARCH_TOOLS_NAME',
    'CODE_CORE_DIRECT_TOOL_NAMES',
    'LOCAL_TOOL_SEARCH_MAX_RESULT_CHARS',
    'build_tool_wire_baseline', 'catalog_index', 'compute_tool_catalog_delta',
    'disabled_tool_search_availability', 'full_wire_tools',
    'execute_schema', 'is_tool_disabled', 'matching_disabled_rule',
    'normalize_disabled_tools', 'normalize_unified_execute_payload',
    'execute_tools_schema',
    'fit_tool_schema_budget', 'gateway_tool_schemas', 'local_wire_tools',
    'normalize_execute_request',
    'normalize_gateway_call', 'ptc_local_wire_tools',
    'reconcile_tool_lifecycle', 'resolve_catalog_name',
    'resolve_tool_search_backend', 'search_executable_catalog',
    'search_tools_schema', 'search_execution_notice', 'tool_schema_tokens',
    'validate_tool_wire_baseline',
]
