"""Per-tool display renderers (Rust-backed)."""

import json

from lib.log import get_logger
from lib.tasks_pkg.segments import _rust_bridge
from lib.tasks_pkg.tool_display._mcp import _mcp_links, compose_mcp_display

logger = get_logger(__name__)


def _render_rust(family, fn_name, fn_args):
    res = _rust_bridge.call(
        'tool_display.render',
        {
            'family': family,
            'fn_name': fn_name,
            'fn_args': fn_args if isinstance(fn_args, dict) else {},
        },
        sanitize=True,
    )
    return str(res.get('display') or ''), dict(res.get('meta') or {})


def _make_renderer(family):
    def _renderer(fn_name, fn_args, tc_id, tc_args_str):
        return _render_rust(family, fn_name, fn_args)

    _renderer.__name__ = f'_tool_display_{family}'
    return _renderer


_tool_display_web_search = _make_renderer('web_search')
_tool_display_knowledge = _make_renderer('knowledge')
_tool_display_tool_search = _make_renderer('tool_search')
_tool_display_fetch_url = _make_renderer('fetch_url')
_tool_display_server_download = _make_renderer('server_download')
_tool_display_memory = _make_renderer('memory')
_tool_display_skills = _make_renderer('skills')
_tool_display_conv_ref = _make_renderer('conv_ref')
_tool_display_brain = _make_renderer('brain')
_tool_display_artifact = _make_renderer('artifact')
_tool_display_todo = _make_renderer('todo')
_tool_display_local_serve = _make_renderer('local_serve')
_tool_display_scheduler = _make_renderer('scheduler')
_tool_display_desktop = _make_renderer('desktop')
_tool_display_swarm = _make_renderer('swarm')
_tool_display_compact = _make_renderer('compact')
_tool_display_image_gen = _make_renderer('image_gen')
_tool_display_inspect_image = _make_renderer('inspect_image')
_tool_display_inspect_video = _make_renderer('inspect_video')
_tool_display_motion_video = _make_renderer('motion_video')
_tool_display_produce = _make_renderer('produce')
_tool_display_paper_build = _make_renderer('paper_build')
_tool_display_search_settings = _make_renderer('search_settings')
_tool_display_human_guidance = _make_renderer('human_guidance')
_tool_display_workflow = _make_renderer('workflow')


def _tool_display_execute(fn_name, fn_args, tc_id, tc_args_str):
    args = fn_args if isinstance(fn_args, dict) else {}
    if fn_name == 'execute':
        from lib.tools.gateway import normalize_unified_execute_payload
        try:
            args = normalize_unified_execute_payload(args)
        except ValueError:
            args = {}
    return _render_rust('execute', fn_name, args)


def _short_url(url, max_len=60):
    return str(
        _rust_bridge.call(
            'tool_display.short_url',
            {'url_str': str(url or ''), 'max_len': int(max_len)},
            sanitize=True,
        )
    )


def _tool_display_code_exec(fn_name, fn_args, tc_id, tc_args_str):
    from lib.project_mod import project_tool_display
    return project_tool_display(fn_name, fn_args), {'toolName': 'code_exec'}


def _persisted_read_labels(fn_args):
    if not isinstance(fn_args, dict):
        return ''
    reads = fn_args.get('reads')
    if isinstance(reads, str):
        try:
            reads = json.loads(reads)
        except (ValueError, TypeError) as e:
            logger.debug('[ToolDisplay] read_files reads=str not JSON: %s', e)
            reads = None
    specs = []
    if isinstance(reads, list):
        for r in reads:
            if isinstance(r, dict) and r.get('path'):
                specs.append(r)
            elif isinstance(r, str) and r:
                specs.append({'path': r})
    elif fn_args.get('path'):
        specs.append(fn_args)
    if not specs:
        return ''

    from lib.tasks_pkg.persist_registry import describe_filename, friendly_label, lookup
    items = []
    for spec in specs:
        p = spec.get('path') or ''
        hit = lookup(p) or describe_filename(p)
        items.append({
            'path': p,
            'friendly': friendly_label(*hit) if hit is not None else '',
            'start_line': spec.get('start_line'),
            'end_line': spec.get('end_line'),
        })
    return str(
        _rust_bridge.call(
            'tool_display.format_persisted_read_labels', {'items': items}, sanitize=True
        )
    )


def _tool_display_project(fn_name, fn_args, tc_id, tc_args_str):
    if fn_name == 'read_files':
        friendly = _persisted_read_labels(fn_args)
        if friendly:
            return friendly, {'toolName': fn_name}
    from lib.project_mod import project_tool_display
    return project_tool_display(fn_name, fn_args), {'toolName': fn_name}


def _tool_display_browser(fn_name, fn_args, tc_id, tc_args_str, *, user_id=None):
    from lib.browser.display import browser_tool_display
    return browser_tool_display(fn_name, fn_args, owner_user_id=user_id), {'toolName': fn_name}


def _tool_display_mcp(fn_name, fn_args, tc_id, tc_args_str, *, user_id=None):
    extra = {'toolName': fn_name}
    nested_args = fn_args
    display_name = fn_name
    if fn_name in ('call_mcp_read_tool', 'call_mcp_write_tool') and isinstance(fn_args, dict):
        target = fn_args.get('name')
        arguments = fn_args.get('arguments')
        if isinstance(target, str) and target:
            display_name = target
            extra['_mcpTarget'] = target
        if isinstance(arguments, dict):
            nested_args = arguments
    display, multiline = compose_mcp_display(display_name, nested_args, user_id=user_id)
    if multiline:
        extra['_display_query'] = display
        return display, extra
    links = _mcp_links(nested_args, fn_name=display_name, user_id=user_id)
    if links:
        extra['_mcpLinks'] = links
    return display, extra


def _tool_display_generic(fn_name, fn_args, tc_id, tc_args_str, *, user_id=None):
    from lib.mcp.types import MCP_TOOL_PREFIX
    if fn_name.startswith(MCP_TOOL_PREFIX):
        return _tool_display_mcp(fn_name, fn_args, tc_id, tc_args_str, user_id=user_id)
    logger.warning(
        '[Orchestrator] Unregistered tool %s — using generic round_entry. '
        'This tool may need a dedicated display handler.',
        fn_name,
    )
    return fn_name, {'toolName': fn_name}


_WORKFLOW_TOOL_LABELS = dict(_rust_bridge.call('tool_display.workflow_tool_labels', {}))
