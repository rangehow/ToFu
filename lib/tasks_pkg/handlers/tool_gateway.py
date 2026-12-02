"""Handlers for local Tool Search and the stable execute adapter."""

from __future__ import annotations

import hashlib
import json
import threading
import time
from collections.abc import Mapping
from typing import Any

from lib.agent_core.execution_clock import task_execution_time_ms
from lib.log import audit_log, get_logger
from lib.tasks_pkg.executor import _finalize_tool_round, tool_registry
from lib.tasks_pkg.segments import _rust_bridge
from lib.tasks_pkg.tool_dispatch._flags import (
    _call_id_signature,
    _execute_gateway_delegation_scope,
)
from lib.tasks_pkg.tool_dispatch._ordering import gateway_sibling_turn
from lib.tasks_pkg.tool_search_outcome import audit_search_outcome
from lib.tasks_pkg.tool_search_projection import (
    tool_search_display_results,
    tool_search_metadata,
)
from lib.tool_results.tool_history_pairing import adjacent_tool_call_result_pairs
from lib.weak_lock_pool import WeakLockPool
from lib.tools.gateway import (
    EXECUTE_NAME,
    EXECUTION_GATEWAY_NAMES,
    EXECUTE_TOOLS_NAME,
    EXECUTE_PROGRAM_NAME,
    SEARCH_TOOLS_NAME,
    normalize_execute_request,
    normalize_gateway_call,
    search_executable_catalog,
    search_execution_notice,
)

from lib.tools.program_contract import MAX_OUTPUT_BYTES

logger = get_logger(__name__)

_MAX_EXECUTE_GATEWAY_RECEIPTS = 256
_PROGRAM_BATCH_FALLBACK_AFTER = 2
_PROGRAM_AUTHORING_ERRORS = frozenset({
    'syntax_error', 'javascript_error', 'unawaited_tools', 'unresolved_promise',
    'type_error', 'invalid_call', 'missing_program_result',
    'unhandled_promise_rejection',
})


def _gateway_llm_round(round_entry, fallback_round_num) -> int:
    """Return a non-negative live round or reject ambiguous receipt identity."""
    row = dict(round_entry) if isinstance(round_entry, Mapping) else None
    return int(
        _rust_bridge.call(
            'handlers.gateway_llm_round',
            {'round_entry': row, 'fallback_round_num': fallback_round_num},
            sanitize=True,
        )
    )


def _execute_gateway_receipt_key(
        task, tc_id, fn_args, round_entry, *, fallback_round_num=0):
    """Key replay protection by call identity, round/world, and arguments."""
    row = dict(round_entry) if isinstance(round_entry, Mapping) else None
    attempt_id = str(
        task.get('_attemptId') or task.get('attemptId') or task.get('id') or '')
    world_version = str(
        task.get('_worldVersion') or task.get('worldVersion') or '')
    return str(
        _rust_bridge.call(
            'handlers.execute_gateway_receipt_key',
            {
                'round_entry': row,
                'fallback_round_num': fallback_round_num,
                'attempt_id': attempt_id,
                'tc_id': str(tc_id or ''),
                'world_version': world_version,
                'fn_args': fn_args,
            },
            sanitize=True,
        )
    )


def _remember_execute_gateway_receipt(receipts, key, content, *, ok):
    receipts[key] = {'content': content, 'ok': bool(ok)}
    overflow = len(receipts) - _MAX_EXECUTE_GATEWAY_RECEIPTS
    if overflow > 0:
        for stale_key in list(receipts)[:overflow]:
            receipts.pop(stale_key, None)


_NO_RECEIPT = object()


def _replay_execute_gateway_receipt(task, receipt, tc_id, rn, round_entry,
                                    fn_name):
    if not isinstance(receipt, dict):
        raise ValueError('execute gateway receipt must be an object')
    content = receipt.get('content') or ''
    ok = bool(receipt.get('ok'))
    _finalize(task, rn, round_entry, fn_name, content, ok=ok)
    return tc_id, content, False

_GATEWAY_LOCKS = WeakLockPool(threading.RLock)
_GATEWAY_RECEIPT_CLAIMS = WeakLockPool(threading.RLock)
# Concurrent search_tools calls of one round bump the same per-task counts.
# Leaf lock: nothing is called while it is held.
_SEARCH_QUERY_COUNTS_LOCK = threading.Lock()


def _gateway_lock(task: dict[str, Any]) -> threading.RLock:
    return _GATEWAY_LOCKS.lock_for(id(task))


def _receipt_claim(task: dict[str, Any], receipt_key: str) -> threading.RLock:
    """Exactly-once scope of one gateway occurrence: its receipt key only."""
    return _GATEWAY_RECEIPT_CLAIMS.lock_for((id(task), receipt_key))


def _json(value: Any) -> str:
    return json.dumps(value, ensure_ascii=False, separators=(',', ':'),
                      default=str)


def _executable_catalog(task: dict[str, Any], fallback=None) -> list[dict]:
    """Return task authority without confusing it with wire exposure.

    MCP entries are first re-projected onto the owner bridge's live schemas:
    the task snapshot predates any server restart or upgrade during the turn.
    The projection is skipped while the task still holds the catalog it last
    projected and the bridge's tool-catalog generation is unchanged: the live
    rows it compared against are then the same.
    """
    if '_executable_tool_catalog' not in task:
        return list(fallback or [])
    source = task.get('_executable_tool_catalog') or []
    stamp = task.get('_liveMcpSchemaStamp')
    if stamp is None or stamp[2] is not source:
        if not any(_schema_name(tool).startswith('mcp__') for tool in source):
            return list(source)
    from lib.mcp import get_bridge
    from lib.mcp.live_schemas import project_live_mcp_schemas
    from lib.tasks_pkg.manager import task_user_id
    bridge = get_bridge(task_user_id(task))
    # Read before projecting: a change during projection advances it, so the
    # next call projects again.
    generation = bridge.tool_catalog_generation()
    if stamp is not None and stamp[2] is source and stamp[0] is bridge \
            and stamp[1] == generation:
        return list(source)
    live = project_live_mcp_schemas(
        bridge, list(source), task.get('_toolContractDocumentsByName') or {})
    if live is not None:
        source, task['_toolContractDocumentsByName'] = live
        task['_executable_tool_catalog'] = source
    task['_liveMcpSchemaStamp'] = (bridge, generation, source)
    return list(source)


def _schema_name(tool: Any) -> str:
    if not isinstance(tool, dict):
        return ''
    return str(
        _rust_bridge.call('handlers.schema_name', {'tool': tool}, sanitize=True)
    )


def model_visible_tool_names(task: dict[str, Any]) -> frozenset[str]:
    """Return the exact final provider surface, with assembly as fallback."""
    raw_events = task.get('events')
    projected_events = (
        [
            {'type': ev.get('type'), 'toolNames': ev.get('toolNames')}
            for ev in raw_events
            if isinstance(ev, dict) and ev.get('type') == 'tool_wire_projection'
        ]
        if isinstance(raw_events, (list, tuple))
        else None
    )
    schemas = task.get('_tool_schema')
    return frozenset(
        _rust_bridge.call(
            'handlers.model_visible_tool_names',
            {
                'events': projected_events,
                'tool_schema': list(schemas) if isinstance(schemas, (list, tuple)) else None,
            },
            sanitize=True,
        )
    )


def _search_execution_gateway(task):
    return str(
        _rust_bridge.call(
            'handlers.search_execution_gateway',
            {'visible_names': list(model_visible_tool_names(task))},
            sanitize=True,
        )
    )


def _finalize(task: dict[str, Any], rn: int, round_entry: dict[str, Any],
              name: str, content: str, *, ok: bool = True,
              results: list[dict[str, Any]] | None = None,
              query_override: str = '',
              extra_event_fields: dict[str, Any] | None = None) -> None:
    badge = 'tool gateway' if ok else 'tool gateway error'
    display_results = results if results is not None else [{
        'type': 'tool_gateway', 'toolName': name, 'title': name,
        'content': content, 'badge': badge,
    }]
    _finalize_tool_round(
        task, rn, round_entry, display_results,
        query_override=query_override or name,
        extra_event_fields=extra_event_fields,
        status='done' if ok else 'error')


def _note_search_query(task: dict[str, Any], fn_args: Any, catalog) -> int:
    """Break repeated searches only while the current catalog is unchanged."""
    if not isinstance(fn_args, dict):
        return 0
    key = str(
        _rust_bridge.call(
            'handlers.search_query_key',
            {
                'catalog': list(catalog or ()),
                'namespace': str(fn_args.get('namespace') or ''),
                'query': str(fn_args.get('query') or ''),
            },
            sanitize=True,
        )
    )
    with _SEARCH_QUERY_COUNTS_LOCK:
        counts = task.setdefault('_tool_search_query_counts', {})
        if not isinstance(counts, dict):
            counts = {}
            task['_tool_search_query_counts'] = counts
        if key not in counts and len(counts) >= 128:
            return 1
        counts[key] = int(counts.get(key) or 0) + 1
        return counts[key]


def _with_browser_availability(result, task, catalog, fn_args):
    if result.get('status') == 'ok':
        from lib.browser.availability import browser_search_availability
        availability = browser_search_availability(
            int(task.get('_userId') or 0), str(fn_args.get('query') or ''),
            str(fn_args.get('namespace') or ''),
            (_schema_name(tool) for tool in catalog))
        if availability:
            result = _rust_bridge.call(
                'handlers.merge_capability_availability',
                {'result': result, 'evidence': [availability], 'is_browser': True},
                sanitize=True)
    return result


def _with_capability_availability(result, task, catalog, fn_args, task_cfg=None):
    result = _with_browser_availability(result, task, catalog, fn_args)
    if result.get('status') != 'ok':
        return result
    from lib.mcp.connector_guidance import connector_search_availability
    from lib.tools.environment_capabilities import environment_search_availability
    from lib.tools.gateway import disabled_tool_search_availability
    from lib.tools.optional_plugins import bundled_plugin_search_availability
    _disabled_evidence = disabled_tool_search_availability(
        str(fn_args.get('query') or ''),
        str(fn_args.get('namespace') or ''),
        task.get('_disabledTools') or (task_cfg or {}).get('disabledTools') or (),
        task.get('_disabledCatalogToolNames') or (),
        task.get('_executableToolNamespaceByName') or {},
    )
    evidence = [
        *connector_search_availability(
            int(task.get('_userId') or 0), str(fn_args.get('query') or ''),
            str(fn_args.get('namespace') or ''),
            (task.get('_executableToolNamespaceByName') or {}).values()),
        *_disabled_evidence,
        *bundled_plugin_search_availability(
            task_cfg or {}, fn_args.get('query'),
            fn_args.get('namespace'), (_schema_name(tool) for tool in catalog)),
        *environment_search_availability(
            fn_args.get('query'), fn_args.get('namespace'),
            (_schema_name(tool) for tool in catalog)),
    ]
    if evidence:
        result = _rust_bridge.call(
            'handlers.merge_capability_availability',
            {'result': result, 'evidence': evidence, 'is_browser': False},
            sanitize=True)
    return result


@tool_registry.handler(SEARCH_TOOLS_NAME, category='tools',
                       description='Search the executable task tool catalog')
def handle_search_tools(
    task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg,
    project_path, project_enabled, all_tools=None,
):
    catalog = _executable_catalog(task, all_tools)
    from lib.tools.disclosure_state import disclosed_names_for_catalog
    search_visible = model_visible_tool_names(task)
    search_disclosed = disclosed_names_for_catalog(task, catalog)
    visible_names = search_visible | search_disclosed
    search_started = time.monotonic()
    search_exception = None
    try:
        result = search_executable_catalog(
            catalog, fn_args.get('query'),
            execution_gateway=_search_execution_gateway(task),
            namespace=fn_args.get('namespace', ''),
            limit=fn_args.get('limit', 8), cursor=fn_args.get('cursor', ''),
            namespace_by_name=(
                task.get('_executableToolNamespaceByName') or {}),
            search_text_by_name=(
                task.get('_executableToolSearchTextByName') or {}),
            contract_documents_by_name=(
                task.get('_toolContractDocumentsByName') or {}),
            visible_names=search_visible,
            disclosed_names=search_disclosed)
    except Exception as exc:
        search_exception = exc
        logger.warning('[ToolSearch] local catalog search failed: %s; '
                       'failing open to hidden executable catalog', exc,
                       exc_info=True)
        task['_tool_search_fail_open'] = True
        gateway_name = _search_execution_gateway(task)
        result = dict(
            _rust_bridge.call(
                'handlers.build_fail_open_directory',
                {
                    'catalog': list(catalog),
                    'visible_names': list(visible_names),
                    'query': str(fn_args.get('query') or ''),
                    'execution_gateway': gateway_name,
                    'notice': search_execution_notice(gateway_name),
                },
                sanitize=True,
            )
        )
    if result.get('status') == 'ok':
        result = _with_capability_availability(
            result, task, catalog, fn_args, task_cfg=cfg)
        repeat = _note_search_query(task, fn_args, catalog)
        from lib.tools.disclosure_state import record_search_items
        record_search_items(task, result.get('items'), catalog=catalog)
        rep_eval = _rust_bridge.call(
            'handlers.evaluate_repeated_search_notice',
            {'result': result, 'repeat': repeat}, sanitize=True)
        if rep_eval.get('apply'):
            result['repeated_query'] = repeat
            if rep_eval.get('exact_recovery'):
                logger.info('[ToolSearch] repeated exact-name recovery x%d task=%s query=%.80r',
                            repeat, task.get('id'), fn_args.get('query'))
            elif rep_eval.get('notice'):
                result['notice'] = rep_eval['notice']
                logger.warning('[ToolSearch] repeated query x%d task=%s query=%.80r — '
                               're-searching a stable catalog cannot change the outcome',
                               repeat, task.get('id'), fn_args.get('query'))
        if result.get('missing_name'):
            logger.info(
                '[ToolSearch] exact-name miss task=%s query=%.80r total=%s',
                task.get('id'), fn_args.get('query'), result.get('total'))
    audit_search_outcome(
        task, fn_args, result, source='search_tools', call_id=tc_id,
        llm_round=round_entry.get('llmRound', rn),
        catalog_names=(_schema_name(tool) for tool in catalog),
        visible_names=search_visible,
        disclosed_names=search_disclosed,
        exception=search_exception,
        duration_ms=(time.monotonic() - search_started) * 1000)
    content = _json(result)
    search_meta = tool_search_metadata(result)
    round_entry.update(search_meta)
    _finalize(task, rn, round_entry, fn_name, content,
              ok=result.get('status') == 'ok',
              results=(tool_search_display_results(result)
                       if result.get('status') == 'ok' else None),
              query_override=str(fn_args.get('query') or fn_name),
              extra_event_fields=search_meta)
    return tc_id, content, False


def _gateway_round_base(task: dict[str, Any]) -> int:
    raw_rounds = task.get('toolRounds')
    projected = [
        {'roundNum': row.get('roundNum')}
        for row in (raw_rounds if isinstance(raw_rounds, list) else [])
        if isinstance(row, dict)
    ]
    return int(
        _rust_bridge.call(
            'handlers.gateway_round_base', {'tool_rounds': projected}, sanitize=True
        )
    )


def _approval_summary(round_entry: dict[str, Any] | None) -> dict[str, Any]:
    projected = (
        {
            'approvalId': round_entry.get('approvalId'),
            'approvalMeta': bool(round_entry.get('approvalMeta')),
            'status': round_entry.get('status'),
        }
        if isinstance(round_entry, dict)
        else None
    )
    return dict(
        _rust_bridge.call(
            'handlers.approval_summary', {'round_entry': projected}, sanitize=True
        )
    )


def _receipt_from_round(call: dict[str, Any], row: dict[str, Any] | None,
                        output: Any, started: float,
                        internal_delivery: dict[str, Any] | None = None,
                        ) -> dict[str, Any]:
    from lib.tools.result_value import CanonicalReceipt
    delivered_output = (
        internal_delivery.get('content')
        if isinstance(internal_delivery, dict) and 'content' in internal_delivery else output)
    built = _rust_bridge.call(
        'handlers.build_gateway_receipt_from_round',
        {
            'call': call, 'row': row,
            'delivered_output': delivered_output if isinstance(delivered_output, (str, dict, list, int, float, bool, type(None))) else str(delivered_output),
            'duration_ms': max(0, int((time.monotonic() - started) * 1000)),
            'approval': _approval_summary(row),
            'internal_delivery': dict(internal_delivery) if isinstance(internal_delivery, dict) else None,
        },
        sanitize=True,
    )
    payload_key = 'error' if built['status'] in ('error', 'rejected', 'aborted') else 'output'
    built[payload_key] = delivered_output
    return CanonicalReceipt(built, canonical=getattr(internal_delivery, 'canonical', None))


def _delegated_child_receipt(
    call: dict[str, Any], direct_call_id: str,
) -> dict[str, Any]:
    """Truthfully point at the direct sibling that owns this occurrence."""
    return dict(
        _rust_bridge.call(
            'handlers.delegated_child_receipt',
            {'call': call, 'direct_call_id': str(direct_call_id)},
            sanitize=True,
        )
    )


def _partition_delegated_gateway_children(
    task: dict[str, Any], calls: list[dict[str, Any]], llm_round: int,
) -> tuple[list[tuple[int, dict[str, Any]]], dict[int, dict[str, Any]]]:
    """Pair calls[] children with surviving direct siblings, FIFO and 1:1."""
    state = task.get('_execute_gateway_direct_siblings')
    if not isinstance(state, dict):
        return list(enumerate(calls)), {}
    scope = _execute_gateway_delegation_scope(task, llm_round)
    if state.get('scope') != scope:
        return list(enumerate(calls)), {}
    registry = state.get('by_signature')
    if not isinstance(registry, dict):
        return list(enumerate(calls)), {}

    executing: list[tuple[int, dict[str, Any]]] = []
    delegated: dict[int, dict[str, Any]] = {}
    consumed: list[tuple[str, str, dict[str, Any]]] = []
    # Sibling execute_tools calls consume one shared FIFO concurrently.
    with _gateway_lock(task):
        for index, call in enumerate(calls):
            name = str((call.get('function') or {}).get('name') or '')
            signature = _call_id_signature(
                name, call.get('_normalized_arguments') or {})
            direct_ids = registry.get(signature)
            if not isinstance(direct_ids, list) or not direct_ids:
                executing.append((index, call))
                continue
            direct_call_id = str(direct_ids.pop(0))
            if not direct_ids:
                registry.pop(signature, None)
            delegated[index] = _delegated_child_receipt(call, direct_call_id)
            consumed.append((name, direct_call_id, call))
    for name, direct_call_id, call in consumed:
        audit_log(
            'execute_gateway_child_delegated',
            task_id=str(task.get('id') or ''),
            model=str(task.get('model') or ''),
            tool=name,
            direct_call_id=direct_call_id,
            gateway_child_call_id=str(call.get('id') or ''),
            llm_round=llm_round,
        )
        logger.info(
            '[ToolGateway] delegated calls[] child %s to direct call %s '
            '(tool=%s round=%d); duplicate execution suppressed',
            str(call.get('id') or ''), direct_call_id, name, llm_round)
    return executing, delegated


def _execute_calls_with_direct_delegation(
    task: dict[str, Any], calls: list[dict[str, Any]], execution: str, *,
    cfg: dict[str, Any], project_path: str | None, project_enabled: bool,
    model: str, llm_round: int, sibling_turn: Any = None,
) -> list[dict[str, Any]]:
    """Execute unmatched children and restore receipts to calls[] order."""
    executing, delegated = _partition_delegated_gateway_children(
        task, calls, llm_round)
    executed = _execute_normalized(
        task, [call for _index, call in executing], execution,
        cfg=cfg, project_path=project_path,
        project_enabled=project_enabled, model=model, llm_round=llm_round,
        sibling_turn=sibling_turn)
    if len(executed) != len(executing):
        raise RuntimeError(
            'execute_tools child receipt cardinality mismatch: '
            f'expected {len(executing)}, received {len(executed)}')
    receipts: list[dict[str, Any] | None] = [None] * len(calls)
    for index, receipt in delegated.items():
        receipts[index] = receipt
    for (index, _call), receipt in zip(executing, executed):
        receipts[index] = receipt
    if any(receipt is None for receipt in receipts):
        raise RuntimeError('execute_tools child receipt cardinality mismatch')
    return [receipt for receipt in receipts if receipt is not None]


def _audit_gateway_repairs(task: dict[str, Any], call: dict[str, Any]) -> None:
    name = str((call.get('function') or {}).get('name') or '')
    model = str(task.get('model') or '')
    for repair in call.get('_normalization_repairs') or ():
        detail = _rust_bridge.call(
            'handlers.build_gateway_repair_audit_detail',
            {'tool': name, 'model': model, 'repair': repair},
            sanitize=True,
        )
        if isinstance(detail, dict):
            audit_log('tool_gateway_repaired', **detail)


def _execute_call_batch(
    task: dict[str, Any], calls: list[dict[str, Any]], *,
    cfg: dict[str, Any], project_path: str | None, project_enabled: bool,
    model: str, llm_round: int,
    program_result_budget: Any = None,
    sibling_turn: Any = None,
) -> list[dict[str, Any]]:
    if not calls:
        return []
    from lib.tasks_pkg.tool_dispatch.api import (
        execute_tool_pipeline,
        parse_tool_calls,
    )

    fresh = list(calls)
    if fresh:
        assistant = {'role': 'assistant', 'content': '', 'tool_calls': fresh}
        started = {id(call): time.monotonic() for call in fresh}
        # Sibling gateway calls allocate child round numbers concurrently;
        # the allocation and its row publication form one step.
        with _gateway_lock(task):
            parsed, _ = parse_tool_calls(
                assistant, task, llm_round, _gateway_round_base(task),
                project_enabled, early_announced=None)
        if sibling_turn is not None:
            # A nested gateway call keeps this call's place in its response.
            for _call, name, _call_id, _args, _number, row, _error in parsed:
                if name in EXECUTION_GATEWAY_NAMES:
                    sibling_turn.inherit(row)
        row_by_call_object = {
            id(parsed_call): parsed_row
            for parsed_call, _name, _call_id, _args, _round_num, parsed_row,
            _parse_error in parsed
        }
        nested_messages: list[dict[str, Any]] = [assistant]
        from lib.tools.result_value import CanonicalBatchSink
        from lib.tasks_pkg.manager import task_user_id
        internal_result_sink = CanonicalBatchSink(task_user_id(task),
            projection_sink=(program_result_budget.begin_batch(
                [parsed_call[2] for parsed_call in parsed])
                if program_result_budget is not None else None))
        try:
            execute_tool_pipeline(
                task, parsed, cfg, project_path, project_enabled,
                _executable_catalog(task), nested_messages,
                [], llm_round, model,
                internal_result_sink=internal_result_sink,
                publish_direct_gateway_siblings=False,
                sibling_turn=sibling_turn)
        finally:
            if internal_result_sink is not None:
                internal_result_sink.finish()
        output_by_call_object = {}
        for parsed_call, result_message in adjacent_tool_call_result_pairs(
                nested_messages):
            content = result_message.get('content')
            parsed_row = row_by_call_object.get(id(parsed_call))
            projected = (parsed_row.get('toolModelContent')
                         if isinstance(parsed_row, dict) else None)
            if isinstance(projected, list):
                content = projected
            output_by_call_object[id(parsed_call)] = content
        receipts = []
        for call in fresh:
            receipts.append(_receipt_from_round(
                call,
                row_by_call_object.get(id(call)),
                output_by_call_object.get(id(call), ''),
                started[id(call)],
                (internal_result_sink.result(call.get('id'))
                 if internal_result_sink is not None else None)))
        return receipts
    return []


def _execute_normalized(
    task: dict[str, Any], calls: list[dict[str, Any]], execution: str, *,
    cfg: dict[str, Any], project_path: str | None, project_enabled: bool,
    model: str, llm_round: int,
    program_result_budget: Any = None,
    sibling_turn: Any = None,
) -> list[dict[str, Any]]:
    if execution == 'sequential':
        if program_result_budget is None:
            from lib.tools.programmatic import ProgrammaticResultBudget
            program_result_budget = ProgrammaticResultBudget()
        out = []
        for call in calls:
            out.extend(_execute_call_batch(
                task, [call], cfg=cfg, project_path=project_path,
                project_enabled=project_enabled, model=model,
                llm_round=llm_round,
                program_result_budget=program_result_budget,
                sibling_turn=sibling_turn))
        return out
    return _execute_call_batch(
        task, calls, cfg=cfg, project_path=project_path,
        project_enabled=project_enabled, model=model, llm_round=llm_round,
        program_result_budget=program_result_budget,
        sibling_turn=sibling_turn)


def _program_run(task: dict[str, Any], call_id: str, source: str) -> dict[str, Any]:
    from lib.tools.program_contract import MAX_OUTPUT_BYTES, MAX_SOURCE_BYTES, MAX_TOOL_CALLS
    with _gateway_lock(task):
        runs = task.setdefault('programRuns', [])
        if not isinstance(runs, list):
            runs = []
            task['programRuns'] = runs
        used_ids = [str(r.get('callId') or '') for r in runs if isinstance(r, dict)]
        run = dict(_rust_bridge.call(
            'handlers.mint_program_run_record',
            {'provider_call_id': str(call_id or ''), 'source': str(source or ''),
             'used_ids': used_ids, 't_start': task_execution_time_ms(task),
             'max_source_bytes': int(MAX_SOURCE_BYTES),
             'max_calls': int(MAX_TOOL_CALLS), 'max_output_bytes': int(MAX_OUTPUT_BYTES)},
            sanitize=True))
        runs.append(run)
    return run


def _publish_visible_todo_receipts(value: Any, candidates: dict) -> None:
    """Witness only actual returned child objects, never reconstructed program text.

    childResults normally contains retention metadata, which proves execution but
    not model visibility. Copy the bounded successful todo projection there only
    when its unmodified receipt occurs in the structured return. JSON copies,
    output strings and summaries deliberately do not inherit this provenance.
    """
    if not candidates:
        return
    remaining = MAX_OUTPUT_BYTES
    pending = [value]
    seen = set()
    while pending:
        value = pending.pop()
        if not isinstance(value, (dict, list)) or id(value) in seen:
            continue
        seen.add(id(value))
        candidate = candidates.get(id(value))
        if candidate is not None:
            original, canonical, witness = candidate
            if value is original and all(value.get(k) == v for k, v in witness.items()):
                size = len(_json(witness).encode('utf-8'))
                if size <= remaining:
                    canonical.update(witness)
                    remaining -= size
            continue
        pending.extend(value.values() if isinstance(value, dict) else value)


def _program_input_shapes(receipts):
    """Bounded observed structure for recovery; never reveal child bodies."""
    entries = []
    for receipt in receipts:
        canonical = getattr(receipt, 'canonical', None)
        entry = {'tool': receipt['name'], 'callId': receipt['call_id']}
        if canonical is not None:
            entry['executionStatus'] = canonical.execution_status
            if (canonical.retention_coverage == 'complete'
                    and not canonical.requires_reference()):
                entry['inlineText'] = canonical.text()
        if receipt.get('canonicalRef'):
            entry['canonicalRef'] = receipt['canonicalRef']
        if receipt.get('retentionError'):
            entry['retentionError'] = receipt['retentionError']
        entries.append(entry)
    return list(
        _rust_bridge.call(
            'handlers.program_input_shapes', {'entries': entries}, sanitize=True
        )
    )


def _execute_program(
    task: dict[str, Any], source: str, gateway_call_id: str, *,
    cfg: dict[str, Any], project_path: str | None, project_enabled: bool,
    model: str, llm_round: int, sibling_turn: Any = None,
) -> dict[str, Any]:
    from lib.tools.program_contract import ProgramExecutionError
    from lib.tools.javascript import execute_javascript_program, javascript_limits
    from lib.tools.programmatic import ProgrammaticResultBudget
    from lib.tools.program_results import list_program_inputs

    catalog = _executable_catalog(task)
    namespaces = task.get('_executableToolNamespaceByName') or {}
    search_text = task.get('_executableToolSearchTextByName') or {}
    run = _program_run(task, gateway_call_id, 'execute_program')
    program_result_budget = ProgrammaticResultBudget()
    run['code'] = source
    run['backend'] = 'local_javascript'
    execution_call_id = str(run['callId'])
    limits = javascript_limits()
    run['limits'].update({
        'maxHeapBytes': limits.heap_bytes, 'maxWasmFuel': limits.fuel,
        'maxGuestExecutionMs': round(limits.execution_seconds * 1000),
        'maxLinearMemoryBytes': limits.heap_bytes * 2 + 16 * 1024 * 1024,
        'maxOutputBytes': limits.heap_bytes, 'maxWireBytes': limits.heap_bytes,
    })
    from lib.tasks_pkg.orchestrator._programmatic import project_program_run
    project_program_run(task, run, llm_round=llm_round, terminal=False)
    child_counter = 0
    program_started = time.monotonic()
    canonical_receipts = []
    retained_inputs = []
    todo_visibility_candidates = {}

    def remember_children(results):
        for result in results:
            from lib.tools.result_value import CanonicalReceipt
            canonical = CanonicalReceipt({key: result[key] for key in
                ('name', 'call_id', 'canonicalRef', 'resultId', 'retentionError') if key in result},
                canonical=getattr(result, 'canonical', None))
            canonical_receipts.append(canonical)
            if (result.get('name') in ('todo_write', 'todo_list')
                    and result.get('status') == 'done'
                    and result.get('output_truncated') is False
                    and not result.get('retentionError')
                    and isinstance(result.get('output'), str)):
                # Snapshot only immutable receipt fields before program code can
                # use the object; keep the object alive for identity verification.
                witness = {key: result[key] for key in (
                    'name', 'call_id', 'status', 'output', 'output_truncated')}
                todo_visibility_candidates[id(result)] = (result, canonical, witness)
    logger.info('[PTC] local program start task=%s model=%s source=%.200s',
                task.get('id'), model, source)

    latch = task.get('_ptc_local')
    if isinstance(latch, dict) and latch:
        run['ptcLocal'] = {
            'tier': str(latch.get('tier') or ''),
        }

    def search(query, namespace='', limit=8, cursor=''):
        from lib.tools.disclosure_state import disclosed_names_for_catalog
        arguments = {'query': query, 'namespace': namespace, 'cursor': cursor}
        visible = model_visible_tool_names(task)
        disclosed = disclosed_names_for_catalog(task, catalog)
        search_started = time.monotonic()
        result = None
        search_exception = None
        try:
            result = search_executable_catalog(
                catalog, query, namespace=namespace, limit=limit, cursor=cursor,
                execution_gateway=_search_execution_gateway(task),
                namespace_by_name=namespaces, search_text_by_name=search_text,
                contract_documents_by_name=(
                    task.get('_toolContractDocumentsByName') or {}),
                visible_names=visible, disclosed_names=disclosed)
            result = _with_capability_availability(
                result, task, catalog, arguments, task_cfg=cfg)
            return result
        except Exception as exc:
            search_exception = exc
            raise
        finally:
            audit_search_outcome(
                task, arguments, result, source='catalog.search',
                call_id=execution_call_id, llm_round=llm_round,
                catalog_names=(_schema_name(tool) for tool in catalog),
                visible_names=visible, disclosed_names=disclosed,
                exception=search_exception,
                duration_ms=(time.monotonic() - search_started) * 1000)

    def call(name, arguments=None, call_id=None):
        nonlocal child_counter
        raw = {
            'name': name,
            'arguments': {} if arguments is None else arguments,
        }
        if call_id:
            raw['call_id'] = call_id
        normalized, error = normalize_gateway_call(
            raw, catalog=catalog, namespace_by_name=namespaces,
            gateway_call_id=execution_call_id, index=child_counter,
            source='execute_program', contract_documents_by_name=(
                task.get('_toolContractDocumentsByName')
                if '_toolContractDocumentsByName' in task else None))
        child_counter += 1
        if error:
            error = _annotate_disabled_gateway_error(task, error)
            from lib.tasks_pkg.tool_call_outcome import (
                audit_gateway_rejected_call)
            audit_gateway_rejected_call(task, error, source='execute_program')
            return {'call_id': str(call_id or ''), 'name': str(name or ''),
                    'status': 'error', 'error': error,
                    'approval': {'required': False, 'status': 'not_required'},
                    'duration': 0, 'source': 'execute_program'}
        normalized['_presentationParentToolCallId'] = run['callId']
        _audit_gateway_repairs(task, normalized)
        result = _execute_normalized(
            task, [normalized], 'sequential', cfg=cfg,
            project_path=project_path, project_enabled=project_enabled,
            model=model, llm_round=llm_round,
            program_result_budget=program_result_budget,
            sibling_turn=sibling_turn)[0]
        remember_children([result])
        run['childCalls'].append({
            'id': result['call_id'], 'name': result['name'],
            'status': result['status']})
        return result

    def call_many(raw_calls, execution='auto'):
        nonlocal child_counter
        normalized = []
        errors = []
        prepared = []
        for raw in raw_calls:
            call_row, error = normalize_gateway_call(
                raw, catalog=catalog, namespace_by_name=namespaces,
                gateway_call_id=execution_call_id, index=child_counter,
                source='execute_program', contract_documents_by_name=(
                    task.get('_toolContractDocumentsByName')
                    if '_toolContractDocumentsByName' in task else None))
            child_counter += 1
            if error:
                error = _annotate_disabled_gateway_error(task, error)
            prepared.append((raw, call_row, error))
            if error:
                errors.append(error)
                from lib.tasks_pkg.tool_call_outcome import (
                    audit_gateway_rejected_call)
                audit_gateway_rejected_call(
                    task, error, source='execute_program')
            elif call_row:
                call_row['_presentationParentToolCallId'] = run['callId']
                _audit_gateway_repairs(task, call_row)
                normalized.append(call_row)
        if errors:
            return list(_rust_bridge.call(
                'handlers.build_batch_rejected_receipts',
                {'prepared': [{'raw': r, 'call_row': c, 'error': e} for r, c, e in prepared],
                 'first_error': errors[0]},
                sanitize=True))
        results = _execute_normalized(
            task, normalized, execution if execution in (
                'auto', 'parallel', 'sequential') else 'auto', cfg=cfg,
            project_path=project_path, project_enabled=project_enabled,
            model=model, llm_round=llm_round,
            program_result_budget=program_result_budget,
            sibling_turn=sibling_turn)
        remember_children(results)
        run['childCalls'].extend({
            'id': result['call_id'], 'name': result['name'],
            'status': result['status']} for result in results)
        return results

    try:
        from lib.tools.program_results import read_program_result, keep_program_value
        from lib.tasks_pkg.manager import task_user_id
        def read_retained(name, arguments):
            receipt = read_program_result(task, name, arguments,
                user_id=task_user_id(task), budget=program_result_budget,
                catalog_names={_schema_name(tool) for tool in catalog})
            if receipt.get('status') == 'done':
                retained_inputs.append(receipt)
            return receipt
        value, stats = execute_javascript_program(
            source, search=search, call=call, call_many=call_many,
            result_reader=read_retained,
            child_settled=lambda: project_program_run(
                task, run, llm_round=llm_round, terminal=False, progress=True),
            value_keeper=lambda value: keep_program_value(task, value,
                user_id=task_user_id(task), call_id=execution_call_id,
                catalog_names={_schema_name(tool) for tool in catalog}),
            input_lister=lambda query: list_program_inputs(
                task, query, user_id=task_user_id(task),
                catalog_names={_schema_name(tool) for tool in catalog}),
            aborted=lambda: bool(task.get('aborted')), limits=limits)
        run['status'] = 'completed'
        # Retain the same JSON-safe evidence for live and reload projection.
        run['result'] = json.loads(_json(value))
        with _gateway_lock(task):
            task['_toolScriptConsecutiveAuthoringFailures'] = 0
        stats['result_delivery'] = program_result_budget.stats()
        # Observed byte counts, not counterfactual token or cost savings.
        stats['result_bytes'] = len(_json(run['result']).encode('utf-8'))
        run['stats'] = stats
        elapsed_ms = int((time.monotonic() - program_started) * 1000)
        logger.info(
            '[PTC] local program completed task=%s model=%s children=%d '
            'engine=%s tool_calls=%d elapsed_ms=%d',
            task.get('id'), model, len(run['childCalls']),
            stats.get('engine'), int(stats.get('tool_calls') or 0), elapsed_ms)
        audit_log('ptc_local_program', task_id=task.get('id'), model=model,
                  status='completed', children=len(run['childCalls']),
                  elapsed_ms=elapsed_ms)
        _publish_visible_todo_receipts(value, todo_visibility_candidates)
        return {'status': 'ok', 'result': value, 'stats': stats,
                'childResults': canonical_receipts}
    except ProgramExecutionError as exc:
        logger.debug('[ToolGateway] JavaScript program rejected: %s', exc)
        run['status'] = 'error'
        run['error'] = exc.as_dict()
        error_code = str(run['error'].get('code') or '')
        hint_spec = _rust_bridge.call(
            'handlers.program_error_retry_hint',
            {
                'error_code': error_code,
                'existing_hint': (
                    str(run['error']['retry_hint'])
                    if run['error'].get('retry_hint')
                    else None
                ),
                'has_child_activity': bool(
                    canonical_receipts or run['childCalls'] or retained_inputs
                ),
            },
            sanitize=True,
        )
        run['error']['retry_hint'] = hint_spec['retryHint']
        native_stats = getattr(exc, 'execution_stats', None)
        if isinstance(native_stats, dict):
            run['stats'] = {**native_stats,
                'result_delivery': program_result_budget.stats(),
                'result_bytes': len(_json(run['error']).encode('utf-8'))}
        if not run['childCalls'] and hint_spec.get('isAuthoringError'):
            # Sibling programs settle concurrently; each update is one step.
            with _gateway_lock(task):
                failure_count = min(
                    _PROGRAM_BATCH_FALLBACK_AFTER,
                    max(0, int(task.get(
                        '_toolScriptConsecutiveAuthoringFailures') or 0)) + 1)
                task['_toolScriptConsecutiveAuthoringFailures'] = failure_count
                if failure_count >= _PROGRAM_BATCH_FALLBACK_AFTER:
                    task['_toolScriptBatchFallback'] = True
                    if isinstance(task.get('_ptc_local'), dict):
                        task['_ptc_local']['tier'] = 'batch'
            if failure_count >= _PROGRAM_BATCH_FALLBACK_AFTER:
                logger.info(
                    '[PTC] local JavaScript authoring fallback task=%s '
                    'model=%s failures=%d next_tier=batch',
                    task.get('id'), model, failure_count)
        else:
            with _gateway_lock(task):
                task['_toolScriptConsecutiveAuthoringFailures'] = 0
        logger.info(
            '[PTC] local program rejected task=%s model=%s kind=%s '
            'children=%d elapsed_ms=%d',
            task.get('id'), model,
            str(run['error'].get('code') or run['error'].get('kind') or ''),
            len(run['childCalls']),
            int((time.monotonic() - program_started) * 1000))
        return {'status': 'error', 'error': run['error'],
                **({'stats': run['stats']} if 'stats' in run else {}),
                'inputShapes': _program_input_shapes(canonical_receipts + retained_inputs),
                'childResults': canonical_receipts}
    except Exception as exc:
        run['status'] = 'error'
        run['error'] = {
            'kind': 'program_internal_error',
            'message': f'{type(exc).__name__}: {exc}',
        }
        raise
    finally:
        run['internalResultBudget'] = program_result_budget.stats()
        run['tEnd'] = task_execution_time_ms(task)
        project_program_run(task, run, llm_round=llm_round, terminal=True)


def _annotate_disabled_gateway_error(
    task: dict[str, Any], error: dict[str, Any] | None,
) -> dict[str, Any] | None:
    if not isinstance(error, dict):
        return error
    disabled = task.get('_disabledTools')
    if not disabled:
        return error
    attempted = str(error.get('attempted') or error.get('name') or '').strip()
    if not attempted:
        return error
    from lib.tools.gateway import matching_disabled_rule
    ns = str((task.get('_executableToolNamespaceByName') or {}).get(attempted) or '')
    matched = matching_disabled_rule(attempted, ns, disabled)
    if not matched:
        return error
    return {
        **error,
        'code': 'tool_disabled_by_user',
        'reason': 'disabled_by_user',
        'retryable': False,
        'disabled_rule': matched,
        'message': (
            f"Tool '{attempted}' was disabled by the user for this conversation "
            f"(rule '{matched}') and cannot be executed."
        ),
        'retry_hint': (
            'Do not call this tool again in this conversation unless the user '
            're-enables it.'
        ),
    }


def _nonretryable_batch_error(results):
    """Classify only a nonempty batch of explicit settled terminal failures."""
    from lib.tools.result_envelope import nonretryable_batch_error, tool_result_error
    return nonretryable_batch_error(
        tool_result_error(result.get('error')) if result.get('status') in ('error', 'rejected')
        else None for result in results)


@tool_registry.handler(EXECUTE_NAME, category='tools',
                       description='Execute a JSON batch or JavaScript program')
def handle_execute(
    task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg,
    project_path, project_enabled, all_tools=None,
):
    """One model action enters the existing batch/program settlement owner."""
    return handle_execute_tools(
        task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg,
        project_path, project_enabled, all_tools, unified_entry=True)


@tool_registry.handler(EXECUTE_PROGRAM_NAME, category='tools',
                       description='Execute JavaScript over task tool data')
def handle_execute_program(
    task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg,
    project_path, project_enabled, all_tools=None,
):
    """Code action delegates admission, replay, effects and settlement once."""
    return handle_execute_tools(
        task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg,
        project_path, project_enabled, all_tools, program_entry=True)


@tool_registry.handler(EXECUTE_TOOLS_NAME, category='tools',
                       description='Execute task-available tools or JavaScript')
def handle_execute_tools(
    task, tc, fn_name, tc_id, fn_args, rn, round_entry, cfg,
    project_path, project_enabled, all_tools=None, *, program_entry=False,
    unified_entry=False,
):
    receipts = task.setdefault('_execute_gateway_receipts', {})
    receipt_key = _execute_gateway_receipt_key(
        task, tc_id, fn_args, round_entry, fallback_round_num=rn)
    receipt = receipts.get(receipt_key, _NO_RECEIPT)
    if receipt is not _NO_RECEIPT:
        return _replay_execute_gateway_receipt(
            task, receipt, tc_id, rn, round_entry, fn_name)

    with _receipt_claim(task, receipt_key):
        receipt = receipts.get(receipt_key, _NO_RECEIPT)
        if receipt is not _NO_RECEIPT:
            return _replay_execute_gateway_receipt(
                task, receipt, tc_id, rn, round_entry, fn_name)
        llm_round = _gateway_llm_round(round_entry, rn)
        # Ordered children of this call follow its earlier response siblings.
        sibling_turn = gateway_sibling_turn(task, tc_id, llm_round, round_entry)
        normalized = normalize_execute_request(
            fn_args, catalog=_executable_catalog(task, all_tools),
            namespace_by_name=(
                task.get('_executableToolNamespaceByName') or {}),
            gateway_call_id=tc_id, source='execute_calls',
            contract_documents_by_name=(
                task.get('_toolContractDocumentsByName')
                if '_toolContractDocumentsByName' in task else None),
            program_entry=program_entry, unified_entry=unified_entry)
        # Unified JS uses the exact program result/error projection; a batch
        # keeps the existing batch envelope and partial-failure semantics.
        if unified_entry and normalized['program'] is not None:
            program_entry = True
        for call in normalized['calls']:
            _audit_gateway_repairs(task, call)
        payload: dict[str, Any] = {
            'status': 'ok', 'results': [],
            'warnings': normalized['warnings'],
        }
        if normalized['errors']:
            annotated_errors = [
                _annotate_disabled_gateway_error(task, _norm_error)
                for _norm_error in normalized['errors']
            ]
            payload['status'] = 'error'
            payload['errors'] = annotated_errors
            from lib.tasks_pkg.tool_call_outcome import (
                audit_gateway_rejected_call)
            for _norm_error in annotated_errors:
                audit_gateway_rejected_call(
                    task, _norm_error, source='execute_calls')
        elif normalized['program'] is not None:
            local_latch = task.get('_ptc_local')
            # Retain existing task-latch keys so in-flight authoring recovery
            # survives this runtime cutover; these names do not select a VM.
            authoring_fallback = bool(task.get('_toolScriptBatchFallback'))
            from lib.context_experiment_flags import normalize_context_experiment_flags
            from lib.tools.programmatic import programmatic_tier
            mode = normalize_context_experiment_flags(cfg)['tools']['programmaticCalling']
            mode_off = mode == 'off'
            program_disabled = (
                mode_off or authoring_fallback
                or programmatic_tier(requested=mode) == 'batch'
                or (isinstance(local_latch, dict)
                    and local_latch.get('tier') == 'batch'))
            if program_disabled:
                payload['program'] = dict(
                    _rust_bridge.call(
                        'handlers.program_disabled_payload',
                        {
                            'mode_off': bool(mode_off),
                            'authoring_fallback': bool(authoring_fallback),
                        },
                        sanitize=True,
                    )
                )
            else:
                payload['program'] = _execute_program(
                    task, normalized['program'], tc_id, cfg=cfg,
                    project_path=project_path, project_enabled=project_enabled,
                    model=str(task.get('model') or ''),
                    llm_round=llm_round, sibling_turn=sibling_turn)
            payload['status'] = payload['program']['status']
        else:
            payload['results'] = _execute_calls_with_direct_delegation(
                task, normalized['calls'], normalized['execution'], cfg=cfg,
                project_path=project_path, project_enabled=project_enabled,
                model=str(task.get('model') or ''), llm_round=llm_round,
                sibling_turn=sibling_turn)
            _delegated_count = sum(
                result.get('status') == 'delegated'
                for result in payload['results'])
            if _delegated_count:
                round_entry['_delegatedChildren'] = _delegated_count
            if any(result.get('status') in ('error', 'rejected', 'aborted')
                   for result in payload['results']):
                payload['status'] = 'partial_failure'
        from lib.tools.result_value import compose_result
        program = payload.get('program')
        model_value = payload
        canonical_options = {}
        if program is not None:
            if program['status'] == 'ok':
                model_value = program['result']
            else:
                model_value = {'status': 'error', 'error': program['error']}
                if program.get('inputShapes'):
                    model_value['inputs'] = program['inputShapes']
            canonical_options = {'program_value': json.loads(_json(model_value)),
                                 'private_children': True}
        content = compose_result(_json(model_value if program_entry else payload),
                                 payload.get('results') or
                                 (program or {}).get('childResults') or [],
                                 **canonical_options,
                                 execution_status='ok' if payload['status'] == 'ok' else 'error')
        if program_entry and program is not None and program['status'] != 'ok':
            from dataclasses import replace
            from lib.tools.result_envelope import typed_tool_error
            from lib.tools.result_value import TrustedResultText
            spec = _rust_bridge.call(
                'handlers.build_program_error_envelope_spec',
                {'error': program['error'], 'input_shapes': program.get('inputShapes')},
                sanitize=True)
            failure = typed_tool_error(
                spec['code'], retryable=bool(spec['retryable']),
                message=spec['message'], next_action=spec['next_action'])
            failure = replace(failure, items=(spec['diagnostics'],)).with_visible_bytes()
            content = TrustedResultText(failure.to_envelope_text(),
                                        canonical=content.canonical, envelope=True)
        elif program is None and payload['status'] == 'partial_failure':
            failure = _nonretryable_batch_error(payload['results'])
            if failure is not None:
                from dataclasses import replace
                from lib.tools.result_surfaces import project_model_source
                from lib.tools.result_value import TrustedResultText
                failure = replace(failure, summary=project_model_source(
                    EXECUTE_TOOLS_NAME, content)).with_visible_bytes()
                content = TrustedResultText(
                    failure.to_envelope_text(), canonical=content.canonical,
                    envelope=True)
        ok = payload['status'] == 'ok'
        with _gateway_lock(task):
            _remember_execute_gateway_receipt(
                receipts, receipt_key, content, ok=ok)
        _finalize(task, rn, round_entry, fn_name, content, ok=ok)
        return tc_id, content, False


__all__ = ['handle_execute', 'handle_execute_program', 'handle_execute_tools', 'handle_search_tools']
