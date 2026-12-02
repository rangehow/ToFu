# HOT_PATH
"""MCP tool handler — dispatches tool calls to MCP servers via the bridge."""

from __future__ import annotations

from typing import Any

from lib.log import get_logger
from lib.tasks_pkg.executor import tool_registry
from lib.tasks_pkg.handlers._adapter import simple_call
from lib.tasks_pkg.segments import _rust_bridge

logger = get_logger(__name__)


def _mcp_failure_content(error):
    from concurrent.futures import CancelledError
    from lib.mcp.client._errors import _is_call_timeout_error, _is_transport_dead_error, _safe_text
    if isinstance(error, CancelledError):
        raise error
    if _is_call_timeout_error(error):
        raise TimeoutError(_safe_text(error)) from error
    if _is_transport_dead_error(error):
        raise error
    return f'MCP tool error: {_safe_text(error)}'


def _settle_mcp_round_display(round_entry, meta, underlying, args, tool_content, *, user_id):
    try:
        from lib.mcp.project_names import ingest_tool_result
        ingest_tool_result(underlying, args, tool_content, user_id=user_id)
    except Exception as e:  # noqa: BLE001
        logger.debug('[MCP] name/url ingest failed for %s: %s', underlying, e)

    try:
        from lib.tasks_pkg.tool_display import compose_mcp_display
        fresh_display, _ = compose_mcp_display(
            underlying, args, tool_content=tool_content, user_id=user_id)
        if fresh_display:
            if fresh_display != round_entry.get('query'):
                round_entry['query'] = fresh_display
            meta['title'] = fresh_display
    except Exception as e:
        logger.debug('[MCP] settle display recompose failed for %s: %s', underlying, e)

    try:
        from lib.tasks_pkg.tool_display._mcp import _mcp_links
        links = _mcp_links(args, fn_name=underlying, tool_content=tool_content, user_id=user_id)
        if links:
            round_entry['_mcpLinks'] = links
        else:
            round_entry.pop('_mcpLinks', None)
    except Exception as e:
        logger.debug('[MCP] settle link refresh failed for %s: %s', underlying, e)

    from lib.mcp.result_content import MCPToolResult
    if isinstance(tool_content, MCPToolResult):
        failed = bool(tool_content.is_error)
    else:
        failed = isinstance(tool_content, str) and bool(_rust_bridge.call(
            'handlers.is_error_result_text',
            {'text': tool_content[:64], 'mcp_only': True}, sanitize=True))
    if failed:
        round_entry['status'] = 'error'


def _tool_runtime(task, rn, tc_id, round_entry):
    from lib.tasks_pkg.tool_runtime import active_context_for_call
    return active_context_for_call(task, round_num=rn, tool_call_id=tc_id, round_entry=round_entry)


def _run_progressive_mcp(fn_name, fn_args, *, task=None, runtime_context=None):
    from lib.mcp import get_bridge
    from lib.mcp.progressive import MCP_SEARCH_TOOL_NAME, call_progressive_mcp, search_mcp_catalog
    from lib.tasks_pkg.manager import task_user_id

    bridge = get_bridge(task_user_id(task))
    try:
        if fn_name == MCP_SEARCH_TOOL_NAME:
            return search_mcp_catalog(
                bridge, fn_args.get('query', ''),
                server=fn_args.get('server', ''), limit=fn_args.get('limit', 5))
        from ._mcp_files import call_with_file_receipts
        return call_progressive_mcp(
            bridge, fn_name, fn_args.get('name', ''), fn_args.get('arguments', {}),
            invoke=lambda name, arguments: call_with_file_receipts(
                bridge, name, arguments, task=task or {}, runtime_context=runtime_context))
    except Exception as e:
        logger.error('[MCP:Progressive] %s failed: %s', fn_name, e, exc_info=True)
        return _mcp_failure_content(e)


@tool_registry.handler(
    {'search_mcp_tools', 'call_mcp_read_tool', 'call_mcp_write_tool'},
    category='mcp', description='Progressive MCP discovery and invocation')
def handle_progressive_mcp_tool(
    task: dict[str, Any], tc: dict[str, Any], fn_name: str, tc_id: str,
    fn_args: dict[str, Any], rn: int, round_entry: dict[str, Any], cfg: dict[str, Any],
    project_path: str | None, project_enabled: bool, all_tools: list[dict] | None = None,
) -> tuple[str, str, bool]:
    from lib.mcp.progressive import MCP_SEARCH_TOOL_NAME
    from lib.tasks_pkg.manager import task_user_id
    underlying = str(fn_args.get('name') or '')

    def _post_build(meta, _tool_content, _fn_args):
        if fn_name == MCP_SEARCH_TOOL_NAME:
            meta['badge'] = 'MCP catalog'
            meta['title'] = f"Search MCP tools: {str(fn_args.get('query') or '')[:120]}"
            return
        _settle_mcp_round_display(
            round_entry, meta, underlying, fn_args.get('arguments') or {},
            _tool_content, user_id=task_user_id(task))
        if not meta.get('title'):
            meta['title'] = underlying or fn_name

    result = simple_call(
        task, fn_name, fn_args, rn, round_entry, tc_id,
        executor=_run_progressive_mcp,
        executor_kwargs={'task': task, 'runtime_context': _tool_runtime(task, rn, tc_id, round_entry)},
        source='MCP', module_tag='MCP:Progressive',
        extra={'mcpTool': underlying, 'progressive': True}, post_build=_post_build,
    )
    if fn_name == MCP_SEARCH_TOOL_NAME:
        misses = 1
        try:
            import json
            payload = json.loads(result[0]) if isinstance(result[0], str) else {}
            misses = int(not bool(payload.get('matches')))
        except Exception as e:
            logger.debug('[MCP:Progressive] search result was not parseable for telemetry: %s', e)
        try:
            from lib.context_telemetry import record_mcp_search
            record_mcp_search(task, misses=misses)
        except Exception as e:
            logger.debug('[MCP:Progressive] search telemetry failed: %s', e)
    return result


def _run_mcp(fn_name, fn_args, *, task=None, runtime_context=None):
    from lib.mcp import get_bridge
    from lib.tasks_pkg.manager import task_user_id
    bridge = get_bridge(task_user_id(task))
    try:
        from ._mcp_files import call_with_file_receipts
        return call_with_file_receipts(bridge, fn_name, fn_args, task=task or {},
                                       runtime_context=runtime_context)
    except Exception as e:
        logger.error('[MCP] %s failed: %s', fn_name, e, exc_info=True)
        return _mcp_failure_content(e)


def handle_mcp_tool(
    task: dict[str, Any], tc: dict[str, Any], fn_name: str, tc_id: str,
    fn_args: dict[str, Any], rn: int, round_entry: dict[str, Any], cfg: dict[str, Any],
    project_path: str | None, project_enabled: bool, all_tools: list[dict] | None = None,
) -> tuple[str, str, bool]:
    from lib.mcp import get_bridge
    from lib.tasks_pkg.manager import task_user_id
    from lib.tasks_pkg.tool_display import compose_mcp_display

    bridge = get_bridge(task_user_id(task))
    info = bridge.get_tool_info(fn_name)
    server_name = info['server_name'] if info else '?'
    tool_name = info['tool_name'] if info else fn_name
    base_display, _ = compose_mcp_display(fn_name, fn_args, user_id=task_user_id(task))

    def _post_build(meta, tool_content, _fn_args):
        _settle_mcp_round_display(
            round_entry, meta, fn_name, fn_args, tool_content, user_id=task_user_id(task))
        if not meta.get('title'):
            meta['title'] = base_display

    return simple_call(
        task, fn_name, fn_args, rn, round_entry, tc_id,
        executor=_run_mcp,
        executor_kwargs={'task': task, 'runtime_context': _tool_runtime(task, rn, tc_id, round_entry)},
        source=f'MCP:{server_name}', module_tag='MCP',
        extra={'mcpServer': server_name, 'mcpTool': tool_name}, post_build=_post_build,
    )
